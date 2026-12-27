use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke};
use rustrec_core::{AppConfig, ClipMetadata};
use rustrec_media::{
    capture_frame_png, cleanup_stale_discord_exports, delete_clip_caches, discord_temp_dir,
    editable_audio_indices, effective_output_duration, export_audio_only, export_for_discord,
    export_gif, extract_editable_track_waveforms, extract_filmstrip_frames, extract_waveform_peaks,
    filmstrip_cache_dir, prepare_one_off_discord_output, remove_one_off_discord_export,
    rename_clip, suggest_export_path, trim_video, update_clip_metadata, waveform_cache_dir,
    AspectCrop, AudioChannelMix, AudioExportMode, AudioMuteRange, AudioOnlyExportRequest,
    AudioOnlyFormat, DiscordExportRequest, ExportContainer, ExportFps, ExportQuality,
    ExportResolution, GifExportRequest, TrimMode, TrimRequest, VideoEditOptions,
    DEFAULT_DISCORD_TEMP_MAX_AGE, DEFAULT_FILMSTRIP_FRAMES, DEFAULT_WAVEFORM_BUCKETS,
};

use crate::clipboard::{copy_file_to_clipboard, open_external_player, reveal_in_file_manager};
use crate::player::EmbeddedPlayer;
use crate::theme::{
    clip_display_title, draw_star_icon, format_clip_datetime, format_duration, format_size,
    section_card_frame, segmented_pill_row, toggle_switch, ACCENT_DISCORD, ACCENT_PRIMARY,
    ACCENT_RED, ACCENT_STAR, ACCENT_TEAL, BG_CARD, BG_CARD_HOVER, BG_DECK, BG_INPUT, BG_PANEL,
    BG_STAGE, BORDER_STRONG, BORDER_SUBTLE, TEXT_MUTED, TEXT_ON_PRIMARY, TEXT_PRIMARY,
};
use crate::timeline::{TrimHandle, TrimTimeline};

const SPEED_OPTIONS: [f64; 5] = [0.5, 0.75, 1.0, 1.5, 2.0];

#[derive(Clone, Copy, PartialEq, Eq)]
enum FadePreset {
    None,
    HalfSec,
    OneSec,
}

impl FadePreset {
    fn secs(self) -> f64 {
        match self {
            Self::None => 0.0,
            Self::HalfSec => 0.5,
            Self::OneSec => 1.0,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::None => "Yok",
            Self::HalfSec => "0.5 sn",
            Self::OneSec => "1 sn",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExportPreset {
    StandardMp4,
    ShortsReels,
    Gif,
    AudioMp3,
    WebM,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExportTargetKind {
    Video,
    Gif,
    Audio,
}

struct ExportModalState {
    preset: ExportPreset,
    kind: ExportTargetKind,
    container: ExportContainer,
    resolution: ExportResolution,
    fps: ExportFps,
    quality: ExportQuality,
    audio_mode: AudioExportMode,
    crop_override: Option<AspectCrop>,
    gif_height: u32,
    gif_fps: u32,
    audio_format: AudioOnlyFormat,
    normalize_audio: bool,
}

impl ExportModalState {
    fn new(normalize_audio: bool) -> Self {
        Self {
            preset: ExportPreset::StandardMp4,
            kind: ExportTargetKind::Video,
            container: ExportContainer::Mp4,
            resolution: ExportResolution::Original,
            fps: ExportFps::Original,
            quality: ExportQuality::Balanced,
            audio_mode: AudioExportMode::MixToStereo,
            crop_override: None,
            gif_height: 480,
            gif_fps: 15,
            audio_format: AudioOnlyFormat::Mp3,
            normalize_audio,
        }
    }

    fn apply_preset(&mut self, preset: ExportPreset) {
        self.preset = preset;
        match preset {
            ExportPreset::StandardMp4 => {
                self.kind = ExportTargetKind::Video;
                self.container = ExportContainer::Mp4;
                self.resolution = ExportResolution::Original;
                self.fps = ExportFps::Original;
                self.quality = ExportQuality::Balanced;
                self.audio_mode = AudioExportMode::MixToStereo;
                self.crop_override = None;
            }
            ExportPreset::ShortsReels => {
                self.kind = ExportTargetKind::Video;
                self.container = ExportContainer::Mp4;
                self.resolution = ExportResolution::P1080;
                self.fps = ExportFps::Fps60;
                self.quality = ExportQuality::Balanced;
                self.audio_mode = AudioExportMode::MixToStereo;
                self.crop_override = Some(AspectCrop::Portrait9x16);
            }
            ExportPreset::Gif => {
                self.kind = ExportTargetKind::Gif;
                self.crop_override = None;
            }
            ExportPreset::AudioMp3 => {
                self.kind = ExportTargetKind::Audio;
                self.audio_format = AudioOnlyFormat::Mp3;
            }
            ExportPreset::WebM => {
                self.kind = ExportTargetKind::Video;
                self.container = ExportContainer::WebM;
                self.resolution = ExportResolution::Original;
                self.fps = ExportFps::Original;
                self.quality = ExportQuality::Balanced;
                self.audio_mode = AudioExportMode::MixToStereo;
                self.crop_override = None;
            }
        }
    }

    fn default_suffix_and_ext(&self) -> (&'static str, &'static str) {
        match self.kind {
            ExportTargetKind::Video => {
                let suffix = if self.preset == ExportPreset::ShortsReels {
                    "shorts"
                } else {
                    "kirpilmis"
                };
                (suffix, self.container.extension())
            }
            ExportTargetKind::Gif => ("klip", "gif"),
            ExportTargetKind::Audio => ("ses", self.audio_format.extension()),
        }
    }
}

enum ExportKind {
    LibraryVideo,
    AssetOrExternal,
    OneOffDiscord,
}

enum ExportMsg {
    Progress(f32),
    Done {
        kind: ExportKind,
        label: String,
        path: PathBuf,
    },
    Failed(String),
    Cancelled,
}

pub enum EditorOutcome {
    None,
    Close,
    ClipUpdated,
    ClipExported(String),
    ClipDeleted(String),
    Toast(String),
}

type TrackWaveform = (usize, Vec<f32>);
type MediaLoadPayload = (Vec<f32>, Vec<TrackWaveform>, Vec<PathBuf>);

pub struct EditorView {
    clip: ClipMetadata,
    config: AppConfig,
    player: EmbeddedPlayer,
    timeline: TrimTimeline,
    mixes: Vec<AudioChannelMix>,
    fullscreen: bool,
    title_input: String,
    desc_input: String,
    tags_input: String,
    confirm_delete: bool,
    edit_speed: f64,
    edit_aspect_crop: AspectCrop,
    edit_fade: FadePreset,
    edit_normalize_audio: bool,
    mic_stream_index: Option<usize>,
    mute_ranges: Vec<AudioMuteRange>,
    pending_mute_start: Option<f64>,
    export_modal: Option<ExportModalState>,
    export_progress: Option<(String, f32)>,
    export_cancel: Option<Arc<AtomicBool>>,
    export_rx: Option<mpsc::Receiver<ExportMsg>>,
    snapshot_rx: Option<mpsc::Receiver<Result<PathBuf, String>>>,
    discord_ready_path: Option<PathBuf>,
    media_cancel: Arc<AtomicBool>,
    media_rx: Option<mpsc::Receiver<MediaLoadPayload>>,
    media_started: bool,
    opened_at: Instant,
}

fn detect_mic_stream_index(clip: &ClipMetadata, editable: &[usize]) -> Option<usize> {
    if let Some(&idx) = editable.iter().find(|&&i| {
        clip.audio_streams
            .get(i)
            .and_then(|s| s.title.as_deref())
            .is_some_and(|t| {
                let lower = t.to_lowercase();
                lower.contains("mikrofon") || lower.contains("mic")
            })
    }) {
        return Some(idx);
    }
    if editable.len() >= 2 {
        editable.last().copied()
    } else {
        None
    }
}

fn track_label_for(clip: &ClipMetadata, stream_index: usize, pos: usize) -> String {
    clip.audio_streams
        .get(stream_index)
        .and_then(|s| s.title.as_deref())
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("Kanal {}", pos + 1))
}

impl EditorView {
    pub fn new(clip: ClipMetadata, config: AppConfig) -> Self {
        let stale = discord_temp_dir(&config);
        thread::spawn(move || {
            cleanup_stale_discord_exports(&stale, DEFAULT_DISCORD_TEMP_MAX_AGE);
        });

        let editable = editable_audio_indices(&clip.audio_streams);
        let mic_stream_index = detect_mic_stream_index(&clip, &editable);
        let mixes: Vec<AudioChannelMix> = editable
            .into_iter()
            .map(|i| AudioChannelMix {
                stream_index: i,
                volume: 1.0,
                muted: false,
            })
            .collect();
        let mut player = EmbeddedPlayer::new(
            clip.file_path.clone(),
            clip.width,
            clip.height,
            clip.fps,
            clip.duration_secs,
            mixes.clone(),
            clip.audio_streams.len(),
        );
        let mut timeline = TrimTimeline::new(clip.duration_secs);
        timeline.mic_stream_index = mic_stream_index;
        player.set_play_bounds(timeline.start, timeline.end);
        let title_input = clip_display_title(&clip);
        let desc_input = clip.description.clone();
        let tags_input = clip.tags.join(", ");

        Self {
            clip,
            config,
            player,
            timeline,
            mixes,
            fullscreen: false,
            title_input,
            desc_input,
            tags_input,
            confirm_delete: false,
            edit_speed: 1.0,
            edit_aspect_crop: AspectCrop::Original,
            edit_fade: FadePreset::None,
            edit_normalize_audio: false,
            mic_stream_index,
            mute_ranges: Vec::new(),
            pending_mute_start: None,
            export_modal: None,
            export_progress: None,
            export_cancel: None,
            export_rx: None,
            snapshot_rx: None,
            discord_ready_path: None,
            media_cancel: Arc::new(AtomicBool::new(false)),
            media_rx: None,
            media_started: false,
            opened_at: Instant::now(),
        }
    }

    fn has_active_edits(&self) -> bool {
        (self.edit_speed - 1.0).abs() > 0.01
            || self.edit_aspect_crop != AspectCrop::Original
            || self.edit_fade != FadePreset::None
            || self.edit_normalize_audio
            || !self.timeline.cut_ranges.is_empty()
            || !self.mute_ranges.is_empty()
    }

    fn toggle_cut_at_playhead(&mut self) {
        let pos = self.player.position();
        if let Some(start) = self.timeline.pending_cut_start.take() {
            if self.timeline.add_cut_range(start, pos) {
                self.skip_cuts_if_playing();
            }
        } else {
            self.timeline.pending_cut_start = Some(pos.clamp(0.0, self.timeline.duration.max(0.0)));
        }
    }

    fn toggle_mic_mute_at_playhead(&mut self) {
        let Some(mic_idx) = self.mic_stream_index else {
            return;
        };
        let pos = self.player.position().clamp(0.0, self.timeline.duration.max(0.0));
        if let Some(start) = self.pending_mute_start.take() {
            self.add_mute_range(mic_idx, start, pos);
        } else {
            self.pending_mute_start = Some(pos);
        }
        self.sync_mute_state();
    }

    fn add_mute_range(&mut self, stream_index: usize, a: f64, b: f64) {
        if !a.is_finite() || !b.is_finite() {
            return;
        }
        let dur = self.timeline.duration.max(0.0);
        let lo = a.min(b).clamp(0.0, dur);
        let hi = a.max(b).clamp(0.0, dur);
        if hi - lo < 0.1 {
            return;
        }
        self.mute_ranges.push(AudioMuteRange {
            stream_index,
            start_secs: lo,
            end_secs: hi,
        });
        self.mute_ranges.sort_by(|x, y| {
            x.stream_index
                .cmp(&y.stream_index)
                .then_with(|| x.start_secs.total_cmp(&y.start_secs))
                .then_with(|| x.end_secs.total_cmp(&y.end_secs))
        });
        let mut merged: Vec<AudioMuteRange> = Vec::with_capacity(self.mute_ranges.len());
        for mr in self.mute_ranges.drain(..) {
            if let Some(last) = merged.last_mut() {
                if last.stream_index == mr.stream_index && mr.start_secs <= last.end_secs + 0.001 {
                    if mr.end_secs > last.end_secs {
                        last.end_secs = mr.end_secs;
                    }
                    continue;
                }
            }
            merged.push(mr);
        }
        self.mute_ranges = merged;
    }

    fn sync_mute_state(&mut self) {
        self.timeline.mute_ranges = self.mute_ranges.clone();
        self.timeline.pending_mute_start = self.pending_mute_start;
        self.player.set_mute_ranges(self.mute_ranges.clone());
    }

    fn skip_cuts_if_playing(&mut self) {
        if self.player.is_paused() || self.timeline.cut_ranges.is_empty() {
            return;
        }
        let pos = self.player.position();
        let trim_end = self.timeline.end;
        let mut target = pos;
        let mut skipped = false;
        for _ in 0..self.timeline.cut_ranges.len() {
            if let Some(cut) = self
                .timeline
                .cut_ranges
                .iter()
                .find(|c| target >= c.start_secs - 0.005 && target < c.end_secs - 0.005)
            {
                target = cut.end_secs;
                skipped = true;
            } else {
                break;
            }
        }
        if !skipped {
            return;
        }
        if target >= trim_end - 0.05 {
            self.player.pause_at(trim_end);
        } else {
            self.player.seek(target, true);
        }
        self.timeline.position = self.player.position();
    }

    fn set_edit_speed(&mut self, speed: f64) {
        let clamped = speed.clamp(0.5, 2.0);
        self.edit_speed = clamped;
        self.player.set_speed(clamped);
    }

    fn apply_trim_bounds_change(&mut self, handle: Option<TrimHandle>, from_user_release: bool) {
        let start = self.timeline.start;
        let end = self.timeline.end;
        self.player.set_play_bounds(start, end);
        let pos = self.player.position();
        if !self.player.is_paused() {
            if pos >= end {
                self.player.pause_at(end);
            } else if pos < start {
                self.player.seek(start, true);
            }
        } else if from_user_release {
            match handle {
                Some(TrimHandle::Start) if pos < start => {
                    self.player.seek(start, true);
                }
                Some(TrimHandle::End) if pos > end => {
                    self.player.seek(end, true);
                }
                _ => {}
            }
        }
    }

    fn format_edit_summary(&self, crop: AspectCrop, normalize: bool) -> String {
        let opts = VideoEditOptions {
            speed: self.edit_speed,
            fade_in_secs: self.edit_fade.secs(),
            fade_out_secs: self.edit_fade.secs(),
            aspect_crop: crop,
            normalize_audio: normalize,
            cut_ranges: self.timeline.cut_ranges.clone(),
            mute_ranges: self.mute_ranges.clone(),
            ..VideoEditOptions::default()
        };
        let eff_len = effective_output_duration(self.timeline.start, self.timeline.end, &opts);
        let mut parts = vec![format!(
            "Aralık: {} – {} (Net {:.1} sn)",
            format_duration(self.timeline.start),
            format_duration(self.timeline.end),
            eff_len
        )];
        if !self.timeline.cut_ranges.is_empty() {
            parts.push(format!("{} kesit", self.timeline.cut_ranges.len()));
        }
        if !self.mute_ranges.is_empty() {
            parts.push(format!("{} susturma", self.mute_ranges.len()));
        }
        if (self.edit_speed - 1.0).abs() > 0.01 {
            parts.push(format!("Hız: {}", format_speed(self.edit_speed)));
        }
        match crop {
            AspectCrop::Original => {}
            AspectCrop::Portrait9x16 => parts.push("Kadraj: 9:16".to_string()),
            AspectCrop::Square1x1 => parts.push("Kadraj: 1:1".to_string()),
        }
        if self.edit_fade != FadePreset::None {
            parts.push(format!("Geçiş: {}", self.edit_fade.label()));
        }
        if normalize {
            parts.push("Ses Dengele".to_string());
        }
        parts.join(" · ")
    }

    fn start_capture_frame(&mut self) {
        if self.snapshot_rx.is_some() {
            return;
        }
        let default_path = suggest_export_path(&self.clip.file_path, "kare", "png");
        let default_name = default_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("kare.png");
        let mut dialog = rfd::FileDialog::new()
            .set_file_name(default_name)
            .add_filter("PNG Görseli", &["png"]);
        if let Some(dir) = default_path.parent() {
            dialog = dialog.set_directory(dir);
        }
        let Some(mut out_path) = dialog.save_file() else {
            return;
        };
        if out_path
            .extension()
            .and_then(|e| e.to_str())
            .is_none_or(|e| !e.eq_ignore_ascii_case("png"))
        {
            out_path.set_extension("png");
        }
        let input = self.clip.file_path.clone();
        let ts = self.player.position();
        let crop = self.edit_aspect_crop;
        let (tx, rx) = mpsc::channel();
        self.snapshot_rx = Some(rx);
        thread::spawn(move || {
            let res = capture_frame_png(&input, ts, crop, &out_path).map_err(|e| e.to_string());
            let _ = tx.send(res);
        });
    }

    pub fn teardown(&mut self) {
        self.media_cancel.store(true, Ordering::Release);
        if let Some(cancel) = self.export_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        if let Some(path) = self.discord_ready_path.take() {
            remove_one_off_discord_export(&path);
        }
        self.timeline.clear_media();
    }

    fn poll_background(&mut self, ctx: &egui::Context) -> Option<EditorOutcome> {
        if !self.media_started && self.opened_at.elapsed() >= Duration::from_millis(450) {
            self.media_started = true;
            let (tx, rx) = mpsc::channel();
            let path = self.clip.file_path.clone();
            let id = self.clip.id.clone();
            let dur = self.clip.duration_secs;
            let wf_dir = waveform_cache_dir(&self.config);
            let fs_dir = filmstrip_cache_dir(&self.config);
            let editable_indices: Vec<usize> = self.mixes.iter().map(|m| m.stream_index).collect();
            let cancel = Arc::clone(&self.media_cancel);
            thread::spawn(move || {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let track_peaks = if editable_indices.len() >= 2 {
                    extract_editable_track_waveforms(
                        &path,
                        &wf_dir,
                        &id,
                        &editable_indices,
                        DEFAULT_WAVEFORM_BUCKETS,
                    )
                } else {
                    Vec::new()
                };
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let peaks = if track_peaks.len() >= 2 {
                    Vec::new()
                } else {
                    extract_waveform_peaks(&path, &wf_dir, &id, DEFAULT_WAVEFORM_BUCKETS)
                        .unwrap_or_default()
                };
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let frames =
                    extract_filmstrip_frames(&path, &fs_dir, &id, dur, DEFAULT_FILMSTRIP_FRAMES)
                        .unwrap_or_default();
                if !cancel.load(Ordering::Acquire) {
                    let _ = tx.send((peaks, track_peaks, frames));
                }
            });
            self.media_rx = Some(rx);
        }

        if let Some(rx) = &self.media_rx {
            match rx.try_recv() {
                Ok((peaks, track_peaks, frames)) => {
                    if !peaks.is_empty() {
                        self.timeline.set_waveform(peaks);
                    }
                    if track_peaks.len() >= 2 {
                        let labeled: Vec<(usize, String, Vec<f32>)> = track_peaks
                            .into_iter()
                            .enumerate()
                            .map(|(pos, (idx, p))| {
                                (idx, track_label_for(&self.clip, idx, pos), p)
                            })
                            .collect();
                        self.timeline.set_track_waveforms(labeled);
                    }
                    if !frames.is_empty() {
                        self.timeline.set_filmstrip(ctx, &frames);
                    }
                    self.media_rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.media_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        let mut done_msg = None;
        if let Some(rx) = &self.export_rx {
            loop {
                match rx.try_recv() {
                    Ok(ExportMsg::Progress(p)) => {
                        if let Some((_, cur)) = &mut self.export_progress {
                            *cur = p.clamp(0.0, 1.0);
                        }
                        ctx.request_repaint_after(Duration::from_millis(60));
                    }
                    Ok(other) => {
                        done_msg = Some(other);
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        ctx.request_repaint_after(Duration::from_millis(80));
                        break;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        done_msg = Some(ExportMsg::Failed(
                            "Dışa aktarma beklenmedik şekilde durdu".into(),
                        ));
                        break;
                    }
                }
            }
        }

        let mut snap_done = None;
        if let Some(rx) = &self.snapshot_rx {
            match rx.try_recv() {
                Ok(res) => snap_done = Some(res),
                Err(mpsc::TryRecvError::Disconnected) => {
                    snap_done = Some(Err("Kare kaydedilemedi".to_string()));
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(80));
                }
            }
        }
        if let Some(res) = snap_done {
            self.snapshot_rx = None;
            return match res {
                Ok(path) => {
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("kare.png");
                    reveal_in_file_manager(&path);
                    Some(EditorOutcome::Toast(format!("Kare kaydedildi: {name}")))
                }
                Err(e) => Some(EditorOutcome::Toast(format!("Kare kaydedilemedi: {e}"))),
            };
        }

        if let Some(msg) = done_msg {
            self.export_rx = None;
            self.export_progress = None;
            self.export_cancel = None;
            match msg {
                ExportMsg::Done { kind, label, path } => match kind {
                    ExportKind::LibraryVideo => {
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("klip");
                        return Some(EditorOutcome::ClipExported(format!("{label} hazır: {name}")));
                    }
                    ExportKind::AssetOrExternal => {
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("dosya");
                        reveal_in_file_manager(&path);
                        return Some(EditorOutcome::Toast(format!("{label} hazır: {name}")));
                    }
                    ExportKind::OneOffDiscord => {
                        if let Some(prev) = self.discord_ready_path.replace(path) {
                            remove_one_off_discord_export(&prev);
                        }
                        return Some(EditorOutcome::Toast(
                            "Discord klibi hazır! Panoya kopyalayıp Ctrl+V ile yapıştırabilirsiniz."
                                .into(),
                        ));
                    }
                },
                ExportMsg::Cancelled => {
                    return Some(EditorOutcome::Toast("Dışa aktarma iptal edildi".into()))
                }
                ExportMsg::Failed(e) => return Some(EditorOutcome::Toast(format!("Hata: {e}"))),
                ExportMsg::Progress(_) => {}
            }
        }

        None
    }

    fn start_fast_trim_export(&mut self) {
        if self.export_rx.is_some() {
            return;
        }
        let ext = self
            .clip
            .file_path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("mp4");
        let out_path = suggest_export_path(&self.clip.file_path, "kirpilmis", ext);
        let req = TrimRequest {
            input_path: self.clip.file_path.clone(),
            output_path: out_path.clone(),
            start_secs: self.timeline.start,
            end_secs: self.timeline.end,
            mode: TrimMode::FastCopy,
            audio_mode: AudioExportMode::KeepSeparateTracks,
            audio_stream_count: self.clip.audio_streams.len(),
            audio_mixes: self.mixes.clone(),
            edit: VideoEditOptions::default(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_job = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let label = "Hızlı Kırpma".to_string();
        self.export_progress = Some((format!("{label} sürüyor…"), 0.0));
        self.export_cancel = Some(cancel);
        self.export_rx = Some(rx);

        thread::spawn(move || {
            let res = trim_video(&req, &cancel_job, |p| {
                let _ = tx.send(ExportMsg::Progress(p as f32));
            });
            match res {
                Ok(_path) => {
                    let _ = tx.send(ExportMsg::Done {
                        kind: ExportKind::LibraryVideo,
                        label,
                        path: out_path,
                    });
                }
                Err(rustrec_media::MediaError::Cancelled) => {
                    let _ = tx.send(ExportMsg::Cancelled);
                }
                Err(e) => {
                    let _ = tx.send(ExportMsg::Failed(e.to_string()));
                }
            }
        });
    }

    fn start_modal_export(&mut self, state: &ExportModalState, save_as: bool) -> bool {
        if self.export_rx.is_some() {
            return false;
        }
        let (suffix, ext) = state.default_suffix_and_ext();
        let suggested = suggest_export_path(&self.clip.file_path, suffix, ext);
        let out_path = if save_as {
            let default_name = suggested
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("klip");
            let filter_name = match state.kind {
                ExportTargetKind::Video => match state.container {
                    ExportContainer::Mp4 => "MP4 Video",
                    ExportContainer::Mkv => "MKV Video",
                    ExportContainer::WebM => "WebM Video",
                },
                ExportTargetKind::Gif => "GIF Animasyonu",
                ExportTargetKind::Audio => match state.audio_format {
                    AudioOnlyFormat::Mp3 => "MP3 Ses",
                    AudioOnlyFormat::Wav => "WAV Ses",
                },
            };
            let mut dialog = rfd::FileDialog::new()
                .set_file_name(default_name)
                .add_filter(filter_name, &[ext]);
            if let Some(dir) = suggested.parent() {
                dialog = dialog.set_directory(dir);
            }
            let Some(mut chosen) = dialog.save_file() else {
                return false;
            };
            if chosen
                .extension()
                .and_then(|e| e.to_str())
                .is_none_or(|e| !e.eq_ignore_ascii_case(ext))
            {
                chosen.set_extension(ext);
            }
            chosen
        } else {
            suggested
        };

        let crop = state.crop_override.unwrap_or(self.edit_aspect_crop);
        let fade_secs = self.edit_fade.secs();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_job = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();

        match state.kind {
            ExportTargetKind::Video => {
                let is_library_video =
                    !save_as || out_path.parent() == self.clip.file_path.parent();
                let done_kind = if is_library_video {
                    ExportKind::LibraryVideo
                } else {
                    ExportKind::AssetOrExternal
                };
                let label = match state.preset {
                    ExportPreset::ShortsReels => "Shorts / Reels".to_string(),
                    ExportPreset::WebM => "WebM Dışa Aktarma".to_string(),
                    _ => format!("{} Dışa Aktarma", state.container.extension().to_uppercase()),
                };
                let req = TrimRequest {
                    input_path: self.clip.file_path.clone(),
                    output_path: out_path.clone(),
                    start_secs: self.timeline.start,
                    end_secs: self.timeline.end,
                    mode: TrimMode::AccurateReencode,
                    audio_mode: state.audio_mode,
                    audio_stream_count: self.clip.audio_streams.len(),
                    audio_mixes: self.mixes.clone(),
                    edit: VideoEditOptions {
                        speed: self.edit_speed,
                        fade_in_secs: fade_secs,
                        fade_out_secs: fade_secs,
                        aspect_crop: crop,
                        normalize_audio: state.normalize_audio,
                        container: state.container,
                        resolution: state.resolution,
                        fps: state.fps,
                        quality: state.quality,
                        cut_ranges: self.timeline.cut_ranges.clone(),
                        mute_ranges: self.mute_ranges.clone(),
                    },
                };
                self.export_progress = Some((format!("{label} sürüyor…"), 0.0));
                self.export_cancel = Some(cancel);
                self.export_rx = Some(rx);
                thread::spawn(move || {
                    let res = trim_video(&req, &cancel_job, |p| {
                        let _ = tx.send(ExportMsg::Progress(p as f32));
                    });
                    match res {
                        Ok(_) => {
                            let _ = tx.send(ExportMsg::Done {
                                kind: done_kind,
                                label,
                                path: out_path,
                            });
                        }
                        Err(rustrec_media::MediaError::Cancelled) => {
                            let _ = tx.send(ExportMsg::Cancelled);
                        }
                        Err(e) => {
                            let _ = tx.send(ExportMsg::Failed(e.to_string()));
                        }
                    }
                });
            }
            ExportTargetKind::Gif => {
                let label = "GIF Dışa Aktarma".to_string();
                let req = GifExportRequest {
                    input_path: self.clip.file_path.clone(),
                    output_path: out_path.clone(),
                    start_secs: self.timeline.start,
                    end_secs: self.timeline.end,
                    max_height: state.gif_height,
                    fps: state.gif_fps,
                    speed: self.edit_speed,
                    aspect_crop: crop,
                    cut_ranges: self.timeline.cut_ranges.clone(),
                };
                self.export_progress = Some((format!("{label} sürüyor…"), 0.0));
                self.export_cancel = Some(cancel);
                self.export_rx = Some(rx);
                thread::spawn(move || {
                    let res = export_gif(&req, &cancel_job, |p| {
                        let _ = tx.send(ExportMsg::Progress(p as f32));
                    });
                    match res {
                        Ok(_) => {
                            let _ = tx.send(ExportMsg::Done {
                                kind: ExportKind::AssetOrExternal,
                                label,
                                path: out_path,
                            });
                        }
                        Err(rustrec_media::MediaError::Cancelled) => {
                            let _ = tx.send(ExportMsg::Cancelled);
                        }
                        Err(e) => {
                            let _ = tx.send(ExportMsg::Failed(e.to_string()));
                        }
                    }
                });
            }
            ExportTargetKind::Audio => {
                let fmt_lbl = state.audio_format.extension().to_uppercase();
                let label = format!("Ses ({fmt_lbl})");
                let req = AudioOnlyExportRequest {
                    input_path: self.clip.file_path.clone(),
                    output_path: out_path.clone(),
                    start_secs: self.timeline.start,
                    end_secs: self.timeline.end,
                    format: state.audio_format,
                    audio_stream_count: self.clip.audio_streams.len(),
                    audio_mixes: self.mixes.clone(),
                    speed: self.edit_speed,
                    fade_in_secs: fade_secs,
                    fade_out_secs: fade_secs,
                    normalize_audio: state.normalize_audio,
                    cut_ranges: self.timeline.cut_ranges.clone(),
                    mute_ranges: self.mute_ranges.clone(),
                };
                self.export_progress = Some((format!("{label} dışa aktarılıyor…"), 0.0));
                self.export_cancel = Some(cancel);
                self.export_rx = Some(rx);
                thread::spawn(move || {
                    let res = export_audio_only(&req, &cancel_job, |p| {
                        let _ = tx.send(ExportMsg::Progress(p as f32));
                    });
                    match res {
                        Ok(_) => {
                            let _ = tx.send(ExportMsg::Done {
                                kind: ExportKind::AssetOrExternal,
                                label,
                                path: out_path,
                            });
                        }
                        Err(rustrec_media::MediaError::Cancelled) => {
                            let _ = tx.send(ExportMsg::Cancelled);
                        }
                        Err(e) => {
                            let _ = tx.send(ExportMsg::Failed(e.to_string()));
                        }
                    }
                });
            }
        }
        true
    }

    fn start_discord_export(&mut self) {
        if self.export_rx.is_some() {
            return;
        }
        let out_path = prepare_one_off_discord_output(&self.config, &self.clip.file_path);
        let req = DiscordExportRequest {
            input_path: self.clip.file_path.clone(),
            output_path: out_path.clone(),
            start_secs: Some(self.timeline.start),
            end_secs: Some(self.timeline.end),
            target_mb: self.config.export.discord_target_mb,
            audio_kbps: self.config.export.discord_audio_kbps,
            audio_mixes: self.mixes.clone(),
            cut_ranges: self.timeline.cut_ranges.clone(),
            mute_ranges: self.mute_ranges.clone(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_job = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        self.export_progress = Some(("Discord (<10 MB) sıkıştırılıyor…".to_string(), 0.0));
        self.export_cancel = Some(cancel);
        self.export_rx = Some(rx);

        thread::spawn(move || {
            let res = export_for_discord(&req, &cancel_job, |p| {
                let _ = tx.send(ExportMsg::Progress(p as f32));
            });
            match res {
                Ok(_) => {
                    let _ = tx.send(ExportMsg::Done {
                        kind: ExportKind::OneOffDiscord,
                        label: "Discord (<10 MB)".to_string(),
                        path: out_path,
                    });
                }
                Err(rustrec_media::MediaError::Cancelled) => {
                    let _ = tx.send(ExportMsg::Cancelled);
                }
                Err(e) => {
                    let _ = tx.send(ExportMsg::Failed(e.to_string()));
                }
            }
        });
    }

    pub fn show(&mut self, ctx: &egui::Context) -> EditorOutcome {
        let mut outcome = EditorOutcome::None;

        if let Some(bg_out) = self.poll_background(ctx) {
            outcome = bg_out;
        }

        // Klavye kısayolları (metin kutusu odaklı değilken)
        if !ctx.wants_keyboard_input() && !self.confirm_delete {
            let modal_open = self.export_modal.is_some();
            let mut close = false;
            let mut close_modal = false;
            let mut toggle_fs = false;
            let mut toggle_play = false;
            let mut seek_delta = 0.0f64;
            let mut step_dir: Option<bool> = None;
            let mut set_in = false;
            let mut set_out = false;
            let mut toggle_cut = false;
            let mut undo_trim = false;
            let mut toggle_mute = false;

            ctx.input(|i| {
                if i.key_pressed(egui::Key::Escape) {
                    if modal_open {
                        close_modal = true;
                    } else if self.fullscreen {
                        toggle_fs = true;
                    } else {
                        close = true;
                    }
                }
                if modal_open {
                    return;
                }
                if i.key_pressed(egui::Key::Space) {
                    toggle_play = true;
                }
                if i.key_pressed(egui::Key::ArrowLeft) {
                    if i.modifiers.shift {
                        step_dir = Some(false);
                    } else {
                        seek_delta = -1.0;
                    }
                }
                if i.key_pressed(egui::Key::ArrowRight) {
                    if i.modifiers.shift {
                        step_dir = Some(true);
                    } else {
                        seek_delta = 1.0;
                    }
                }
                if i.key_pressed(egui::Key::I) {
                    set_in = true;
                }
                if i.key_pressed(egui::Key::O) {
                    set_out = true;
                }
                if i.key_pressed(egui::Key::B) {
                    toggle_cut = true;
                }
                if (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(egui::Key::Z) {
                    undo_trim = true;
                }
                if i.key_pressed(egui::Key::M) {
                    toggle_mute = true;
                }
                if i.key_pressed(egui::Key::F) {
                    toggle_fs = true;
                }
            });

            if close_modal {
                self.export_modal = None;
            }
            if close {
                self.teardown();
                return EditorOutcome::Close;
            }
            if toggle_fs {
                self.fullscreen = !self.fullscreen;
            }
            if toggle_play {
                self.player.set_play_bounds(self.timeline.start, self.timeline.end);
                self.player.toggle_pause();
                self.skip_cuts_if_playing();
            }
            if seek_delta != 0.0 {
                self.player.seek_relative(seek_delta);
            }
            if let Some(fwd) = step_dir {
                self.player.step_frame(fwd);
            }
            if set_in && self.timeline.set_in_at_playhead() {
                self.apply_trim_bounds_change(Some(TrimHandle::Start), false);
            }
            if set_out && self.timeline.set_out_at_playhead() {
                self.apply_trim_bounds_change(Some(TrimHandle::End), false);
            }
            if toggle_cut {
                self.toggle_cut_at_playhead();
            }
            if undo_trim && self.timeline.undo_trim() {
                self.apply_trim_bounds_change(None, false);
            }
            if toggle_mute {
                let m = !self.player.is_muted();
                self.player.set_muted(m);
            }
        }

        // Sağ panel (tam ekranda gizli)
        if !self.fullscreen {
            egui::SidePanel::right("editor_right_panel")
                .exact_width(312.0)
                .frame(
                    egui::Frame::NONE
                        .fill(BG_PANEL)
                        .inner_margin(Margin::same(14))
                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("KLİP DÜZENLEYİCİ")
                                .size(11.5)
                                .strong()
                                .color(TEXT_MUTED),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .button(RichText::new("Kapat").size(12.0).color(TEXT_PRIMARY))
                                .on_hover_text("Kapat (Esc)")
                                .clicked()
                            {
                                self.teardown();
                                outcome = EditorOutcome::Close;
                            }
                        });
                    });
                    ui.add_space(10.0);

                    let busy = self.export_rx.is_some();

                    egui::ScrollArea::vertical()
                        .max_height((ui.available_height() - 48.0).max(160.0))
                        .show(ui, |ui| {
                            // DIŞA AKTAR kartı
                            section_card_frame().show(ui, |ui| {
                                ui.label(
                                    RichText::new("DIŞA AKTAR")
                                        .size(11.0)
                                        .strong()
                                        .color(ACCENT_TEAL),
                                );
                                ui.add_space(6.0);

                                let discord_btn = egui::Button::new(
                                    RichText::new("Discord İçin Küçült (<10 MB)")
                                        .color(Color32::WHITE)
                                        .strong(),
                                )
                                .fill(ACCENT_DISCORD)
                                .min_size(egui::vec2(ui.available_width(), 36.0));
                                if ui.add_enabled(!busy, discord_btn).clicked() {
                                    self.start_discord_export();
                                }

                                if let Some(dpath) = self.discord_ready_path.clone() {
                                    ui.add_space(6.0);
                                    let size_lbl = fs::metadata(&dpath)
                                        .map(|m| format_size(m.len()))
                                        .unwrap_or_else(|_| "<10 MB".to_string());
                                    egui::Frame::NONE
                                        .fill(Color32::from_rgb(0x1f, 0x26, 0x3b))
                                        .stroke(Stroke::new(1.0_f32, ACCENT_DISCORD))
                                        .corner_radius(CornerRadius::same(8))
                                        .inner_margin(Margin::same(8))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "Discord klibi hazır · {size_lbl}"
                                                ))
                                                .strong()
                                                .color(TEXT_PRIMARY),
                                            );
                                            ui.add_space(4.0);
                                            ui.horizontal(|ui| {
                                                if ui.button("Panoya Kopyala").clicked() {
                                                    match copy_file_to_clipboard(&dpath) {
                                                        Ok(()) => {
                                                            outcome = EditorOutcome::Toast(
                                                                "Panoya kopyalandı — Discord'da Ctrl+V yapın."
                                                                    .into(),
                                                            );
                                                        }
                                                        Err(e) => {
                                                            outcome = EditorOutcome::Toast(
                                                                format!("Hata: {e}"),
                                                            );
                                                        }
                                                    }
                                                }
                                                if ui.button("Klasör").clicked() {
                                                    reveal_in_file_manager(&dpath);
                                                }
                                            });
                                        });
                                }

                                ui.add_space(6.0);
                                let has_edits = self.has_active_edits();
                                ui.columns(2, |cols| {
                                    let fast_btn = egui::Button::new("Hızlı Kırp")
                                        .fill(BG_CARD_HOVER)
                                        .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                                        .min_size(egui::vec2(cols[0].available_width(), 32.0));
                                    let fast_resp = cols[0].add_enabled(!busy && !has_edits, fast_btn);
                                    if has_edits {
                                        fast_resp.on_disabled_hover_text(
                                            "Kesit, bölgesel susturma, hız, kadraj, geçiş veya ses dengeleme açıkken kayıpsız kopya kullanılamaz. Dışa Aktar… seçeneğini kullanın.",
                                        );
                                    } else if fast_resp
                                        .on_hover_text("Yeniden kodlamadan anında kırpar")
                                        .clicked()
                                    {
                                        self.start_fast_trim_export();
                                    }

                                    let exp_btn = egui::Button::new(
                                        RichText::new("Dışa Aktar…")
                                            .color(TEXT_ON_PRIMARY)
                                            .strong(),
                                    )
                                    .fill(ACCENT_PRIMARY)
                                    .stroke(Stroke::NONE)
                                    .min_size(egui::vec2(cols[1].available_width(), 32.0));
                                    if cols[1].add_enabled(!busy, exp_btn).clicked() {
                                        self.export_modal = Some(ExportModalState::new(
                                            self.edit_normalize_audio,
                                        ));
                                    }
                                });

                                if let Some((title, frac)) = &self.export_progress {
                                    ui.add_space(8.0);
                                    ui.label(RichText::new(title).size(11.5).color(TEXT_MUTED));
                                    ui.add(egui::ProgressBar::new(*frac).show_percentage());
                                    if ui.button("İptal").clicked() {
                                        if let Some(c) = &self.export_cancel {
                                            c.store(true, Ordering::Release);
                                        }
                                    }
                                }
                            });

                            ui.add_space(10.0);

                            // DÜZENLEME kartı (varsayılan kapalı)
                            section_card_frame().show(ui, |ui| {
                                let edit_header = if self.has_active_edits() {
                                    "DÜZENLEME · Aktif"
                                } else {
                                    "DÜZENLEME"
                                };
                                egui::CollapsingHeader::new(
                                    RichText::new(edit_header)
                                        .size(11.0)
                                        .strong()
                                        .color(if self.has_active_edits() {
                                            ACCENT_PRIMARY
                                        } else {
                                            TEXT_MUTED
                                        }),
                                )
                                .id_salt("editor_edit_controls")
                                .default_open(false)
                                .show(ui, |ui| {
                                    ui.add_space(4.0);
                                    ui.label(RichText::new("Hız").size(11.5).color(TEXT_MUTED));
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                                        for sp in SPEED_OPTIONS {
                                            let selected = (self.edit_speed - sp).abs() < 0.02;
                                            if compact_pill(ui, &format_speed(sp), selected)
                                                .clicked()
                                            {
                                                self.set_edit_speed(sp);
                                            }
                                        }
                                    });

                                    ui.add_space(6.0);
                                    ui.label(RichText::new("Kadraj").size(11.5).color(TEXT_MUTED));
                                    segmented_pill_row(
                                        ui,
                                        &mut self.edit_aspect_crop,
                                        &[
                                            (AspectCrop::Original, "Orijinal"),
                                            (AspectCrop::Portrait9x16, "9:16"),
                                            (AspectCrop::Square1x1, "1:1"),
                                        ],
                                    );

                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new("Geçiş (Fade)")
                                            .size(11.5)
                                            .color(TEXT_MUTED),
                                    );
                                    segmented_pill_row(
                                        ui,
                                        &mut self.edit_fade,
                                        &[
                                            (FadePreset::None, "Yok"),
                                            (FadePreset::HalfSec, "0.5 sn"),
                                            (FadePreset::OneSec, "1 sn"),
                                        ],
                                    );

                                    ui.add_space(8.0);
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("Ses Dengele")
                                                .size(12.0)
                                                .color(TEXT_PRIMARY),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                toggle_switch(ui, &mut self.edit_normalize_audio);
                                            },
                                        );
                                    });

                                    ui.add_space(8.0);
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new("Kesitler").size(11.5).color(TEXT_MUTED));
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if (!self.timeline.cut_ranges.is_empty()
                                                    || self.timeline.pending_cut_start.is_some())
                                                    && ui
                                                        .add(
                                                            egui::Button::new(
                                                                RichText::new("Temizle")
                                                                    .size(11.0)
                                                                    .color(TEXT_MUTED),
                                                            )
                                                            .fill(Color32::TRANSPARENT)
                                                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
                                                        )
                                                        .clicked()
                                                {
                                                    self.timeline.clear_cuts();
                                                }
                                                let cut_pending =
                                                    self.timeline.pending_cut_start.is_some();
                                                let cut_lbl = if cut_pending {
                                                    "Kesit Bitir"
                                                } else {
                                                    "Kesit Başlat"
                                                };
                                                if ui
                                                    .add(
                                                        egui::Button::new(
                                                            RichText::new(cut_lbl).size(11.0).color(
                                                                if cut_pending {
                                                                    ACCENT_RED
                                                                } else {
                                                                    TEXT_PRIMARY
                                                                },
                                                            ),
                                                        )
                                                        .fill(if cut_pending {
                                                            Color32::from_rgba_unmultiplied(
                                                                0xe0, 0x4f, 0x4f, 0x26,
                                                            )
                                                        } else {
                                                            BG_CARD_HOVER
                                                        })
                                                        .stroke(Stroke::new(
                                                            1.0_f32,
                                                            if cut_pending {
                                                                ACCENT_RED
                                                            } else {
                                                                BORDER_STRONG
                                                            },
                                                        )),
                                                    )
                                                    .on_hover_text("Ara bölüm çıkar (B)")
                                                    .clicked()
                                                {
                                                    self.toggle_cut_at_playhead();
                                                }
                                            },
                                        );
                                    });
                                    if !self.timeline.cut_ranges.is_empty() {
                                        ui.add_space(4.0);
                                        let mut remove_cut: Option<usize> = None;
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                                            for (idx, cut) in
                                                self.timeline.cut_ranges.iter().enumerate()
                                            {
                                                let lbl = format!(
                                                    "{} – {} ×",
                                                    format_duration(cut.start_secs),
                                                    format_duration(cut.end_secs)
                                                );
                                                if ui
                                                    .add(
                                                        egui::Button::new(
                                                            RichText::new(lbl)
                                                                .size(11.0)
                                                                .color(TEXT_PRIMARY),
                                                        )
                                                        .fill(Color32::from_rgba_unmultiplied(
                                                            0xe0, 0x4f, 0x4f, 0x22,
                                                        ))
                                                        .stroke(Stroke::new(
                                                            1.0_f32,
                                                            Color32::from_rgba_unmultiplied(
                                                                0xe0, 0x4f, 0x4f, 0x80,
                                                            ),
                                                        ))
                                                        .corner_radius(CornerRadius::same(12)),
                                                    )
                                                    .on_hover_text("Kesiti kaldır")
                                                    .clicked()
                                                {
                                                    remove_cut = Some(idx);
                                                }
                                            }
                                        });
                                        if let Some(idx) = remove_cut {
                                            self.timeline.remove_cut_at(idx);
                                        }
                                    }

                                    if self.mic_stream_index.is_some() {
                                        ui.add_space(8.0);
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new("Mikrofon Susturma")
                                                    .size(11.5)
                                                    .color(TEXT_MUTED),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if (!self.mute_ranges.is_empty()
                                                        || self.pending_mute_start.is_some())
                                                        && ui
                                                            .add(
                                                                egui::Button::new(
                                                                    RichText::new("Temizle")
                                                                        .size(11.0)
                                                                        .color(TEXT_MUTED),
                                                                )
                                                                .fill(Color32::TRANSPARENT)
                                                                .stroke(Stroke::new(
                                                                    1.0_f32,
                                                                    BORDER_SUBTLE,
                                                                )),
                                                            )
                                                            .clicked()
                                                    {
                                                        self.mute_ranges.clear();
                                                        self.pending_mute_start = None;
                                                        self.sync_mute_state();
                                                    }
                                                    let m_pending =
                                                        self.pending_mute_start.is_some();
                                                    let m_lbl = if m_pending {
                                                        "Bitir"
                                                    } else {
                                                        "Başlat"
                                                    };
                                                    if ui
                                                        .add(
                                                            egui::Button::new(
                                                                RichText::new(m_lbl)
                                                                    .size(11.0)
                                                                    .color(if m_pending {
                                                                        ACCENT_RED
                                                                    } else {
                                                                        TEXT_PRIMARY
                                                                    }),
                                                            )
                                                            .fill(if m_pending {
                                                                Color32::from_rgba_unmultiplied(
                                                                    0xe0, 0x4f, 0x4f, 0x26,
                                                                )
                                                            } else {
                                                                BG_CARD_HOVER
                                                            })
                                                            .stroke(Stroke::new(
                                                                1.0_f32,
                                                                if m_pending {
                                                                    ACCENT_RED
                                                                } else {
                                                                    BORDER_STRONG
                                                                },
                                                            )),
                                                        )
                                                        .on_hover_text(
                                                            "Mikrofon kanalını belirli aralıkta sustur",
                                                        )
                                                        .clicked()
                                                    {
                                                        self.toggle_mic_mute_at_playhead();
                                                    }
                                                },
                                            );
                                        });
                                        if !self.mute_ranges.is_empty() {
                                            ui.add_space(4.0);
                                            let mut remove_mute: Option<usize> = None;
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing =
                                                    egui::vec2(4.0, 4.0);
                                                for (idx, mr) in
                                                    self.mute_ranges.iter().enumerate()
                                                {
                                                    let lbl = format!(
                                                        "{} – {} ×",
                                                        format_duration(mr.start_secs),
                                                        format_duration(mr.end_secs)
                                                    );
                                                    if ui
                                                        .add(
                                                            egui::Button::new(
                                                                RichText::new(lbl)
                                                                    .size(11.0)
                                                                    .color(TEXT_PRIMARY),
                                                            )
                                                            .fill(Color32::from_rgba_unmultiplied(
                                                                0xf5, 0xb9, 0x42, 0x22,
                                                            ))
                                                            .stroke(Stroke::new(
                                                                1.0_f32,
                                                                Color32::from_rgba_unmultiplied(
                                                                    0xf5, 0xb9, 0x42, 0x80,
                                                                ),
                                                            ))
                                                            .corner_radius(CornerRadius::same(12)),
                                                        )
                                                        .on_hover_text("Susturma aralığını kaldır")
                                                        .clicked()
                                                    {
                                                        remove_mute = Some(idx);
                                                    }
                                                }
                                            });
                                            if let Some(idx) = remove_mute {
                                                self.mute_ranges.remove(idx);
                                                self.sync_mute_state();
                                            }
                                        }
                                    }

                                    ui.add_space(8.0);
                                    let snap_busy = self.snapshot_rx.is_some();
                                    let snap_btn = egui::Button::new("Kareyi Kaydet (PNG)")
                                        .fill(BG_CARD_HOVER)
                                        .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                                        .min_size(egui::vec2(ui.available_width(), 30.0));
                                    if ui
                                        .add_enabled(!snap_busy, snap_btn)
                                        .on_hover_text("Mevcut kareyi PNG görseli olarak kaydeder")
                                        .clicked()
                                    {
                                        self.start_capture_frame();
                                    }
                                });
                            });

                            ui.add_space(10.0);

                            // KLİP DETAYLARI kartı
                            section_card_frame().show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("KLİP DETAYLARI")
                                            .size(11.0)
                                            .strong()
                                            .color(ACCENT_TEAL),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let (star_rect, star_resp) = ui.allocate_exact_size(
                                                egui::vec2(26.0, 24.0),
                                                egui::Sense::click(),
                                            );
                                            ui.painter().rect_filled(
                                                star_rect,
                                                CornerRadius::same(6),
                                                if self.clip.favorite {
                                                    Color32::from_rgba_unmultiplied(
                                                        0xf5, 0xb9, 0x42, 0x26,
                                                    )
                                                } else {
                                                    BG_CARD_HOVER
                                                },
                                            );
                                            draw_star_icon(
                                                ui.painter(),
                                                star_rect.center(),
                                                6.5,
                                                self.clip.favorite,
                                                if self.clip.favorite {
                                                    ACCENT_STAR
                                                } else {
                                                    TEXT_MUTED
                                                },
                                            );
                                            if star_resp.on_hover_text("Favori").clicked() {
                                                let mut updated = self.clip.clone();
                                                updated.favorite = !self.clip.favorite;
                                                if update_clip_metadata(&updated, &self.config)
                                                    .is_ok()
                                                {
                                                    self.clip = updated;
                                                    outcome = EditorOutcome::ClipUpdated;
                                                }
                                            }
                                        },
                                    );
                                });

                                ui.add_space(4.0);
                                ui.label(RichText::new("Başlık").size(11.5).color(TEXT_MUTED));
                                ui.horizontal(|ui| {
                                    let field_w = (ui.available_width() - 72.0).max(110.0);
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.title_input)
                                            .desired_width(field_w),
                                    );
                                    if ui
                                        .add_enabled(!busy, egui::Button::new("Kaydet"))
                                        .clicked()
                                    {
                                        let stem = self.title_input.trim().to_string();
                                        if !stem.is_empty()
                                            && stem != clip_display_title(&self.clip)
                                        {
                                            // Windows'ta ffmpeg.exe açık dosya kilidini tutabileceği için önce durdur.
                                            self.player.stop_for_file_op();
                                            match rename_clip(&self.clip, &stem, &self.config) {
                                                Ok(updated) => {
                                                    self.player
                                                        .set_path(updated.file_path.clone());
                                                    self.player.reload_current();
                                                    self.title_input =
                                                        clip_display_title(&updated);
                                                    self.clip = updated;
                                                    outcome = EditorOutcome::ClipUpdated;
                                                }
                                                Err(e) => {
                                                    self.player.reload_current();
                                                    outcome = EditorOutcome::Toast(format!(
                                                        "Yeniden adlandırılamadı: {e}"
                                                    ));
                                                }
                                            }
                                        }
                                    }
                                });

                                ui.add_space(6.0);
                                ui.label(RichText::new("Açıklama").size(11.5).color(TEXT_MUTED));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.desc_input)
                                        .hint_text(RichText::new("Kısa not…").color(TEXT_MUTED))
                                        .desired_width(f32::INFINITY),
                                );
                                ui.add_space(4.0);
                                ui.label(RichText::new("Etiketler").size(11.5).color(TEXT_MUTED));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.tags_input)
                                        .hint_text(
                                            RichText::new("clutch, mirage").color(TEXT_MUTED),
                                        )
                                        .desired_width(f32::INFINITY),
                                );
                                ui.add_space(6.0);
                                let save_meta = egui::Button::new("Bilgileri Kaydet")
                                    .fill(BG_CARD_HOVER)
                                    .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                                    .min_size(egui::vec2(ui.available_width(), 30.0));
                                if ui.add(save_meta).clicked() {
                                    let tags: Vec<String> = self
                                        .tags_input
                                        .split(',')
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(ToOwned::to_owned)
                                        .collect();
                                    let mut updated = self.clip.clone();
                                    updated.description = self.desc_input.trim().to_string();
                                    updated.tags = tags;
                                    match update_clip_metadata(&updated, &self.config) {
                                        Ok(()) => {
                                            self.clip = updated;
                                            outcome = EditorOutcome::ClipUpdated;
                                        }
                                        Err(e) => {
                                            outcome = EditorOutcome::Toast(format!("Hata: {e}"));
                                        }
                                    }
                                }
                            });

                            ui.add_space(10.0);

                            // DOSYA BİLGİLERİ kartı
                            section_card_frame().show(ui, |ui| {
                                ui.label(
                                    RichText::new("DOSYA BİLGİLERİ")
                                        .size(11.0)
                                        .strong()
                                        .color(ACCENT_TEAL),
                                );
                                ui.add_space(6.0);
                                egui::Grid::new("editor_file_info")
                                    .num_columns(2)
                                    .spacing([12.0, 5.0])
                                    .show(ui, |ui| {
                                        ui.label(RichText::new("Oyun").color(TEXT_MUTED).size(12.0));
                                        ui.label(
                                            RichText::new(&self.clip.game.name)
                                                .color(TEXT_PRIMARY)
                                                .size(12.0),
                                        );
                                        ui.end_row();

                                        ui.label(
                                            RichText::new("Tarih").color(TEXT_MUTED).size(12.0),
                                        );
                                        ui.label(
                                            RichText::new(format_clip_datetime(
                                                self.clip.created_at,
                                            ))
                                            .color(TEXT_PRIMARY)
                                            .size(12.0),
                                        );
                                        ui.end_row();

                                        ui.label(
                                            RichText::new("Görüntü").color(TEXT_MUTED).size(12.0),
                                        );
                                        ui.label(
                                            RichText::new(format!(
                                                "{}×{} · {:.0} fps",
                                                self.clip.width, self.clip.height, self.clip.fps
                                            ))
                                            .color(TEXT_PRIMARY)
                                            .size(12.0),
                                        );
                                        ui.end_row();

                                        ui.label(
                                            RichText::new("Boyut").color(TEXT_MUTED).size(12.0),
                                        );
                                        ui.label(
                                            RichText::new(format_size(self.clip.file_size_bytes))
                                                .color(TEXT_PRIMARY)
                                                .size(12.0),
                                        );
                                        ui.end_row();

                                        ui.label(
                                            RichText::new("Oynatıcı").color(TEXT_MUTED).size(12.0),
                                        );
                                        let (pw, ph, pfps) = self.player.preview_dimensions();
                                        ui.label(
                                            RichText::new(format!(
                                                "{pw}×{ph} · {pfps} fps · {}",
                                                self.player.active_decode_label()
                                            ))
                                            .color(TEXT_PRIMARY)
                                            .size(12.0),
                                        );
                                        ui.end_row();
                                    });
                                ui.add_space(8.0);
                                let copy_btn = egui::Button::new(
                                    RichText::new("Panoya Kopyala")
                                        .color(TEXT_PRIMARY)
                                        .strong(),
                                )
                                .fill(BG_CARD_HOVER)
                                .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                                .min_size(egui::vec2(ui.available_width(), 30.0));
                                if ui.add(copy_btn).clicked() {
                                    match copy_file_to_clipboard(&self.clip.file_path) {
                                        Ok(()) => {
                                            outcome = EditorOutcome::Toast(
                                                "Klip panoya kopyalandı — Ctrl+V ile yapıştırabilirsiniz."
                                                    .into(),
                                            );
                                        }
                                        Err(e) => {
                                            outcome = EditorOutcome::Toast(format!("Hata: {e}"));
                                        }
                                    }
                                }
                                ui.add_space(4.0);
                                ui.columns(2, |cols| {
                                    let rev = egui::Button::new("Klasörde Göster")
                                        .min_size(egui::vec2(cols[0].available_width(), 30.0));
                                    if cols[0].add(rev).clicked() {
                                        reveal_in_file_manager(&self.clip.file_path);
                                    }
                                    let ext = egui::Button::new("Harici Aç")
                                        .min_size(egui::vec2(cols[1].available_width(), 30.0));
                                    if cols[1].add(ext).clicked() {
                                        open_external_player(&self.clip.file_path);
                                    }
                                });
                            });
                        });

                    ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                        let del_btn =
                            egui::Button::new(RichText::new("Klibi Sil").color(ACCENT_RED).strong())
                                .fill(Color32::from_rgba_unmultiplied(0xef, 0x44, 0x44, 0x18))
                                .stroke(Stroke::new(1.0_f32, ACCENT_RED))
                                .min_size(egui::vec2(ui.available_width(), 34.0));
                        if ui.add(del_btn).clicked() {
                            self.confirm_delete = true;
                        }
                    });
                });
        }

        // Alt zaman çizelgesi güvertesi
        egui::TopBottomPanel::bottom("editor_deck")
            .frame(
                egui::Frame::NONE
                    .fill(BG_DECK)
                    .inner_margin(Margin::symmetric(16, 12))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                // Kontrol satırı
                ui.horizontal(|ui| {
                    let play_txt = if self.player.is_paused() {
                        "Oynat"
                    } else {
                        "Duraklat"
                    };
                    if ui
                        .add(
                            egui::Button::new(RichText::new(play_txt).strong())
                                .fill(BG_CARD_HOVER)
                                .stroke(Stroke::new(1.0_f32, BORDER_STRONG)),
                        )
                        .on_hover_text("Oynat / Duraklat (Space)")
                        .clicked()
                    {
                        self.player.set_play_bounds(self.timeline.start, self.timeline.end);
                        self.player.toggle_pause();
                        self.skip_cuts_if_playing();
                    }
                    let mute_txt = if self.player.is_muted() {
                        "Sessiz"
                    } else {
                        "Ses"
                    };
                    if ui
                        .add(
                            egui::Button::new(mute_txt)
                                .fill(if self.player.is_muted() {
                                    Color32::from_rgba_unmultiplied(0xef, 0x44, 0x44, 0x24)
                                } else {
                                    BG_CARD
                                })
                                .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
                        )
                        .on_hover_text("Sessiz (M)")
                        .clicked()
                    {
                        let next = !self.player.is_muted();
                        self.player.set_muted(next);
                    }
                    let mut vol = self.player.volume();
                    if ui
                        .add(egui::Slider::new(&mut vol, 0.0..=1.0).show_value(false))
                        .changed()
                    {
                        self.player.set_volume(vol);
                    }

                    // Oynatma hızı
                    let cur_speed = self.edit_speed;
                    egui::ComboBox::from_id_salt("editor_speed")
                        .width(64.0)
                        .selected_text(format_speed(cur_speed))
                        .show_ui(ui, |ui| {
                            for sp in SPEED_OPTIONS {
                                if ui
                                    .selectable_label(
                                        (cur_speed - sp).abs() < 0.02,
                                        format_speed(sp),
                                    )
                                    .clicked()
                                {
                                    self.set_edit_speed(sp);
                                }
                            }
                        });

                    if ui
                        .button("[ Başlangıç")
                        .on_hover_text("Başlangıcı bu ana ayarla (I)")
                        .clicked()
                        && self.timeline.set_in_at_playhead()
                    {
                        self.apply_trim_bounds_change(Some(TrimHandle::Start), false);
                    }
                    if ui
                        .button("Bitiş ]")
                        .on_hover_text("Bitişi bu ana ayarla (O)")
                        .clicked()
                        && self.timeline.set_out_at_playhead()
                    {
                        self.apply_trim_bounds_change(Some(TrimHandle::End), false);
                    }

                    let cut_pending = self.timeline.pending_cut_start.is_some();
                    let cut_btn_lbl = if cut_pending {
                        "Kesit Bitir"
                    } else {
                        "Kesit Başlat"
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(cut_btn_lbl).size(12.0).color(if cut_pending {
                                    ACCENT_RED
                                } else {
                                    TEXT_PRIMARY
                                }),
                            )
                            .fill(if cut_pending {
                                Color32::from_rgba_unmultiplied(0xe0, 0x4f, 0x4f, 0x26)
                            } else {
                                BG_CARD
                            })
                            .stroke(Stroke::new(
                                1.0_f32,
                                if cut_pending {
                                    ACCENT_RED
                                } else {
                                    BORDER_SUBTLE
                                },
                            )),
                        )
                        .on_hover_text("Seçili aralık içinden bölüm çıkar (B)")
                        .clicked()
                    {
                        self.toggle_cut_at_playhead();
                    }

                    let eff_opts = VideoEditOptions {
                        speed: self.edit_speed,
                        cut_ranges: self.timeline.cut_ranges.clone(),
                        ..VideoEditOptions::default()
                    };
                    let eff_len = effective_output_duration(
                        self.timeline.start,
                        self.timeline.end,
                        &eff_opts,
                    );
                    let dur_label = if !self.timeline.cut_ranges.is_empty() {
                        format!(
                            "{} – {} (Net {})",
                            format_duration(self.timeline.start),
                            format_duration(self.timeline.end),
                            format_duration(eff_len)
                        )
                    } else {
                        format!(
                            "{} – {} ({})",
                            format_duration(self.timeline.start),
                            format_duration(self.timeline.end),
                            format_duration(eff_len)
                        )
                    };
                    ui.label(
                        RichText::new(dur_label)
                            .size(12.0)
                            .strong()
                            .color(ACCENT_TEAL),
                    );

                    if self.timeline.can_undo()
                        && ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Geri Al").size(11.5).color(TEXT_MUTED),
                                )
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
                            )
                            .on_hover_text("Son kırpma değişikliğini geri al (Ctrl+Z)")
                            .clicked()
                        && self.timeline.undo_trim()
                    {
                        self.apply_trim_bounds_change(None, false);
                    }

                    if self.timeline.is_trimmed()
                        && ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Sıfırla").size(11.5).color(TEXT_MUTED),
                                )
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
                            )
                            .on_hover_text("Kırpmayı tüm klibe sıfırla")
                            .clicked()
                        && self.timeline.reset_trim()
                    {
                        self.apply_trim_bounds_change(None, false);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let fs_lbl = if self.fullscreen {
                            "Küçült"
                        } else {
                            "Tam Ekran"
                        };
                        if ui
                            .button(fs_lbl)
                            .on_hover_text("Tam Ekran (F)")
                            .clicked()
                        {
                            self.fullscreen = !self.fullscreen;
                        }
                        let spd_lbl = if (self.edit_speed - self.edit_speed.round()).abs() < 0.01 {
                            format!("{:.0}x", self.edit_speed)
                        } else {
                            let s = format!("{:.2}", self.edit_speed);
                            format!("{}x", s.trim_end_matches('0').trim_end_matches('.'))
                        };
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(&spd_lbl).size(11.5).strong().color(
                                        if (self.edit_speed - 1.0).abs() > 0.01 {
                                            TEXT_PRIMARY
                                        } else {
                                            TEXT_MUTED
                                        },
                                    ),
                                )
                                .fill(if (self.edit_speed - 1.0).abs() > 0.01 {
                                    BG_CARD_HOVER
                                } else {
                                    Color32::TRANSPARENT
                                })
                                .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
                            )
                            .on_hover_text("Oynatma hızını değiştir (0.5x – 2x)")
                            .clicked()
                        {
                            const STEPS: [f64; 6] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
                            let next_idx = STEPS
                                .iter()
                                .position(|&s| (s - self.edit_speed).abs() < 0.05)
                                .map(|i| (i + 1) % STEPS.len())
                                .unwrap_or(2);
                            self.set_edit_speed(STEPS[next_idx]);
                        }
                        ui.label(
                            RichText::new(format!(
                                "{} / {}",
                                format_duration(self.timeline.position),
                                format_duration(self.timeline.duration)
                            ))
                            .monospace()
                            .color(TEXT_PRIMARY),
                        );
                    });
                });

                ui.add_space(6.0);
                let tl_action = self.timeline.show(ui);
                if tl_action.range_changed {
                    self.apply_trim_bounds_change(None, false);
                }
                if let Some(handle) = tl_action.trim_drag_finished {
                    self.apply_trim_bounds_change(Some(handle), true);
                }
                if let Some((t, exact)) = tl_action.seek {
                    self.player.seek(t, exact);
                }

                // Kanal bazlı ses mikseri (3+ kanallı kliplerde yalnızca bağımsız izler gösterilir)
                if !self.mixes.is_empty() {
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        let mut changed = false;
                        for (pos, mix) in self.mixes.iter_mut().enumerate() {
                            let stream_title = self
                                .clip
                                .audio_streams
                                .get(mix.stream_index)
                                .and_then(|s| s.title.as_deref())
                                .filter(|s| !s.trim().is_empty())
                                .map(ToOwned::to_owned);
                            let label = stream_title
                                .unwrap_or_else(|| format!("Kanal {}", pos + 1));
                            let m_lbl = if mix.muted { "Kapalı" } else { "Açık" };
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(m_lbl).size(11.5).color(if mix.muted {
                                            TEXT_MUTED
                                        } else {
                                            TEXT_PRIMARY
                                        }),
                                    )
                                    .fill(if mix.muted {
                                        BG_CARD
                                    } else {
                                        BG_CARD_HOVER
                                    }),
                                )
                                .clicked()
                            {
                                mix.muted = !mix.muted;
                                changed = true;
                            }
                            ui.label(RichText::new(label).size(11.5).color(TEXT_MUTED));
                            let mut pct = (mix.volume * 100.0).round() as i32;
                            let slider_resp =
                                ui.add(egui::Slider::new(&mut pct, 0..=200).suffix("%"));
                            if slider_resp.changed() {
                                mix.volume = pct as f64 / 100.0;
                                if !slider_resp.dragged() {
                                    changed = true;
                                }
                            }
                            if slider_resp.drag_stopped() {
                                changed = true;
                            }
                            ui.add_space(12.0);
                        }
                        if changed {
                            self.player.set_audio_mixer(self.mixes.clone());
                        }
                    });
                }

                ui.label(
                    RichText::new(
                        "Kısayollar: Space Oynat/Duraklat · Sol/Sağ ±1 sn · Shift+Sol/Sağ Kare · I/O Kırp · B Kesit · Ctrl+Z Geri Al · M Sessiz · F Tam Ekran · Esc Geri",
                    )
                    .size(11.0)
                    .color(TEXT_MUTED),
                );
            });

        // Orta video sahnesi
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(BG_STAGE))
            .show(ctx, |ui| {
                self.timeline.position = self.player.position();
                let avail = ui.available_size();
                let ppp = ctx.pixels_per_point().max(1.0);
                let hint_w = (avail.x * ppp).max(0.0).round() as u32;
                let hint_h = (avail.y * ppp).max(0.0).round() as u32;
                if hint_w > 0 && hint_h > 0 {
                    self.player.set_viewport_hint(hint_w, hint_h);
                }
                let mut toggle_click = false;
                if let Some(tex) = self.player.tick(ctx) {
                    let tex_size = tex.size_vec2();
                    let scale = (avail.x / tex_size.x.max(1.0))
                        .min(avail.y / tex_size.y.max(1.0))
                        .max(0.01);
                    let draw_size = tex_size * scale;
                    let pad = (avail - draw_size) * 0.5;
                    ui.add_space(pad.y.max(0.0));
                    ui.horizontal(|ui| {
                        ui.add_space(pad.x.max(0.0));
                        let resp = ui.add(
                            egui::Image::from_texture(tex)
                                .fit_to_exact_size(draw_size)
                                .sense(egui::Sense::click()),
                        );
                        if self.edit_aspect_crop != AspectCrop::Original {
                            draw_crop_guide_overlay(
                                ui.painter(),
                                resp.rect,
                                self.edit_aspect_crop,
                            );
                        }
                        if resp.clicked() {
                            toggle_click = true;
                        }
                    });
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.label(RichText::new("Video yükleniyor…").color(TEXT_MUTED));
                    });
                }
                self.skip_cuts_if_playing();
                if toggle_click {
                    self.player.set_play_bounds(self.timeline.start, self.timeline.end);
                    self.player.toggle_pause();
                    self.skip_cuts_if_playing();
                }
            });

        // Dışa Aktar modalı
        if self.export_modal.is_some() {
            let mut close_modal = false;
            let mut trigger_export: Option<bool> = None;
            if let Some(mut modal) = self.export_modal.take() {
                egui::Window::new("Dışa Aktar")
                    .collapsible(false)
                    .resizable(false)
                    .fixed_size(egui::vec2(480.0, 0.0))
                    .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                    .frame(
                        egui::Frame::NONE
                            .fill(BG_PANEL)
                            .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(Margin::same(18)),
                    )
                    .show(ctx, |ui| {
                        ui.label(
                            RichText::new("HAZIR PROFİL")
                                .size(11.0)
                                .strong()
                                .color(TEXT_MUTED),
                        );
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                            for (preset, label) in [
                                (ExportPreset::StandardMp4, "Standart MP4"),
                                (ExportPreset::ShortsReels, "Shorts / Reels (9:16)"),
                                (ExportPreset::Gif, "GIF"),
                                (ExportPreset::AudioMp3, "Ses (MP3)"),
                                (ExportPreset::WebM, "WebM"),
                            ] {
                                if compact_pill(ui, label, modal.preset == preset).clicked() {
                                    modal.apply_preset(preset);
                                }
                            }
                        });

                        ui.add_space(12.0);
                        egui::Frame::NONE
                            .fill(BG_CARD)
                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                match modal.kind {
                                    ExportTargetKind::Video => {
                                        modal_option_row(ui, "Dosya Biçimi", |ui| {
                                            segmented_pill_row(
                                                ui,
                                                &mut modal.container,
                                                &[
                                                    (ExportContainer::Mp4, "MP4"),
                                                    (ExportContainer::Mkv, "MKV"),
                                                    (ExportContainer::WebM, "WebM"),
                                                ],
                                            );
                                        });
                                        ui.add_space(6.0);
                                        modal_option_row(ui, "Çözünürlük", |ui| {
                                            segmented_pill_row(
                                                ui,
                                                &mut modal.resolution,
                                                &[
                                                    (ExportResolution::Original, "Orijinal"),
                                                    (ExportResolution::P1080, "1080p"),
                                                    (ExportResolution::P720, "720p"),
                                                ],
                                            );
                                        });
                                        ui.add_space(6.0);
                                        modal_option_row(ui, "FPS", |ui| {
                                            segmented_pill_row(
                                                ui,
                                                &mut modal.fps,
                                                &[
                                                    (ExportFps::Original, "Orijinal"),
                                                    (ExportFps::Fps60, "60"),
                                                    (ExportFps::Fps30, "30"),
                                                ],
                                            );
                                        });
                                        ui.add_space(6.0);
                                        modal_option_row(ui, "Kalite", |ui| {
                                            segmented_pill_row(
                                                ui,
                                                &mut modal.quality,
                                                &[
                                                    (ExportQuality::High, "Yüksek"),
                                                    (ExportQuality::Balanced, "Dengeli"),
                                                    (ExportQuality::Compact, "Küçük"),
                                                ],
                                            );
                                        });
                                        ui.add_space(6.0);
                                        modal_option_row(ui, "Ses", |ui| {
                                            segmented_pill_row(
                                                ui,
                                                &mut modal.audio_mode,
                                                &[
                                                    (AudioExportMode::MixToStereo, "Birleştir"),
                                                    (
                                                        AudioExportMode::KeepSeparateTracks,
                                                        "Ayrı İzler",
                                                    ),
                                                ],
                                            );
                                        });
                                    }
                                    ExportTargetKind::Gif => {
                                        modal_option_row(ui, "Çözünürlük", |ui| {
                                            segmented_pill_row(
                                                ui,
                                                &mut modal.gif_height,
                                                &[(480, "480p"), (720, "720p")],
                                            );
                                        });
                                        ui.add_space(6.0);
                                        modal_option_row(ui, "FPS", |ui| {
                                            segmented_pill_row(
                                                ui,
                                                &mut modal.gif_fps,
                                                &[(15, "15 FPS"), (20, "20 FPS")],
                                            );
                                        });
                                    }
                                    ExportTargetKind::Audio => {
                                        modal_option_row(ui, "Dosya Biçimi", |ui| {
                                            segmented_pill_row(
                                                ui,
                                                &mut modal.audio_format,
                                                &[
                                                    (AudioOnlyFormat::Mp3, "MP3"),
                                                    (AudioOnlyFormat::Wav, "WAV"),
                                                ],
                                            );
                                        });
                                        ui.add_space(6.0);
                                        modal_option_row(ui, "Ses Dengele", |ui| {
                                            toggle_switch(ui, &mut modal.normalize_audio);
                                        });
                                    }
                                }
                            });

                        ui.add_space(10.0);
                        let eff_crop = modal.crop_override.unwrap_or(self.edit_aspect_crop);
                        let summary = self.format_edit_summary(eff_crop, modal.normalize_audio);
                        egui::Frame::NONE
                            .fill(BG_INPUT)
                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::symmetric(10, 7))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(RichText::new(summary).size(11.5).color(TEXT_MUTED));
                            });

                        ui.add_space(14.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let primary_btn = egui::Button::new(
                                RichText::new("Kütüphaneye Aktar")
                                    .color(TEXT_ON_PRIMARY)
                                    .strong(),
                            )
                            .fill(ACCENT_PRIMARY)
                            .stroke(Stroke::NONE)
                            .min_size(egui::vec2(0.0, 32.0));
                            if ui.add(primary_btn).clicked() {
                                trigger_export = Some(false);
                            }

                            let save_as_btn = egui::Button::new("Farklı Kaydet…")
                                .fill(BG_CARD_HOVER)
                                .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                                .min_size(egui::vec2(0.0, 32.0));
                            if ui.add(save_as_btn).clicked() {
                                trigger_export = Some(true);
                            }

                            let cancel_btn = egui::Button::new("Vazgeç")
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                                .min_size(egui::vec2(0.0, 32.0));
                            if ui.add(cancel_btn).clicked() {
                                close_modal = true;
                            }
                        });
                    });

                if let Some(save_as) = trigger_export {
                    if self.start_modal_export(&modal, save_as) {
                        close_modal = true;
                    }
                }
                if !close_modal {
                    self.export_modal = Some(modal);
                }
            }
        }

        // Silme onay penceresi
        if self.confirm_delete {
            egui::Window::new("Klip silinsin mi?")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "\"{}\" diskten kalıcı olarak silinecek.",
                            clip_display_title(&self.clip)
                        ))
                        .color(TEXT_PRIMARY),
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("Vazgeç").clicked() {
                            self.confirm_delete = false;
                        }
                        let del_btn = egui::Button::new(
                            RichText::new("Sil").color(Color32::WHITE).strong(),
                        )
                        .fill(ACCENT_RED);
                        if ui.add(del_btn).clicked() {
                            self.confirm_delete = false;
                            let id = self.clip.id.clone();
                            // Windows'ta açık dosya tanıtıcısını serbest bırakmadan remove_file os error 32 verir.
                            self.media_cancel.store(true, Ordering::Release);
                            self.player.stop_for_file_op();
                            let remove_res = fs::remove_file(&self.clip.file_path);
                            match remove_res {
                                Ok(()) => {
                                    delete_clip_caches(&self.config, &id);
                                    self.teardown();
                                    outcome = EditorOutcome::ClipDeleted(id);
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                    delete_clip_caches(&self.config, &id);
                                    self.teardown();
                                    outcome = EditorOutcome::ClipDeleted(id);
                                }
                                Err(e) => {
                                    self.player.reload_current();
                                    outcome = EditorOutcome::Toast(format!(
                                        "Klip silinemedi: {e}"
                                    ));
                                }
                            }
                        }
                    });
                });
        }

        outcome
    }
}

fn format_speed(speed: f64) -> String {
    if (speed - 0.75).abs() < 0.02 {
        "0.75x".to_string()
    } else if (speed - speed.round()).abs() < 0.02 {
        format!("{:.0}x", speed.round())
    } else {
        format!("{speed:.1}x")
    }
}

fn compact_pill(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
    let fill = if selected { ACCENT_PRIMARY } else { BG_INPUT };
    let border = if selected {
        Stroke::NONE
    } else {
        Stroke::new(1.0_f32, BORDER_SUBTLE)
    };
    let fg = if selected {
        TEXT_ON_PRIMARY
    } else {
        TEXT_MUTED
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(11.5).strong().color(fg))
            .fill(fill)
            .stroke(border)
            .corner_radius(CornerRadius::same(14))
            .min_size(egui::vec2(0.0, 24.0)),
    )
}

fn modal_option_row(ui: &mut egui::Ui, label: &str, add_control: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(12.5).color(TEXT_PRIMARY));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            add_control(ui);
        });
    });
}

fn draw_crop_guide_overlay(painter: &egui::Painter, rect: egui::Rect, crop: AspectCrop) {
    let target_aspect = match crop {
        AspectCrop::Original => return,
        AspectCrop::Portrait9x16 => 9.0_f32 / 16.0_f32,
        AspectCrop::Square1x1 => 1.0_f32,
    };
    let src_w = rect.width().max(1.0);
    let src_h = rect.height().max(1.0);
    let src_aspect = src_w / src_h;

    let crop_rect = if src_aspect > target_aspect {
        let cw = src_h * target_aspect;
        let x0 = rect.center().x - cw * 0.5;
        egui::Rect::from_min_max(egui::pos2(x0, rect.top()), egui::pos2(x0 + cw, rect.bottom()))
    } else {
        let ch = src_w / target_aspect;
        let y0 = rect.center().y - ch * 0.5;
        egui::Rect::from_min_max(egui::pos2(rect.left(), y0), egui::pos2(rect.right(), y0 + ch))
    };

    let scrim = Color32::from_black_alpha(145);
    if crop_rect.left() > rect.left() {
        painter.rect_filled(
            egui::Rect::from_min_max(rect.left_top(), egui::pos2(crop_rect.left(), rect.bottom())),
            CornerRadius::ZERO,
            scrim,
        );
    }
    if crop_rect.right() < rect.right() {
        painter.rect_filled(
            egui::Rect::from_min_max(egui::pos2(crop_rect.right(), rect.top()), rect.right_bottom()),
            CornerRadius::ZERO,
            scrim,
        );
    }
    if crop_rect.top() > rect.top() {
        painter.rect_filled(
            egui::Rect::from_min_max(rect.left_top(), egui::pos2(rect.right(), crop_rect.top())),
            CornerRadius::ZERO,
            scrim,
        );
    }
    if crop_rect.bottom() < rect.bottom() {
        painter.rect_filled(
            egui::Rect::from_min_max(egui::pos2(rect.left(), crop_rect.bottom()), rect.right_bottom()),
            CornerRadius::ZERO,
            scrim,
        );
    }

    painter.rect_stroke(
        crop_rect,
        CornerRadius::ZERO,
        Stroke::new(1.5_f32, ACCENT_TEAL),
        egui::StrokeKind::Inside,
    );

    let badge = match crop {
        AspectCrop::Portrait9x16 => "9:16",
        AspectCrop::Square1x1 => "1:1",
        AspectCrop::Original => "",
    };
    let label_pos = egui::pos2(crop_rect.left() + 8.0, crop_rect.top() + 8.0);
    let badge_rect = egui::Rect::from_min_size(label_pos, egui::vec2(36.0, 20.0));
    painter.rect_filled(badge_rect, CornerRadius::same(4), Color32::from_black_alpha(175));
    painter.text(
        badge_rect.center(),
        egui::Align2::CENTER_CENTER,
        badge,
        egui::FontId::proportional(11.0),
        ACCENT_TEAL,
    );
}
