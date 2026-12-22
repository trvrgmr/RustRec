use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Local, Utc};
use rustrec_core::{
    configure_background_command, resolve_bundled_binary, AppConfig, CaptureTarget, QualityPreset,
    RecorderState, VideoCodec,
};
use windows_sys::Win32::Foundation::{BOOL, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};

use crate::args::LaunchOptions;
use crate::discover::{MonitorInfo, SystemCapabilities};
use crate::error::RecorderError;
use crate::windows_audio::{
    spawn_audio_pipe, AudioCaptureHandle, CAPTURE_CHANNELS, CAPTURE_SAMPLE_RATE,
};

const MAX_STDERR_LINES: usize = 40;
const SEGMENT_SECS: u32 = 2;
const STARTUP_CHECK_WINDOW: Duration = Duration::from_millis(4500);

struct MonitorEnumEntry {
    info: MonitorInfo,
    left: i32,
    top: i32,
}

unsafe extern "system" fn monitor_enum_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let entries = &mut *(lparam as *mut Vec<MonitorEnumEntry>);
    let mut mi: MONITORINFOEXW = std::mem::zeroed();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(hmon, std::ptr::addr_of_mut!(mi.monitorInfo)) != 0 {
        let rc = mi.monitorInfo.rcMonitor;
        let width = (rc.right - rc.left).max(1) as u32;
        let height = (rc.bottom - rc.top).max(1) as u32;
        let idx = entries.len() + 1;
        entries.push(MonitorEnumEntry {
            info: MonitorInfo {
                name: format!("DISPLAY{idx}"),
                width,
                height,
            },
            left: rc.left,
            top: rc.top,
        });
    }
    1
}

fn ensure_dpi_aware() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::SetProcessDPIAware();
    });
}

fn list_windows_monitor_entries() -> Vec<MonitorEnumEntry> {
    ensure_dpi_aware();
    let mut entries: Vec<MonitorEnumEntry> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(monitor_enum_proc),
            (&mut entries as *mut Vec<MonitorEnumEntry>) as LPARAM,
        );
    }
    if entries.is_empty() {
        return vec![MonitorEnumEntry {
            info: MonitorInfo {
                name: "DISPLAY1".to_string(),
                width: 1920,
                height: 1080,
            },
            left: 0,
            top: 0,
        }];
    }
    entries
}

pub fn list_windows_monitors() -> Vec<MonitorInfo> {
    list_windows_monitor_entries()
        .into_iter()
        .map(|e| e.info)
        .collect()
}

fn query_ffmpeg_encoders() -> Vec<String> {
    let ffmpeg = resolve_bundled_binary("ffmpeg");
    let mut cmd = Command::new(&ffmpeg);
    configure_background_command(&mut cmd);
    let Ok(output) = cmd.args(["-hide_banner", "-encoders"]).output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut found = Vec::new();
    for enc in [
        "h264_nvenc",
        "hevc_nvenc",
        "av1_nvenc",
        "h264_amf",
        "hevc_amf",
        "av1_amf",
        "h264_qsv",
        "hevc_qsv",
        "av1_qsv",
        "libx264",
    ] {
        if text.contains(enc) {
            found.push(enc.to_string());
        }
    }
    found
}

pub fn query_windows_system_info() -> Result<SystemCapabilities, RecorderError> {
    let encoders = query_ffmpeg_encoders();
    let mut codecs = Vec::new();
    if encoders.iter().any(|e| e.starts_with("h264_") || e == "libx264") {
        codecs.push("h264".to_string());
    }
    if encoders.iter().any(|e| e.starts_with("hevc_")) {
        codecs.push("hevc".to_string());
    }
    if encoders.iter().any(|e| e.starts_with("av1_")) {
        codecs.push("av1".to_string());
    }
    let gpu_vendor = if encoders.iter().any(|e| e.ends_with("_nvenc")) {
        Some("nvidia".to_string())
    } else if encoders.iter().any(|e| e.ends_with("_amf")) {
        Some("amd".to_string())
    } else if encoders.iter().any(|e| e.ends_with("_qsv")) {
        Some("intel".to_string())
    } else {
        None
    };

    Ok(SystemCapabilities {
        display_server: Some("windows".to_string()),
        supports_app_audio: false,
        gsr_version: Some("ffmpeg-dxgi".to_string()),
        gpu_vendor,
        card_path: None,
        video_codecs: codecs,
        containers: vec!["mp4".to_string(), "mkv".to_string()],
        monitors: list_windows_monitors(),
        supports_portal: false,
    })
}

fn candidate_encoders(codec: VideoCodec, available: &[String]) -> Vec<&'static str> {
    let preferred: &[&str] = match codec {
        VideoCodec::Hevc => &["hevc_nvenc", "hevc_amf", "hevc_qsv", "libx264"],
        VideoCodec::Av1 => &["av1_nvenc", "av1_amf", "av1_qsv", "libx264"],
        VideoCodec::H264 | VideoCodec::Auto => &["h264_nvenc", "h264_amf", "h264_qsv", "libx264"],
    };
    let mut list: Vec<&'static str> = preferred
        .iter()
        .copied()
        .filter(|c| available.iter().any(|a| a == c))
        .collect();
    if !list.contains(&"libx264") {
        list.push("libx264");
    }
    list
}

fn is_ddagrab_failure(err: &RecorderError) -> bool {
    let lower = err.to_string().to_ascii_lowercase();
    if lower.contains("parsed_scale_d3d11") || lower.contains("scale_d3d11") {
        return false;
    }
    lower.contains("parsed_ddagrab")
        || lower.contains("failed duplicating output")
        || lower.contains("desktop duplication")
        || lower.contains("output_idx")
}

fn quality_cq(preset: QualityPreset) -> u32 {
    match preset {
        QualityPreset::Medium => 23,
        QualityPreset::High => 19,
        QualityPreset::VeryHigh => 16,
        QualityPreset::Ultra => 13,
    }
}

fn max_bitrate_mbps(config: &AppConfig) -> u32 {
    let target_w = if config.recorder.resolution.width > 0 {
        config.recorder.resolution.width
    } else {
        list_windows_monitor_entries()
            .get(monitor_output_idx(&config.recorder.capture_target))
            .map(|m| m.info.width)
            .unwrap_or(1920)
    };
    let base = if target_w >= 3840 {
        60
    } else if target_w >= 2560 {
        35
    } else {
        22
    };
    match config.recorder.quality {
        QualityPreset::Medium => (base * 2) / 3,
        QualityPreset::High => base,
        QualityPreset::VeryHigh => (base * 5) / 4,
        QualityPreset::Ultra => (base * 3) / 2,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureMode {
    DdagrabD3d11,
    DdagrabCpu,
    Gdigrab,
}

fn supports_d3d11_input(encoder: &str) -> bool {
    encoder.ends_with("_nvenc") || encoder.ends_with("_amf")
}

fn probe_duration_secs(path: &Path) -> Option<f64> {
    let ffprobe = resolve_bundled_binary("ffprobe");
    let mut cmd = Command::new(&ffprobe);
    configure_background_command(&mut cmd);
    let out = cmd
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim().parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0)
}

fn monitor_output_idx(target: &CaptureTarget) -> usize {
    if let CaptureTarget::Monitor(name) = target {
        if let Some(num_str) = name
            .trim()
            .strip_prefix("DISPLAY")
            .or_else(|| name.trim().strip_prefix("display"))
        {
            if let Ok(idx) = num_str.parse::<usize>() {
                return idx.saturating_sub(1);
            }
        }
    }
    0
}

pub struct ReplayRecorder {
    binary: PathBuf,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    audio_handles: Vec<AudioCaptureHandle>,
    started_at: Option<DateTime<Utc>>,
    output_dir: Option<PathBuf>,
    ring_dir: Option<PathBuf>,
    replay_seconds: u32,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    last_error: Option<String>,
}

impl Default for ReplayRecorder {
    fn default() -> Self {
        Self::new(resolve_bundled_binary("ffmpeg"))
    }
}

impl ReplayRecorder {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            child: None,
            stdin: None,
            audio_handles: Vec::new(),
            started_at: None,
            output_dir: None,
            ring_dir: None,
            replay_seconds: 120,
            stderr_tail: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES))),
            last_error: None,
        }
    }

    pub fn stderr_logs(&self) -> Vec<String> {
        self.stderr_tail
            .lock()
            .map(|buf| buf.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn stderr_summary(&self) -> String {
        let logs = self.stderr_logs();
        if logs.is_empty() {
            "çıktı yok".to_string()
        } else {
            logs.join(" | ")
        }
    }

    pub fn pid(&mut self) -> Option<u32> {
        self.poll_child_exit();
        self.child.as_ref().map(Child::id)
    }

    pub fn state(&mut self) -> RecorderState {
        self.poll_child_exit();
        if let (Some(child), Some(started_at)) = (&self.child, self.started_at) {
            RecorderState::Recording {
                pid: child.id(),
                started_at,
            }
        } else if let Some(msg) = &self.last_error {
            RecorderState::Error {
                message: msg.clone(),
            }
        } else {
            RecorderState::Stopped
        }
    }

    fn poll_child_exit(&mut self) {
        let exited = match self.child.as_mut() {
            Some(child) => child.try_wait().ok().flatten(),
            None => return,
        };
        if let Some(status) = exited {
            let code = status.code();
            let err = self.stderr_summary();
            self.child = None;
            self.stdin = None;
            self.audio_handles.clear();
            self.started_at = None;
            if !status.success() {
                self.last_error = Some(format!(
                    "FFmpeg beklenmedik şekilde kapandı (kod: {code:?}): {err}"
                ));
            }
        }
    }

    fn launch_ffmpeg(
        &mut self,
        config: &AppConfig,
        ring_dir: &Path,
        mode: CaptureMode,
        encoder: &str,
    ) -> Result<u32, RecorderError> {
        if let Ok(mut buf) = self.stderr_tail.lock() {
            buf.clear();
        }
        let _ = fs::remove_dir_all(ring_dir);
        fs::create_dir_all(ring_dir)?;

        let mut audio_handles = Vec::new();
        if config.audio.desktop.enabled {
            match spawn_audio_pipe("desktop", config.audio.desktop.source.clone(), false) {
                Ok(h) => audio_handles.push(h),
                Err(e) => tracing::warn!(error = %e, "Masaüstü WASAPI sesi başlatılamadı"),
            }
        }
        if config.audio.microphone.enabled {
            match spawn_audio_pipe("mic", config.audio.microphone.source.clone(), true) {
                Ok(h) => audio_handles.push(h),
                Err(e) => tracing::warn!(error = %e, "Mikrofon WASAPI sesi başlatılamadı"),
            }
        }

        let fps = config.recorder.fps;
        let out_idx = monitor_output_idx(&config.recorder.capture_target);
        let draw_mouse = if config.recorder.record_cursor { 1 } else { 0 };
        let cq = quality_cq(config.recorder.quality);
        let maxrate_m = max_bitrate_mbps(config);
        let maxrate = format!("{maxrate_m}M");
        let bufsize = format!("{}M", maxrate_m * 2);
        let wrap = ((config.recorder.replay_seconds / SEGMENT_SECS) + 4).max(8);

        let mut cmd = Command::new(&self.binary);
        configure_background_command(&mut cmd);
        cmd.args(["-hide_banner", "-loglevel", "error"]);

        match mode {
            CaptureMode::DdagrabD3d11 => {
                // Zero-copy GPU hattı: 4K 60fps'de BGRA -> RAM kopyalamasını ve yüksek GPU/RAM kullanımını önler.
                // Doğrudan ddagrab D3D11 dokusu verilir; scale_d3d11 sadece çözünürlük değiştiğinde ve format=nv12 olmadan eklenir
                // (format=nv12 bazı Windows sürücülerinde 0x80070057 E_INVALIDARG texture hatası verir).
                cmd.args(["-filter_threads", "1", "-f", "lavfi", "-i"]);
                let res = config.recorder.resolution;
                let scale_d3d11 = if res.width > 0 && res.height > 0 {
                    let w = (res.width / 2 * 2).max(2);
                    let h = (res.height / 2 * 2).max(2);
                    format!(",scale_d3d11=width={w}:height={h}")
                } else {
                    String::new()
                };
                cmd.arg(format!(
                    "ddagrab=output_idx={out_idx}:framerate={fps}:draw_mouse={draw_mouse}:output_fmt=8bit:dup_frames=1{scale_d3d11}"
                ));
            }
            CaptureMode::DdagrabCpu => {
                cmd.args(["-filter_threads", "1", "-threads", "2", "-f", "lavfi", "-i"]);
                let res = config.recorder.resolution;
                let scale_tail = if res.width > 0 && res.height > 0 {
                    format!(",scale={}:{}", res.width, res.height)
                } else {
                    String::new()
                };
                cmd.arg(format!(
                    "ddagrab=output_idx={out_idx}:framerate={fps}:draw_mouse={draw_mouse}:output_fmt=8bit:dup_frames=1,hwdownload,format=bgra{scale_tail}"
                ));
            }
            CaptureMode::Gdigrab => {
                let entries = list_windows_monitor_entries();
                let mon = match &config.recorder.capture_target {
                    CaptureTarget::Monitor(_) => entries.get(out_idx).or_else(|| entries.first()),
                    _ => entries
                        .iter()
                        .find(|m| m.left == 0 && m.top == 0)
                        .or_else(|| entries.first()),
                };
                cmd.args([
                    "-threads",
                    "2",
                    "-f",
                    "gdigrab",
                    "-framerate",
                    &fps.to_string(),
                    "-draw_mouse",
                    &draw_mouse.to_string(),
                ]);
                if let Some(m) = mon {
                    cmd.args([
                        "-offset_x",
                        &m.left.to_string(),
                        "-offset_y",
                        &m.top.to_string(),
                        "-video_size",
                        &format!("{}x{}", m.info.width, m.info.height),
                    ]);
                }
                cmd.args(["-i", "desktop"]);
            }
        }

        for handle in &audio_handles {
            cmd.args([
                "-f",
                "s16le",
                "-ar",
                &CAPTURE_SAMPLE_RATE.to_string(),
                "-ac",
                &CAPTURE_CHANNELS.to_string(),
                "-i",
                &handle.pipe_name,
            ]);
        }

        cmd.args(["-map", "0:v:0"]);
        for i in 0..audio_handles.len() {
            cmd.args(["-map", &format!("{}:a:0", i + 1)]);
        }

        if mode == CaptureMode::Gdigrab {
            let res = config.recorder.resolution;
            if res.width > 0 && res.height > 0 {
                cmd.args(["-vf", &format!("scale={}:{}", res.width, res.height)]);
            }
        }

        // Gerçek zamana kilitli 2 saniyelik ana kare (keyframe) aralığı: FPS düşse bile segmentler 2 sn kalır.
        let kf_expr = format!("expr:gte(t,n_forced*{SEGMENT_SECS})");
        let gop = (fps * SEGMENT_SECS).max(30).to_string();
        cmd.args([
            "-fps_mode",
            "cfr",
            "-c:v",
            encoder,
            "-g",
            &gop,
            "-keyint_min",
            &gop,
            "-force_key_frames",
            &kf_expr,
        ]);

        if encoder.ends_with("_nvenc") {
            cmd.args([
                "-preset",
                "p5",
                "-tune",
                "hq",
                "-rc",
                "vbr",
                "-cq",
                &cq.to_string(),
                "-b:v",
                "0",
                "-spatial-aq",
                "1",
                "-temporal-aq",
                "1",
                "-maxrate",
                &maxrate,
                "-bufsize",
                &bufsize,
                "-forced-idr",
                "1",
            ]);
        } else if encoder.ends_with("_amf") {
            cmd.args([
                "-quality",
                "quality",
                "-rc",
                "qvbr",
                "-qvbr_quality_level",
                &cq.to_string(),
                "-maxrate",
                &maxrate,
                "-bufsize",
                &bufsize,
            ]);
        } else if encoder.ends_with("_qsv") {
            cmd.args([
                "-preset",
                "faster",
                "-global_quality",
                &cq.to_string(),
                "-look_ahead",
                "0",
                "-forced_idr",
                "1",
                "-maxrate",
                &maxrate,
                "-bufsize",
                &bufsize,
            ]);
        } else {
            cmd.args([
                "-preset",
                "veryfast",
                "-crf",
                &cq.to_string(),
                "-sc_threshold",
                "0",
                "-maxrate",
                &maxrate,
                "-bufsize",
                &bufsize,
            ]);
        }

        if mode != CaptureMode::DdagrabD3d11 {
            // Intel QSV yalnızca nv12/qsv destekler; yuv420p bazı sürücülerde akışı kilitler.
            let pix_fmt = if encoder.ends_with("_qsv") {
                "nv12"
            } else {
                "yuv420p"
            };
            cmd.args(["-pix_fmt", pix_fmt]);
        }

        if !audio_handles.is_empty() {
            let bitrate = format!("{}k", config.audio.audio_bitrate_kbps.max(64));
            cmd.args(["-c:a", "aac", "-b:a", &bitrate]);
        }

        let seg_pattern = ring_dir.join("seg_%04d.ts");
        cmd.args([
            "-f",
            "segment",
            "-segment_time",
            &SEGMENT_SECS.to_string(),
            "-segment_wrap",
            &wrap.to_string(),
            "-reset_timestamps",
            "1",
        ]);
        cmd.arg(&seg_pattern);

        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    RecorderError::BinaryNotFound(self.binary.display().to_string())
                } else {
                    RecorderError::Io(e)
                }
            })?;

        let pid = child.id();
        let stdin = child.stdin.take();
        let stderr_join = child.stderr.take().map(|stderr| {
            let tail = Arc::clone(&self.stderr_tail);
            thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if let Ok(mut buf) = tail.lock() {
                        if buf.len() >= MAX_STDERR_LINES {
                            buf.pop_front();
                        }
                        buf.push_back(line);
                    }
                }
            })
        });

        // Erken çıkış ve ilk segment yazım kontrolü (yavaş veya kilitlenen GPU encoder'ları yakalar)
        let first_seg = ring_dir.join("seg_0000.ts");
        let mut first_seg_ready = false;
        let deadline = Instant::now() + STARTUP_CHECK_WINDOW;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait()? {
                drop(audio_handles);
                if let Some(join) = stderr_join {
                    let _ = join.join();
                }
                return Err(RecorderError::ProcessExitedEarly {
                    code: status.code(),
                    stderr: self.stderr_summary(),
                });
            }
            if first_seg.metadata().map(|m| m.len() > 0).unwrap_or(false) {
                first_seg_ready = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }

        if !first_seg_ready {
            // FFmpeg kapanmadı ama hiç segment de yazamadı (ör. QSV/ddagrab kilitlenmesi):
            // süreci sonlandır ve bir sonraki yakalama/encoder yedeğine geç.
            let _ = child.kill();
            let _ = child.wait();
            drop(audio_handles);
            if let Some(join) = stderr_join {
                let _ = join.join();
            }
            let detail = self.stderr_summary();
            return Err(RecorderError::ProcessExitedEarly {
                code: None,
                stderr: format!("ilk segment zamanında yazılamadı ({detail})"),
            });
        }

        self.child = Some(child);
        self.stdin = stdin;
        self.audio_handles = audio_handles;
        self.started_at = Some(Utc::now());
        self.last_error = None;
        Ok(pid)
    }

    pub fn start(&mut self, config: &AppConfig, opts: LaunchOptions) -> Result<u32, RecorderError> {
        config.validate()?;
        if let Some(pid) = self.pid() {
            return Err(RecorderError::AlreadyRunning { pid });
        }

        fs::create_dir_all(&opts.output_dir)?;
        let ring_dir = opts.output_dir.join("ring");
        let encoders = query_ffmpeg_encoders();
        let candidates = candidate_encoders(config.recorder.codec, &encoders);

        self.output_dir = Some(opts.output_dir.clone());
        self.ring_dir = Some(ring_dir.clone());
        self.replay_seconds = config.recorder.replay_seconds;

        let mut last_err: Option<RecorderError> = None;
        for mode in [
            CaptureMode::DdagrabD3d11,
            CaptureMode::DdagrabCpu,
            CaptureMode::Gdigrab,
        ] {
            for &encoder in &candidates {
                if mode == CaptureMode::DdagrabD3d11 && !supports_d3d11_input(encoder) {
                    continue;
                }
                match self.launch_ffmpeg(config, &ring_dir, mode, encoder) {
                    Ok(pid) => {
                        tracing::info!(?mode, encoder, pid, "Windows kayıt motoru başlatıldı");
                        return Ok(pid);
                    }
                    Err(err) => {
                        let ddag_failed = matches!(
                            mode,
                            CaptureMode::DdagrabD3d11 | CaptureMode::DdagrabCpu
                        ) && is_ddagrab_failure(&err);
                        tracing::warn!(
                            ?mode,
                            encoder,
                            error = %err,
                            "FFmpeg başlatılamadı; sonraki seçenek deneniyor"
                        );
                        last_err = Some(err);
                        if ddag_failed {
                            break;
                        }
                    }
                }
            }
        }

        let err = last_err.unwrap_or_else(|| {
            RecorderError::IpcError("Hiçbir video yakalama/encoder kombinasyonu başlatılamadı".to_string())
        });
        self.last_error = Some(err.to_string());
        Err(err)
    }

    pub fn save_replay(
        &mut self,
        seconds: Option<u32>,
        _timeout: Duration,
    ) -> Result<Option<PathBuf>, RecorderError> {
        if self.pid().is_none() {
            return Err(RecorderError::NotRunning);
        }
        let ring_dir = self.ring_dir.as_deref().ok_or(RecorderError::NotRunning)?;
        let out_dir = self.output_dir.as_deref().ok_or(RecorderError::NotRunning)?;
        let target_secs = seconds.unwrap_or(self.replay_seconds).max(2);
        let max_segments = ((target_secs / SEGMENT_SECS) + 1) as usize;

        let mut segments: Vec<(SystemTime, PathBuf)> = fs::read_dir(ring_dir)?
            .filter_map(Result::ok)
            .filter_map(|e| {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) != Some("ts") {
                    return None;
                }
                let meta = e.metadata().ok()?;
                if meta.len() == 0 {
                    return None;
                }
                let mtime = meta.modified().ok()?;
                Some((mtime, p))
            })
            .collect();

        segments.sort_by_key(|(t, _)| *t);
        if segments.len() > 1 {
            // Yazılmakta olan en son segmenti atla (yarım MPEG-TS paketi önlenir)
            segments.pop();
        }
        if segments.is_empty() {
            let detail = self.stderr_summary();
            let msg = if detail == "çıktı yok" {
                "Henüz yeterli kayıt segmenti birikmedi (birkaç saniye bekleyin)".to_string()
            } else {
                format!("Henüz kayıt segmenti oluşmadı: {detail}")
            };
            return Err(RecorderError::IpcError(msg));
        }

        let newest_mtime = segments.last().map(|(t, _)| *t).unwrap();
        let cutoff = newest_mtime
            .checked_sub(Duration::from_secs(u64::from(target_secs) + u64::from(SEGMENT_SECS) + 1));
        let time_filtered: Vec<(SystemTime, PathBuf)> = match cutoff {
            Some(c) => segments
                .iter()
                .filter(|(t, _)| *t >= c)
                .cloned()
                .collect(),
            None => segments.clone(),
        };
        let pool = if time_filtered.is_empty() {
            &segments
        } else {
            &time_filtered
        };
        let start_idx = pool.len().saturating_sub(max_segments);
        let chosen: Vec<PathBuf> = pool[start_idx..].iter().map(|(_, p)| p.clone()).collect();

        let stamp = Local::now().format("%Y%m%d_%H%M%S_%3f");
        let list_path = out_dir.join(format!(".concat_{stamp}.txt"));
        let out_path = out_dir.join(format!("replay_{stamp}.mp4"));

        let mut list_file = File::create(&list_path)?;
        for seg in &chosen {
            let escaped = seg
                .to_string_lossy()
                .replace('\\', "/")
                .replace('\'', "'\\''");
            writeln!(list_file, "file '{escaped}'")?;
        }
        drop(list_file);

        let mut cmd = Command::new(&self.binary);
        configure_background_command(&mut cmd);
        let output = cmd
            .args(["-y", "-v", "error", "-f", "concat", "-safe", "0", "-i"])
            .arg(&list_path)
            .args(["-map", "0", "-c", "copy", "-movflags", "+faststart"])
            .arg(&out_path)
            .output()?;
        let _ = fs::remove_file(&list_path);

        if !output.status.success() {
            let _ = fs::remove_file(&out_path);
            return Err(RecorderError::CommandFailed {
                command: "ffmpeg concat replay".to_string(),
                code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }

        // Emniyet kemeri: FPS düşüşü nedeniyle segmentler uzamışsa klibin son `target_secs` saniyesini kes.
        if let Some(actual_secs) = probe_duration_secs(&out_path) {
            if actual_secs > f64::from(target_secs) + 2.5 {
                let trim_path = out_dir.join(format!(".trim_{stamp}.mp4"));
                let sseof = format!("-{target_secs}");
                let mut trim_cmd = Command::new(&self.binary);
                configure_background_command(&mut trim_cmd);
                let trim_out = trim_cmd
                    .args(["-y", "-v", "error", "-sseof", &sseof, "-i"])
                    .arg(&out_path)
                    .args(["-map", "0", "-c", "copy", "-movflags", "+faststart"])
                    .arg(&trim_path)
                    .output();
                if let Ok(o) = trim_out {
                    if o.status.success() && trim_path.metadata().map(|m| m.len() > 0).unwrap_or(false) {
                        let _ = fs::rename(&trim_path, &out_path);
                    } else {
                        let _ = fs::remove_file(&trim_path);
                    }
                }
            }
        }

        Ok(Some(out_path))
    }

    pub fn stop(&mut self, timeout: Duration) -> Result<(), RecorderError> {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"q\n");
            let _ = stdin.flush();
        }
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if child.try_wait()?.is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(30));
            }
            if child.try_wait()?.is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        for handle in self.audio_handles.drain(..) {
            handle.stop();
        }
        if let Some(ring_dir) = self.ring_dir.take() {
            let _ = fs::remove_dir_all(ring_dir);
        }
        self.started_at = None;
        self.last_error = None;
        Ok(())
    }
}

impl Drop for ReplayRecorder {
    fn drop(&mut self) {
        let _ = self.stop(Duration::from_secs(2));
    }
}
