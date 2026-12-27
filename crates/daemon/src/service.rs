use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, Utc};
use rustrec_core::{AppConfig, ClipMetadata, GameInfo, RecorderState};
use rustrec_recorder::{LaunchOptions, ManualRecorder, ReplayRecorder};
use tokio::sync::watch;

use crate::error::DaemonError;
use crate::notify;

type TrayNotifier = Box<dyn Fn() + Send + Sync>;
pub type NotificationSink = Arc<dyn Fn(&str, &str, Option<&str>, Option<&Path>) + Send + Sync>;

pub struct DaemonService {
    config_path: PathBuf,
    config: Mutex<AppConfig>,
    config_tx: watch::Sender<AppConfig>,
    recorder: Mutex<ReplayRecorder>,
    manual_recorder: Mutex<ManualRecorder>,
    gsr_ipc_socket: PathBuf,
    shutdown_tx: watch::Sender<bool>,
    tray_notifier: Mutex<Option<TrayNotifier>>,
    send_notifications: bool,
    notification_sink: NotificationSink,
    mic_muted: AtomicBool,
    ptt_active: AtomicBool,
}

impl DaemonService {
    pub fn new(config_path: PathBuf, config: AppConfig, gsr_ipc_socket: PathBuf) -> Self {
        Self::with_recorder(
            config_path,
            config,
            gsr_ipc_socket,
            ReplayRecorder::default(),
            true,
        )
    }

    pub fn with_recorder(
        config_path: PathBuf,
        config: AppConfig,
        gsr_ipc_socket: PathBuf,
        recorder: ReplayRecorder,
        send_notifications: bool,
    ) -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        let (config_tx, _) = watch::channel(config.clone());
        Self {
            config_path,
            config: Mutex::new(config),
            config_tx,
            recorder: Mutex::new(recorder),
            manual_recorder: Mutex::new(ManualRecorder::default()),
            gsr_ipc_socket,
            shutdown_tx,
            tray_notifier: Mutex::new(None),
            send_notifications,
            notification_sink: Arc::new(notify::send_clip_saved_notification),
            mic_muted: AtomicBool::new(false),
            ptt_active: AtomicBool::new(false),
        }
    }

    pub fn with_manual_recorder(mut self, manual_recorder: ManualRecorder) -> Self {
        self.manual_recorder = Mutex::new(manual_recorder);
        self
    }

    pub fn with_notification_sink(mut self, sink: NotificationSink) -> Self {
        self.notification_sink = sink;
        self
    }

    fn notify_clip_saved(&self, cfg: &AppConfig, clip: &ClipMetadata) {
        let file_name = clip
            .file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("klip");
        let body = format!("{} — {file_name}", clip.game.name);

        #[cfg(not(windows))]
        if self.send_notifications && cfg.general.notifications_enabled {
            (self.notification_sink)(
                "Klip Kaydedildi",
                &body,
                clip.thumbnail_path.as_deref().and_then(|p| p.to_str()),
                cfg.general.notification_sound_path.as_deref(),
            );
        }

        #[cfg(windows)]
        if self.send_notifications {
            if cfg.general.hud_overlay_enabled {
                let style = crate::hud_windows::HudStyle::from_config(&cfg.general);
                let subtitle = style.show_details.then_some(body.as_str());
                crate::hud_windows::show_toast(
                    crate::hud_windows::HudKind::ClipSaved,
                    "Klip Kaydedildi",
                    subtitle,
                    style,
                );
                if let Some(sound) = cfg.general.notification_sound_path.as_deref() {
                    if sound.is_file() {
                        crate::notify::spawn_notification_sound(sound);
                    } else {
                        tracing::warn!(
                            path = %sound.display(),
                            "Özel bildirim ses dosyası bulunamadı"
                        );
                    }
                }
            } else if cfg.general.notifications_enabled {
                (self.notification_sink)(
                    "Klip Kaydedildi",
                    &body,
                    clip.thumbnail_path.as_deref().and_then(|p| p.to_str()),
                    cfg.general.notification_sound_path.as_deref(),
                );
            }
        }
    }

    pub fn is_mic_muted(&self) -> bool {
        #[cfg(windows)]
        {
            if let Ok(rec) = self.recorder.lock() {
                return rec.is_mic_muted();
            }
        }
        self.mic_muted.load(Ordering::Acquire)
    }

    pub fn toggle_mic_mute(&self) -> Result<bool, DaemonError> {
        let muted = {
            #[cfg(windows)]
            {
                let rec = self
                    .recorder
                    .lock()
                    .map_err(|_| DaemonError::IpcProtocol("recorder lock zehirlendi".to_string()))?;
                let next = !rec.is_mic_muted();
                rec.set_mic_muted(next);
                drop(rec);
                if let Ok(manual) = self.manual_recorder.lock() {
                    manual.set_mic_muted(next);
                }
                self.mic_muted.store(next, Ordering::Release);
                next
            }
            #[cfg(not(windows))]
            {
                let next = toggle_linux_default_mic_mute()?;
                self.mic_muted.store(next, Ordering::Release);
                next
            }
        };

        #[cfg(windows)]
        {
            let cfg = self.config_snapshot();
            if self.send_notifications && cfg.general.hud_overlay_enabled {
                let (kind, title) = if muted {
                    (crate::hud_windows::HudKind::MicMuted, "Mikrofon Susturuldu")
                } else {
                    (crate::hud_windows::HudKind::MicUnmuted, "Mikrofon Açık")
                };
                let style = crate::hud_windows::HudStyle::from_config(&cfg.general);
                crate::hud_windows::show_toast(kind, title, None, style);
            }
        }

        self.notify_tray();
        Ok(muted)
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn subscribe_config(&self) -> watch::Receiver<AppConfig> {
        self.config_tx.subscribe()
    }

    pub fn set_tray_notifier(&self, cb: TrayNotifier) {
        if let Ok(mut guard) = self.tray_notifier.lock() {
            *guard = Some(cb);
        }
    }

    fn notify_tray(&self) {
        if let Ok(guard) = self.tray_notifier.lock() {
            if let Some(cb) = guard.as_ref() {
                cb();
            }
        }
    }

    pub fn config_snapshot(&self) -> AppConfig {
        self.config
            .lock()
            .map(|c| c.clone())
            .unwrap_or_default()
    }

    pub fn status(&self) -> (RecorderState, u32, PathBuf) {
        let state = self
            .recorder
            .lock()
            .map(|mut r| r.state())
            .unwrap_or(RecorderState::Stopped);
        let cfg = self.config_snapshot();
        (state, cfg.recorder.replay_seconds, cfg.general.clips_dir)
    }

    fn build_launch_options(&self, cfg: &AppConfig) -> LaunchOptions {
        let portal_token_path = cfg
            .general
            .thumbnail_cache_dir
            .parent()
            .map(|p| p.join("portal.token"));

        LaunchOptions {
            output_dir: cfg.general.temp_dir.clone(),
            ipc_socket: Some(self.gsr_ipc_socket.clone()),
            post_save_script: None,
            portal_token_path,
        }
    }

    pub fn start_replay(&self) -> Result<u32, DaemonError> {
        let cfg = self.config_snapshot();
        let opts = self.build_launch_options(&cfg);

        let pid = self
            .recorder
            .lock()
            .map_err(|_| DaemonError::IpcProtocol("recorder lock zehirlendi".to_string()))?
            .start(&cfg, opts)?;

        self.notify_tray();
        Ok(pid)
    }

    pub fn stop_replay(&self) -> Result<(), DaemonError> {
        self.recorder
            .lock()
            .map_err(|_| DaemonError::IpcProtocol("recorder lock zehirlendi".to_string()))?
            .stop(Duration::from_secs(5))?;
        self.notify_tray();
        Ok(())
    }

    pub fn toggle_replay(&self) -> Result<RecorderState, DaemonError> {
        let cfg = self.config_snapshot();
        let opts = self.build_launch_options(&cfg);

        let state = {
            let mut rec = self
                .recorder
                .lock()
                .map_err(|_| DaemonError::IpcProtocol("recorder lock zehirlendi".to_string()))?;
            if rec.pid().is_some() {
                rec.stop(Duration::from_secs(5))?;
            } else {
                rec.start(&cfg, opts)?;
            }
            rec.state()
        };

        self.notify_tray();
        Ok(state)
    }

    pub fn set_ptt_active(&self, active: bool) {
        let prev = self.ptt_active.swap(active, Ordering::AcqRel);
        #[cfg(windows)]
        {
            let _ = prev;
            if let Ok(rec) = self.recorder.lock() {
                rec.set_ptt_active(active);
            }
            if let Ok(manual) = self.manual_recorder.lock() {
                manual.set_ptt_active(active);
            }
        }
        #[cfg(not(windows))]
        {
            if prev == active {
                return;
            }
            let cfg = self.config_snapshot();
            if cfg.audio.mic_ptt_enabled {
                let mute_arg = if active { "0" } else { "1" };
                let _ = thread::Builder::new()
                    .name("linux-ptt-mute".to_string())
                    .spawn(move || {
                        let _ = Command::new("pactl")
                            .env("LC_ALL", "C")
                            .args(["set-source-mute", "@DEFAULT_SOURCE@", mute_arg])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    });
            }
        }
    }

    pub fn manual_status(&self) -> (bool, Option<DateTime<Utc>>) {
        self.manual_recorder
            .lock()
            .map(|mut mr| (mr.is_recording(), mr.started_at()))
            .unwrap_or((false, None))
    }

    pub fn start_manual_record(&self) -> Result<(), DaemonError> {
        let cfg = self.config_snapshot();
        {
            let mut mr = self
                .manual_recorder
                .lock()
                .map_err(|_| DaemonError::IpcProtocol("manual_recorder lock zehirlendi".to_string()))?;
            if mr.is_recording() {
                return Err(DaemonError::IpcProtocol(
                    "Uzun kayıt zaten devam ediyor".to_string(),
                ));
            }
        }

        // GPU/mikrofon çakışmasını önlemek için aktif replay kaydı varsa önce temizce durdur.
        {
            let mut rec = self
                .recorder
                .lock()
                .map_err(|_| DaemonError::IpcProtocol("recorder lock zehirlendi".to_string()))?;
            if rec.pid().is_some() {
                tracing::info!("Uzun kayıt başlatılırken aktif replay durduruluyor");
                rec.stop(Duration::from_secs(5))?;
            }
        }

        let portal_token_path = cfg
            .general
            .thumbnail_cache_dir
            .parent()
            .map(|p| p.join("portal.token"));
        let stamp = Local::now().format("%Y%m%d_%H%M%S_%3f");
        let ext = cfg.recorder.container.extension();
        let output_file = cfg.general.temp_dir.join(format!("manual_{stamp}.{ext}"));

        {
            let mut mr = self
                .manual_recorder
                .lock()
                .map_err(|_| DaemonError::IpcProtocol("manual_recorder lock zehirlendi".to_string()))?;
            mr.set_mic_muted(self.mic_muted.load(Ordering::Acquire));
            mr.set_ptt_active(self.ptt_active.load(Ordering::Acquire));
            mr.start(&cfg, output_file, portal_token_path)?;
        }

        self.notify_tray();
        Ok(())
    }

    pub fn stop_manual_record(&self) -> Result<Option<ClipMetadata>, DaemonError> {
        let cfg = self.config_snapshot();
        let saved_opt = self
            .manual_recorder
            .lock()
            .map_err(|_| DaemonError::IpcProtocol("manual_recorder lock zehirlendi".to_string()))?
            .stop(Duration::from_secs(10))?;

        let Some(raw_path) = saved_opt else {
            self.notify_tray();
            return Ok(None);
        };

        let game = rustrec_game_detect::detect_current_game_with_aliases(
            &cfg.naming.custom_game_aliases,
        );
        let timestamp = Local::now();
        let clip = self.finalize_saved_clip(&raw_path, game, &cfg, timestamp)?;
        Ok(Some(clip))
    }

    pub fn toggle_manual_record(&self) -> Result<bool, DaemonError> {
        let (is_recording, _) = self.manual_status();
        if is_recording {
            self.stop_manual_record()?;
            Ok(false)
        } else {
            self.start_manual_record()?;
            Ok(true)
        }
    }

    pub fn save_clip(&self, seconds: Option<u32>) -> Result<ClipMetadata, DaemonError> {
        // Kısayol basıldığında hemen aktif pencereyi ve zaman damgasını yakala.
        let cfg = self.config_snapshot();
        let game = rustrec_game_detect::detect_current_game_with_aliases(
            &cfg.naming.custom_game_aliases,
        );
        let timestamp = Local::now();
        let before = SystemTime::now();

        #[cfg(windows)]
        let save_seconds = seconds.or(Some(cfg.recorder.replay_seconds));
        #[cfg(not(windows))]
        let save_seconds = seconds;

        let saved_opt = self
            .recorder
            .lock()
            .map_err(|_| DaemonError::IpcProtocol("recorder lock zehirlendi".to_string()))?
            .save_replay(save_seconds, Duration::from_secs(20))?;

        let raw_path = match saved_opt {
            Some(path) => path,
            None => wait_for_newest_video(&cfg.general.temp_dir, before, Duration::from_secs(5))
                .ok_or_else(|| {
                    DaemonError::IpcProtocol(
                        "SIGUSR1 sonrası kaydedilen video dosyası bulunamadı".to_string(),
                    )
                })?,
        };

        self.finalize_saved_clip(&raw_path, game, &cfg, timestamp)
    }

    pub fn handle_post_save_hook(
        &self,
        raw_path: PathBuf,
        _save_type: String,
    ) -> Result<ClipMetadata, DaemonError> {
        let cfg = self.config_snapshot();
        let game = rustrec_game_detect::detect_current_game_with_aliases(
            &cfg.naming.custom_game_aliases,
        );
        let timestamp = Local::now();

        self.finalize_saved_clip(&raw_path, game, &cfg, timestamp)
    }

    /// Klibi hedef klasöre hemen taşıyıp bildirimi/sesi/HUD uyarısını anında tetikler;
    /// `ffprobe`, küçük resim ve metadata JSON yazımını arka planda yürütür.
    fn finalize_saved_clip(
        &self,
        raw_path: &Path,
        game: GameInfo,
        cfg: &AppConfig,
        timestamp: DateTime<Local>,
    ) -> Result<ClipMetadata, DaemonError> {
        let ext = raw_path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| cfg.recorder.container.extension());

        let dst_path = rustrec_core::resolve_unique_clip_path(
            &cfg.general.clips_dir,
            &game.folder_name,
            timestamp,
            &cfg.naming.date_separator,
            ext,
        );

        rustrec_media::move_file_safely(raw_path, &dst_path)?;

        let clip_id = rustrec_media::clip_id_for_path(&dst_path);
        let file_size_bytes = fs::metadata(&dst_path).map(|m| m.len()).unwrap_or(0);
        let created_at = timestamp.with_timezone(&Utc);

        let initial_clip = ClipMetadata {
            id: clip_id,
            file_path: dst_path,
            thumbnail_path: None,
            game,
            created_at,
            duration_secs: 0.0,
            width: 0,
            height: 0,
            fps: 0.0,
            file_size_bytes,
            video_codec: String::new(),
            audio_streams: Vec::new(),
            favorite: false,
            description: String::new(),
            tags: Vec::new(),
        };

        self.notify_tray();
        self.notify_clip_saved(cfg, &initial_clip);

        let bg_clip = initial_clip.clone();
        let bg_cfg = cfg.clone();
        let _ = thread::Builder::new()
            .name("clip-postprocess".to_string())
            .spawn(move || {
                process_saved_clip_metadata(bg_clip, bg_cfg);
            });

        Ok(initial_clip)
    }

    pub fn reload_config(&self) -> Result<(), DaemonError> {
        let updated = AppConfig::load_or_create(&self.config_path)?;
        let previous = {
            let mut guard = self
                .config
                .lock()
                .map_err(|_| DaemonError::IpcProtocol("config lock zehirlendi".to_string()))?;
            let prev = guard.clone();
            *guard = updated.clone();
            prev
        };

        let needs_recorder_restart = previous.recorder != updated.recorder
            || previous.audio != updated.audio
            || previous.general.temp_dir != updated.general.temp_dir;

        let _ = self.config_tx.send(updated.clone());

        if needs_recorder_restart {
            let opts = self.build_launch_options(&updated);
            let mut rec = self
                .recorder
                .lock()
                .map_err(|_| DaemonError::IpcProtocol("recorder lock zehirlendi".to_string()))?;
            if rec.pid().is_some() {
                tracing::info!("Kayıt/ses ayarları değişti; aktif kayıt yeni ayarlarla yeniden başlatılıyor");
                let stop_res = rec.stop(Duration::from_secs(5));
                if let Err(err) = stop_res {
                    drop(rec);
                    self.notify_tray();
                    return Err(err.into());
                }
                if let Err(err) = rec.start(&updated, opts) {
                    drop(rec);
                    self.notify_tray();
                    return Err(err.into());
                }
            }
        }

        self.notify_tray();
        Ok(())
    }

    pub fn open_gui(&self) {
        let primary = rustrec_core::resolve_bundled_binary("rustrec-gui");
        #[cfg(windows)]
        let cmd = if !primary.is_file() {
            let alt = rustrec_core::resolve_bundled_binary("rustrec-gui-win");
            if alt.is_file() { alt } else { primary }
        } else {
            primary
        };
        #[cfg(not(windows))]
        let cmd = primary;
        match Command::new(&cmd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                // Zombi süreç bırakmamak için alt süreci arka planda topla.
                thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            Err(err) => {
                tracing::warn!(bin = %cmd.display(), error = %err, "Arayüz başlatılamadı");
            }
        }
    }

    pub fn request_shutdown(&self) {
        if let Err(err) = self.stop_replay() {
            tracing::warn!(error = %err, "Kapanışta replay kaydı durdurulurken hata oluştu");
        }
        if let Err(err) = self.stop_manual_record() {
            tracing::warn!(error = %err, "Kapanışta uzun kayıt durdurulurken hata oluştu");
        }
        let _ = self.shutdown_tx.send(true);
    }
}

fn process_saved_clip_metadata(mut clip: ClipMetadata, cfg: AppConfig) {
    match rustrec_media::probe_video(&clip.file_path) {
        Ok(probe) => {
            clip.duration_secs = probe.duration_secs;
            clip.width = probe.width;
            clip.height = probe.height;
            clip.fps = probe.fps;
            clip.file_size_bytes = probe.file_size_bytes;
            clip.video_codec = probe.video_codec;
            clip.audio_streams = probe.audio_streams;
        }
        Err(err) => {
            tracing::warn!(
                clip = %clip.file_path.display(),
                error = %err,
                "Arka plan video incelemesi başarısız oldu"
            );
        }
    }

    let thumb_out = rustrec_media::thumbnail_path_for(&cfg.general.thumbnail_cache_dir, &clip.id);
    clip.thumbnail_path = match rustrec_media::generate_thumbnail(
        &clip.file_path,
        &thumb_out,
        clip.duration_secs,
        rustrec_media::DEFAULT_THUMB_WIDTH,
    ) {
        Ok(path) => Some(path),
        Err(err) => {
            tracing::warn!(
                clip = %clip.file_path.display(),
                error = %err,
                "Arka plan küçük resim üretimi başarısız oldu"
            );
            None
        }
    };

    // Asenkron inceleme sırasında kullanıcı favori/açıklama/etiket değiştirdiyse bu alanları koru.
    if let Some(existing) = rustrec_media::load_clip_metadata(&cfg, &clip.id) {
        clip.favorite = existing.favorite;
        clip.description = existing.description;
        clip.tags = existing.tags;
    }

    if let Err(err) = rustrec_media::save_clip_metadata(&cfg, &clip) {
        tracing::warn!(
            clip_id = %clip.id,
            error = %err,
            "Klip metadata önbelleğe yazılamadı"
        );
    }
}

#[cfg(not(windows))]
fn toggle_linux_default_mic_mute() -> Result<bool, DaemonError> {
    let wpctl_ok = Command::new("wpctl")
        .args(["set-mute", "@DEFAULT_AUDIO_SOURCE@", "toggle"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());

    if wpctl_ok {
        let out = Command::new("wpctl")
            .args(["get-volume", "@DEFAULT_AUDIO_SOURCE@"])
            .output()
            .map_err(|e| DaemonError::IpcProtocol(format!("wpctl okunamadı: {e}")))?;
        let text = String::from_utf8_lossy(&out.stdout);
        return Ok(text.contains("[MUTED]"));
    }

    let pactl_ok = Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["set-source-mute", "@DEFAULT_SOURCE@", "toggle"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());

    if pactl_ok {
        let out = Command::new("pactl")
            .env("LC_ALL", "C")
            .args(["get-source-mute", "@DEFAULT_SOURCE@"])
            .output()
            .map_err(|e| DaemonError::IpcProtocol(format!("pactl okunamadı: {e}")))?;
        let text = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
        return Ok(text.contains("yes"));
    }

    Err(DaemonError::IpcProtocol(
        "Varsayılan mikrofon susturulamadı (wpctl / pactl bulunamadı)".to_string(),
    ))
}

fn wait_for_newest_video(dir: &Path, after: SystemTime, timeout: Duration) -> Option<PathBuf> {
    let min_mtime = after
        .checked_sub(Duration::from_millis(50))
        .unwrap_or(UNIX_EPOCH);
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(entries) = fs::read_dir(dir) {
            let mut newest: Option<(SystemTime, PathBuf)> = None;
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                // Gizli / geçici `.tmp` dosyalarını yarı yazılmış halde yakalama.
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with('.'))
                {
                    continue;
                }
                let is_video = path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mkv")
                });
                if !is_video {
                    continue;
                }
                if let Ok(meta) = entry.metadata() {
                    if let Ok(modified) = meta.modified() {
                        if meta.is_file()
                            && modified >= min_mtime
                            && meta.len() > 0
                            && newest.as_ref().is_none_or(|(t, _)| modified > *t)
                        {
                            newest = Some((modified, path));
                        }
                    }
                }
            }
            if let Some((_, path)) = newest {
                return Some(path);
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    #[cfg(unix)]
    #[derive(Debug, Clone, PartialEq)]
    struct RecordedNotification {
        summary: String,
        body: String,
        icon: Option<String>,
        sound_path: Option<PathBuf>,
    }

    #[cfg(unix)]
    fn capturing_sink() -> (NotificationSink, Arc<Mutex<Vec<RecordedNotification>>>) {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);
        let sink: NotificationSink = Arc::new(move |summary, body, icon, sound_path| {
            captured_clone.lock().unwrap().push(RecordedNotification {
                summary: summary.to_string(),
                body: body.to_string(),
                icon: icon.map(str::to_string),
                sound_path: sound_path.map(Path::to_path_buf),
            });
        });
        (sink, captured)
    }

    #[cfg(unix)]
    fn write_mock_gsr(dir: &TempDir, fixture_mp4: Option<&Path>, out_dir: &Path) -> PathBuf {
        let path = dir.path().join("mock_gsr.sh");
        let usr1_action = if let Some(src) = fixture_mp4 {
            let target = out_dir.join("replay_saved.mp4");
            let tmp = out_dir.join(".replay_saved.tmp.mp4");
            format!(
                "trap 'mkdir -p \"{}\" && cp \"{}\" \"{}\" && mv \"{}\" \"{}\"' USR1",
                out_dir.display(),
                src.display(),
                tmp.display(),
                tmp.display(),
                target.display(),
            )
        } else {
            "trap '' USR1".to_string()
        };

        fs::write(
            &path,
            format!(
                "#!/usr/bin/env bash\n{usr1_action}\ntrap 'exit 0' INT TERM\nwhile true; do sleep 0.05; done\n"
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn create_test_mp4(path: &Path) {
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=320x180:d=1:r=30",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(path)
            .status()
            .expect("ffmpeg çalıştırılabilmeli");
        assert!(status.success());
    }

    #[cfg(unix)]
    #[test]
    fn start_and_stop_replay_never_trigger_notifications() {
        let temp = TempDir::new().unwrap();
        let cfg_path = temp.path().join("config.toml");
        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = temp.path().join("Videos");
        cfg.general.thumbnail_cache_dir = temp.path().join("cache").join("thumbnails");
        cfg.general.temp_dir = temp.path().join("tmp");
        cfg.general.notifications_enabled = true;
        cfg.save_to(&cfg_path).unwrap();

        let mock_bin = write_mock_gsr(&temp, None, &cfg.general.temp_dir);
        let (sink, captured) = capturing_sink();

        let service = DaemonService::with_recorder(
            cfg_path,
            cfg,
            temp.path().join("gsr.sock"),
            ReplayRecorder::new(mock_bin),
            true,
        )
        .with_notification_sink(sink);

        service.start_replay().unwrap();
        service.stop_replay().unwrap();
        service.toggle_replay().unwrap();
        service.toggle_replay().unwrap();
        service.reload_config().unwrap();
        service.request_shutdown();

        assert!(
            captured.lock().unwrap().is_empty(),
            "start_replay, stop_replay, toggle_replay, reload_config ve shutdown masaüstü bildirimi tetiklememeli"
        );
    }

    #[cfg(unix)]
    #[test]
    fn save_clip_and_post_save_hook_notify_only_when_enabled() {
        let temp = TempDir::new().unwrap();
        let cfg_path = temp.path().join("config.toml");
        let sound_file = temp.path().join("ding.wav");
        fs::write(&sound_file, b"RIFF0000WAVE").unwrap();

        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = temp.path().join("Videos");
        cfg.general.thumbnail_cache_dir = temp.path().join("cache").join("thumbnails");
        cfg.general.temp_dir = temp.path().join("tmp");
        cfg.general.notifications_enabled = true;
        cfg.general.notification_sound_path = Some(sound_file.clone());
        cfg.save_to(&cfg_path).unwrap();

        let fixture = temp.path().join("fixture.mp4");
        create_test_mp4(&fixture);
        let mock_bin = write_mock_gsr(&temp, Some(&fixture), &cfg.general.temp_dir);
        let (sink, captured) = capturing_sink();

        let service = DaemonService::with_recorder(
            cfg_path.clone(),
            cfg.clone(),
            temp.path().join("gsr.sock"),
            ReplayRecorder::new(mock_bin),
            true,
        )
        .with_notification_sink(sink);

        service.start_replay().unwrap();
        assert!(captured.lock().unwrap().is_empty());

        let saved_clip = service.save_clip(None).unwrap();
        assert!(saved_clip.file_path.exists());
        {
            let events = captured.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].summary, "Klip Kaydedildi");
            assert_eq!(events[0].sound_path.as_deref(), Some(sound_file.as_path()));
        }

        let hook_raw = temp.path().join("hook_raw.mp4");
        create_test_mp4(&hook_raw);
        let hook_clip = service
            .handle_post_save_hook(hook_raw, "replay".to_string())
            .unwrap();
        assert!(hook_clip.file_path.exists());
        {
            let events = captured.lock().unwrap();
            assert_eq!(events.len(), 2);
            assert_eq!(events[1].summary, "Klip Kaydedildi");
            assert_eq!(events[1].sound_path.as_deref(), Some(sound_file.as_path()));
        }

        // Bildirimler kapatıldığında klip/hook bildirimi tetiklenmemeli
        cfg.general.notifications_enabled = false;
        cfg.save_to(&cfg_path).unwrap();
        service.reload_config().unwrap();

        let disabled_raw = temp.path().join("disabled_raw.mp4");
        create_test_mp4(&disabled_raw);
        service
            .handle_post_save_hook(disabled_raw, "replay".to_string())
            .unwrap();
        assert_eq!(captured.lock().unwrap().len(), 2);

        service.stop_replay().unwrap();
    }

    #[test]
    fn wait_for_newest_video_skips_hidden_temp_files() {
        let temp = TempDir::new().unwrap();
        let before = SystemTime::now();
        let hidden = temp.path().join(".inprogress.tmp.mp4");
        fs::write(&hidden, b"partial").unwrap();

        assert!(wait_for_newest_video(temp.path(), before, Duration::from_millis(150)).is_none());

        let ready = temp.path().join("replay.mp4");
        fs::write(&ready, b"complete").unwrap();
        assert_eq!(
            wait_for_newest_video(temp.path(), before, Duration::from_millis(250)),
            Some(ready)
        );
    }

    #[test]
    fn process_saved_clip_metadata_preserves_user_edits() {
        let temp = TempDir::new().unwrap();
        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = temp.path().join("Clips");
        cfg.general.thumbnail_cache_dir = temp.path().join("cache").join("thumbs");
        fs::create_dir_all(&cfg.general.clips_dir).unwrap();

        let video_path = cfg.general.clips_dir.join("test.mp4");
        create_test_mp4(&video_path);
        let clip_id = rustrec_media::clip_id_for_path(&video_path);

        let initial = ClipMetadata {
            id: clip_id.clone(),
            file_path: video_path.clone(),
            thumbnail_path: None,
            game: GameInfo {
                name: "Desktop".to_string(),
                folder_name: "Desktop".to_string(),
                steam_app_id: None,
                window_class: None,
                window_title: None,
                pid: None,
            },
            created_at: Utc::now(),
            duration_secs: 0.0,
            width: 0,
            height: 0,
            fps: 0.0,
            file_size_bytes: 0,
            video_codec: String::new(),
            audio_streams: Vec::new(),
            favorite: false,
            description: String::new(),
            tags: Vec::new(),
        };

        // Kullanıcı post-process bitmeden favori/açıklama/etiket güncellemiş olsun
        let mut edited = initial.clone();
        edited.favorite = true;
        edited.description = "güzel vuruş".to_string();
        edited.tags = vec!["ace".to_string()];
        rustrec_media::save_clip_metadata(&cfg, &edited).unwrap();

        process_saved_clip_metadata(initial, cfg.clone());

        let loaded = rustrec_media::load_clip_metadata(&cfg, &clip_id).unwrap();
        assert!(loaded.favorite);
        assert_eq!(loaded.description, "güzel vuruş");
        assert_eq!(loaded.tags, vec!["ace".to_string()]);
        assert!(loaded.duration_secs > 0.0);
        assert!(loaded.thumbnail_path.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn reload_config_restarts_active_recorder_only_when_recording_settings_change() {
        let temp = TempDir::new().unwrap();
        let cfg_path = temp.path().join("config.toml");
        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = temp.path().join("Videos");
        cfg.general.thumbnail_cache_dir = temp.path().join("cache").join("thumbnails");
        cfg.general.temp_dir = temp.path().join("tmp");
        cfg.general.notifications_enabled = true;
        cfg.save_to(&cfg_path).unwrap();

        let mock_bin = write_mock_gsr(&temp, None, &cfg.general.temp_dir);
        let (sink, captured) = capturing_sink();

        let service = DaemonService::with_recorder(
            cfg_path.clone(),
            cfg.clone(),
            temp.path().join("gsr.sock"),
            ReplayRecorder::new(mock_bin),
            true,
        )
        .with_notification_sink(sink);

        // Kayıt kapalıyken kayıt ayarı değişirse yeniden başlatılmamalı (kapalı kalmalı)
        cfg.recorder.replay_seconds = 90;
        cfg.save_to(&cfg_path).unwrap();
        service.reload_config().unwrap();
        assert!(matches!(service.status().0, RecorderState::Stopped));

        // Kayıt başlat
        let pid_initial = service.start_replay().unwrap();

        // Bildirim ayarı değiştiğinde kayıt süreci yeniden başlatılmamalı (aynı PID)
        cfg.general.notifications_enabled = false;
        cfg.save_to(&cfg_path).unwrap();
        service.reload_config().unwrap();
        assert!(matches!(
            service.status().0,
            RecorderState::Recording { pid, .. } if pid == pid_initial
        ));

        // Kayıt/ses ayarı değiştiğinde aktif kayıt yeni ayarlarla yeniden başlatılmalı (yeni PID)
        cfg.recorder.fps = 30;
        cfg.save_to(&cfg_path).unwrap();
        service.reload_config().unwrap();
        let pid_restarted = match service.status().0 {
            RecorderState::Recording { pid, .. } => pid,
            other => panic!("Recording beklendi, gelen: {other:?}"),
        };
        assert_ne!(pid_restarted, pid_initial);
        assert!(
            captured.lock().unwrap().is_empty(),
            "reload_config sırasında bildirim tetiklenmemeli"
        );

        service.stop_replay().unwrap();
    }
}
