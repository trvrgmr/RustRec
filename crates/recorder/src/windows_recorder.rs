use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Local, Utc};
use rustrec_core::{
    configure_background_command, resolve_bundled_binary, sanitize_app_list, AppConfig,
    AudioConfig, CaptureTarget, ContainerFormat, DesktopAudioMode, QualityPreset, RecorderState,
    ReplayStorage, Resolution, VideoCodec,
};
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{BOOL, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};

use crate::args::LaunchOptions;
use crate::discover::{MonitorInfo, SystemCapabilities};
use crate::error::RecorderError;
use crate::mic_monitor::MicDspSettings;
use crate::windows_audio::{
    spawn_audio_pipe_for_target_with_dsp, AudioCaptureHandle, WindowsAudioCaptureTarget,
    CAPTURE_CHANNELS, CAPTURE_SAMPLE_RATE,
};

const MAX_STDERR_LINES: usize = 40;
const SEGMENT_SECS: u32 = 2;
const STARTUP_CHECK_WINDOW: Duration = Duration::from_millis(4500);
const RAM_RING_EXTRA_SECS: u64 = 4;
const RAM_RING_MAX_BYTES: usize = 1_288_490_188; // 1.2 GiB
const RAM_READ_CHUNK_BYTES: usize = 188 * 348; // 65,424 B — MPEG-TS paket hizalı okuma
const MPEG_TS_PACKET_SIZE: usize = 188;
const ENCODER_CACHE_FILE: &str = "win-encoder-cache.json";
const MIC_NOISE_FILTER: &str = "highpass=f=80,afftdn=nf=-25";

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
        supports_app_audio: true,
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

impl CaptureMode {
    fn as_cache_str(self) -> &'static str {
        match self {
            Self::DdagrabD3d11 => "ddagrab_d3d11",
            Self::DdagrabCpu => "ddagrab_cpu",
            Self::Gdigrab => "gdigrab",
        }
    }

    fn from_cache_str(raw: &str) -> Option<Self> {
        match raw {
            "ddagrab_d3d11" => Some(Self::DdagrabD3d11),
            "ddagrab_cpu" => Some(Self::DdagrabCpu),
            "gdigrab" => Some(Self::Gdigrab),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedEncoderEntry {
    mode: String,
    encoder: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct EncoderCache {
    entries: BTreeMap<String, CachedEncoderEntry>,
}

fn encoder_cache_path(config: &AppConfig) -> PathBuf {
    config
        .general
        .thumbnail_cache_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(&config.general.thumbnail_cache_dir)
        .join(ENCODER_CACHE_FILE)
}

fn encoder_cache_key(codec: VideoCodec, target: &CaptureTarget, res: Resolution) -> String {
    format!(
        "{}|{}|{}x{}",
        codec.as_gsr_arg(),
        target.as_gsr_arg(),
        res.width,
        res.height
    )
}

fn load_encoder_cache(path: &Path) -> EncoderCache {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_encoder_cache(path: &Path, cache: &EncoderCache) {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(json) = serde_json::to_string_pretty(cache) else {
        return;
    };
    let tmp = parent.join(format!(".{ENCODER_CACHE_FILE}.tmp.{}", std::process::id()));
    let write_ok = File::create(&tmp)
        .and_then(|mut f| {
            f.write_all(json.as_bytes())?;
            f.sync_all()
        })
        .is_ok();
    if write_ok {
        if fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

struct RamRingBuffer {
    chunks: VecDeque<(Instant, Vec<u8>)>,
    total_bytes: usize,
    max_age: Duration,
    max_bytes: usize,
}

impl RamRingBuffer {
    fn new(replay_seconds: u32) -> Self {
        Self::with_limits(
            Duration::from_secs(u64::from(replay_seconds) + RAM_RING_EXTRA_SECS),
            RAM_RING_MAX_BYTES,
        )
    }

    fn with_limits(max_age: Duration, max_bytes: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            total_bytes: 0,
            max_age,
            max_bytes,
        }
    }

    fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }

    fn clear(&mut self) {
        self.chunks.clear();
        self.total_bytes = 0;
    }

    fn push(&mut self, now: Instant, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(data.len());
        self.chunks.push_back((now, data));
        self.prune(now);
    }

    fn prune(&mut self, now: Instant) {
        let cutoff = now.checked_sub(self.max_age);
        while self.chunks.len() > 1 {
            let too_old = cutoff
                .zip(self.chunks.front())
                .is_some_and(|(limit, (ts, _))| *ts < limit);
            let too_large = self.total_bytes > self.max_bytes;
            if !too_old && !too_large {
                break;
            }
            if let Some((_, removed)) = self.chunks.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(removed.len());
            }
        }
    }

    fn snapshot_for_seconds(&self, target_secs: u32) -> Vec<Vec<u8>> {
        let Some((newest_at, _)) = self.chunks.back() else {
            return Vec::new();
        };
        let window = Duration::from_secs(u64::from(target_secs) + 2);
        let cutoff = newest_at.checked_sub(window);
        let mut out = Vec::new();
        for (ts, bytes) in &self.chunks {
            if cutoff.is_none_or(|c| *ts >= c) {
                out.push(bytes.clone());
            }
        }
        if out.is_empty() {
            out.extend(self.chunks.iter().map(|(_, b)| b.clone()));
        }
        out
    }
}

fn find_ts_sync_offset(bytes: &[u8]) -> usize {
    const SYNC: u8 = 0x47;
    if bytes.is_empty() {
        return 0;
    }
    let search_limit = bytes.len().min(MPEG_TS_PACKET_SIZE * 2);
    for i in 0..search_limit {
        if bytes[i] != SYNC {
            continue;
        }
        let next1 = i + MPEG_TS_PACKET_SIZE;
        let next2 = i + MPEG_TS_PACKET_SIZE * 2;
        if next1 >= bytes.len() {
            return i;
        }
        if bytes[next1] == SYNC && (next2 >= bytes.len() || bytes[next2] == SYNC) {
            return i;
        }
    }
    0
}

fn is_ts_pat_header(bytes: &[u8], off: usize) -> bool {
    const SYNC: u8 = 0x47;
    if off + 3 >= bytes.len() || bytes[off] != SYNC {
        return false;
    }
    let tei = (bytes[off + 1] & 0x80) != 0;
    let pusi = (bytes[off + 1] & 0x40) != 0;
    let pid_hi = bytes[off + 1] & 0x1F;
    let pid_lo = bytes[off + 2];
    let next_ok = off + MPEG_TS_PACKET_SIZE >= bytes.len()
        || bytes[off + MPEG_TS_PACKET_SIZE] == SYNC;
    !tei && pusi && pid_hi == 0 && pid_lo == 0 && next_ok
}

/// MPEG-TS PAT paketi (sync=0x47, TEI=0, PUSI=1, PID=0) konumunu 188 baytlık paket
/// sınırları boyunca arar; bulunamazsa `find_ts_sync_offset` yedeğine döner.
/// Paket sınırlarına kilitli arama, video/ses yükündeki rastgele `0x47 0x40 0x00`
/// bayt dizilerinin yanlış PAT eşleşmesiyle akış hizasını bozmasını önler.
fn find_ts_pat_or_sync_offset(bytes: &[u8]) -> usize {
    let sync = find_ts_sync_offset(bytes);
    if bytes.len() >= sync + MPEG_TS_PACKET_SIZE {
        let mut i = sync;
        while i + 3 < bytes.len() {
            if is_ts_pat_header(bytes, i) {
                return i;
            }
            i += MPEG_TS_PACKET_SIZE;
        }
    }
    sync
}

fn apply_container_mux_flags(cmd: &mut Command, container: ContainerFormat) {
    if container == ContainerFormat::Mp4 {
        cmd.args(["-movflags", "+faststart+use_metadata_tags"]);
    }
}

fn apply_audio_track_metadata(cmd: &mut Command, labels: &[String]) {
    for (i, label) in labels.iter().enumerate() {
        cmd.args([&format!("-metadata:s:a:{i}"), &format!("title={label}")]);
    }
    if labels.len() >= 3 {
        cmd.args(["-disposition:a:0", "default"]);
        for i in 1..labels.len() {
            cmd.args([&format!("-disposition:a:{i}"), "0"]);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WindowsAudioTrackSpec {
    role: &'static str,
    label: String,
    is_mic: bool,
    target: WindowsAudioCaptureTarget,
}

fn format_app_track_label(label: &str, apps: &[String]) -> String {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        apps.join(", ")
    } else if trimmed == "Sohbet / Uygulama" && apps.len() == 1 {
        format!("Sohbet ({})", apps[0])
    } else {
        trimmed.to_string()
    }
}

fn resolve_windows_audio_plan(audio: &AudioConfig) -> Vec<WindowsAudioTrackSpec> {
    let mut specs = Vec::new();
    let desktop_apps = sanitize_app_list(&audio.desktop_apps);
    let app_apps = sanitize_app_list(&audio.app_track.apps);

    if audio.desktop.enabled {
        let target = match audio.desktop_mode {
            DesktopAudioMode::AllDesktop => {
                if audio.app_track.enabled
                    && audio.app_track.exclude_from_desktop
                    && !app_apps.is_empty()
                {
                    WindowsAudioCaptureTarget::DesktopExcludeApps {
                        fallback_device: audio.desktop.source.clone(),
                        excluded_apps: app_apps.clone(),
                    }
                } else {
                    WindowsAudioCaptureTarget::Device {
                        source: audio.desktop.source.clone(),
                        is_input: false,
                    }
                }
            }
            DesktopAudioMode::ExcludeApps => {
                let mut combined = desktop_apps.clone();
                if audio.app_track.enabled && audio.app_track.exclude_from_desktop {
                    combined.extend(app_apps.iter().cloned());
                }
                let excluded = sanitize_app_list(&combined);
                if !excluded.is_empty() {
                    WindowsAudioCaptureTarget::DesktopExcludeApps {
                        fallback_device: audio.desktop.source.clone(),
                        excluded_apps: excluded,
                    }
                } else {
                    WindowsAudioCaptureTarget::Device {
                        source: audio.desktop.source.clone(),
                        is_input: false,
                    }
                }
            }
            DesktopAudioMode::IncludeApps => {
                if !desktop_apps.is_empty() {
                    WindowsAudioCaptureTarget::IncludeApps { apps: desktop_apps }
                } else {
                    WindowsAudioCaptureTarget::Device {
                        source: audio.desktop.source.clone(),
                        is_input: false,
                    }
                }
            }
        };
        specs.push(WindowsAudioTrackSpec {
            role: "desktop",
            label: "Oyun / Masaüstü".to_string(),
            is_mic: false,
            target,
        });
    }

    if audio.app_track.enabled && !app_apps.is_empty() {
        let label = format_app_track_label(&audio.app_track.label, &app_apps);
        specs.push(WindowsAudioTrackSpec {
            role: "app",
            label,
            is_mic: false,
            target: WindowsAudioCaptureTarget::IncludeApps { apps: app_apps },
        });
    }

    if audio.microphone.enabled {
        specs.push(WindowsAudioTrackSpec {
            role: "mic",
            label: "Mikrofon".to_string(),
            is_mic: true,
            target: WindowsAudioCaptureTarget::Device {
                source: audio.microphone.source.clone(),
                is_input: true,
            },
        });
    }

    specs
}

fn build_audio_filter_graph(
    raw_count: usize,
    mic_pos: Option<usize>,
    mic_noise_suppression: bool,
) -> Option<(String, Vec<String>)> {
    if raw_count == 0 {
        return None;
    }
    if raw_count == 1 {
        return if mic_pos == Some(0) && mic_noise_suppression {
            Some((
                format!("[1:a:0]{MIC_NOISE_FILTER}[a0_clean]"),
                vec!["[a0_clean]".to_string()],
            ))
        } else {
            None
        };
    }

    let mut parts = Vec::with_capacity(raw_count + 1);
    let mut mix_inputs = String::new();
    let mut maps = Vec::with_capacity(raw_count + 1);
    maps.push("[mixed]".to_string());

    for k in 0..raw_count {
        let in_idx = k + 1;
        let prefix = if mic_pos == Some(k) && mic_noise_suppression {
            format!("{MIC_NOISE_FILTER},")
        } else {
            String::new()
        };
        parts.push(format!("[{in_idx}:a:0]{prefix}asplit=2[mix_{k}][iso_{k}]"));
        mix_inputs.push_str(&format!("[mix_{k}]"));
        maps.push(format!("[iso_{k}]"));
    }

    parts.push(format!(
        "{mix_inputs}amix=inputs={raw_count}:duration=longest:dropout_transition=0:normalize=0[mixed]"
    ));
    Some((parts.join(";"), maps))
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
    audio_track_labels: Vec<String>,
    mic_muted: Arc<AtomicBool>,
    ptt_held: Arc<AtomicBool>,
    ram_ring: Option<Arc<Mutex<RamRingBuffer>>>,
    ram_reader_join: Option<JoinHandle<()>>,
    started_at: Option<DateTime<Utc>>,
    output_dir: Option<PathBuf>,
    ring_dir: Option<PathBuf>,
    replay_seconds: u32,
    container: ContainerFormat,
    restart_replay_on_save: bool,
    ring_reset_after: Option<SystemTime>,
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
            audio_track_labels: Vec::new(),
            mic_muted: Arc::new(AtomicBool::new(false)),
            ptt_held: Arc::new(AtomicBool::new(false)),
            ram_ring: None,
            ram_reader_join: None,
            started_at: None,
            output_dir: None,
            ring_dir: None,
            replay_seconds: 120,
            container: ContainerFormat::Mp4,
            restart_replay_on_save: false,
            ring_reset_after: None,
            stderr_tail: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES))),
            last_error: None,
        }
    }

    pub fn set_mic_muted(&self, muted: bool) {
        self.mic_muted.store(muted, Ordering::Release);
    }

    pub fn is_mic_muted(&self) -> bool {
        self.mic_muted.load(Ordering::Acquire)
    }

    pub fn set_ptt_active(&self, active: bool) {
        self.ptt_held.store(active, Ordering::Release);
    }

    pub fn is_ptt_active(&self) -> bool {
        self.ptt_held.load(Ordering::Acquire)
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
            self.audio_track_labels.clear();
            self.ram_ring = None;
            if let Some(join) = self.ram_reader_join.take() {
                let _ = join.join();
            }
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
        let use_ram = config.recorder.replay_storage == ReplayStorage::Ram;
        if !use_ram {
            let _ = fs::remove_dir_all(ring_dir);
            fs::create_dir_all(ring_dir)?;
        }

        let mut audio_handles = Vec::new();
        let mut raw_audio_labels: Vec<String> = Vec::new();
        let mut raw_roles: Vec<&'static str> = Vec::new();
        let mut mic_pos: Option<usize> = None;

        let mic_dsp = MicDspSettings::from_audio_config(&config.audio);
        for spec in resolve_windows_audio_plan(&config.audio) {
            let muted_flag = if spec.is_mic {
                Arc::clone(&self.mic_muted)
            } else {
                Arc::new(AtomicBool::new(false))
            };
            let dsp_opt = spec.is_mic.then_some(mic_dsp);
            let ptt_opt = spec.is_mic.then(|| Arc::clone(&self.ptt_held));
            match spawn_audio_pipe_for_target_with_dsp(
                spec.role,
                spec.target,
                muted_flag,
                dsp_opt,
                ptt_opt,
            ) {
                Ok(h) => {
                    if spec.is_mic {
                        mic_pos = Some(audio_handles.len());
                    }
                    audio_handles.push(h);
                    raw_audio_labels.push(spec.label);
                    raw_roles.push(spec.role);
                }
                Err(e) => {
                    tracing::warn!(role = spec.role, error = %e, "WASAPI ses kanalı başlatılamadı");
                }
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
                // Hedef çözünürlük monitörün yerel çözünürlüğünden farklıysa scale_d3d11 açık format=nv12 ile eklenir;
                // aksi halde scale_d3d11 atlanır. Herhangi bir sürücü scale_d3d11'i reddederse DdagrabCpu yedeğine düşülür.
                cmd.args(["-filter_threads", "1", "-f", "lavfi", "-i"]);
                let res = config.recorder.resolution;
                let native_res = list_windows_monitor_entries()
                    .get(out_idx)
                    .map(|m| (m.info.width, m.info.height));
                let scale_d3d11 = if res.width > 0 && res.height > 0 {
                    let w = (res.width / 2 * 2).max(2);
                    let h = (res.height / 2 * 2).max(2);
                    let matches_native = native_res.is_some_and(|(nw, nh)| {
                        (nw / 2 * 2).max(2) == w && (nh / 2 * 2).max(2) == h
                    });
                    if matches_native {
                        String::new()
                    } else {
                        format!(",scale_d3d11=width={w}:height={h}:format=nv12")
                    }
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

        // 2 veya 3 ham ses kaynağı açıksa İz 0'a Birleşik kanal yazılır; harici oynatıcılar
        // (Windows Medya Oynatıcı, VLC, tarayıcı, Discord) varsayılan olarak İz 0'ı oynatır.
        let mic_noise_suppression = config.audio.mic_noise_suppression;
        let audio_filter =
            build_audio_filter_graph(audio_handles.len(), mic_pos, mic_noise_suppression);
        let planned_track_labels = if let Some((filter, maps)) = audio_filter {
            cmd.args(["-filter_complex", &filter, "-map", "0:v:0"]);
            for m in &maps {
                cmd.args(["-map", m]);
            }
            if audio_handles.len() >= 2 {
                let combined_label = if raw_roles.len() == 2
                    && raw_roles[0] == "desktop"
                    && raw_roles[1] == "mic"
                {
                    "Birleşik (Oyun + Mikrofon)".to_string()
                } else {
                    format!("Birleşik ({})", raw_audio_labels.join(" + "))
                };
                let mut labels = Vec::with_capacity(raw_audio_labels.len() + 1);
                labels.push(combined_label);
                labels.extend(raw_audio_labels);
                labels
            } else {
                raw_audio_labels
            }
        } else {
            cmd.args(["-map", "0:v:0"]);
            for i in 0..audio_handles.len() {
                cmd.args(["-map", &format!("{}:a:0", i + 1)]);
            }
            raw_audio_labels
        };

        if mode == CaptureMode::Gdigrab {
            let res = config.recorder.resolution;
            if res.width > 0 && res.height > 0 {
                cmd.args(["-vf", &format!("scale={}:{}", res.width, res.height)]);
            }
        }

        // 1 saniyelik ana kare (keyframe) aralığı: 2 sn segment sınırlarıyla uyumlu ve seek/scrub daha hızlı.
        let kf_expr = "expr:gte(t,n_forced*1)".to_string();
        let gop = fps.max(15).to_string();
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
                "-bf",
                "0",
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
                "-bf",
                "0",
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

        if use_ram {
            cmd.args([
                "-f",
                "mpegts",
                "-mpegts_flags",
                "+resend_headers",
                "pipe:1",
            ]);
        } else {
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
        }

        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(if use_ram {
                Stdio::piped()
            } else {
                Stdio::null()
            })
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

        let (ram_ring, ram_reader_join) = if use_ram {
            let ring = Arc::new(Mutex::new(RamRingBuffer::new(config.recorder.replay_seconds)));
            let ring_clone = Arc::clone(&ring);
            let join = child.stdout.take().map(|mut stdout| {
                thread::Builder::new()
                    .name("win-ram-ring".to_string())
                    .spawn(move || {
                        let mut buf = vec![0u8; RAM_READ_CHUNK_BYTES];
                        let mut carry: Vec<u8> = Vec::with_capacity(MPEG_TS_PACKET_SIZE);
                        loop {
                            match stdout.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    let now = Instant::now();
                                    let mut data = Vec::with_capacity(carry.len() + n);
                                    data.extend_from_slice(&carry);
                                    data.extend_from_slice(&buf[..n]);
                                    carry.clear();
                                    let aligned_len =
                                        (data.len() / MPEG_TS_PACKET_SIZE) * MPEG_TS_PACKET_SIZE;
                                    if aligned_len < data.len() {
                                        carry.extend_from_slice(&data[aligned_len..]);
                                        data.truncate(aligned_len);
                                    }
                                    if !data.is_empty() {
                                        if let Ok(mut guard) = ring_clone.lock() {
                                            guard.push(now, data);
                                        }
                                    }
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                Err(_) => break,
                            }
                        }
                    })
                    .ok()
            });
            (Some(ring), join.flatten())
        } else {
            (None, None)
        };

        // Erken çıkış ve ilk veri/segment yazım kontrolü (yavaş veya kilitlenen GPU encoder'ları yakalar)
        let first_seg = ring_dir.join("seg_0000.ts");
        let mut first_data_ready = false;
        let deadline = Instant::now() + STARTUP_CHECK_WINDOW;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait()? {
                drop(audio_handles);
                if let Some(join) = ram_reader_join {
                    let _ = join.join();
                }
                if let Some(join) = stderr_join {
                    let _ = join.join();
                }
                return Err(RecorderError::ProcessExitedEarly {
                    code: status.code(),
                    stderr: self.stderr_summary(),
                });
            }
            let ready = if let Some(ref ring) = ram_ring {
                ring.lock().map(|r| !r.is_empty()).unwrap_or(false)
            } else {
                first_seg.metadata().map(|m| m.len() > 0).unwrap_or(false)
            };
            if ready {
                first_data_ready = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }

        if !first_data_ready {
            // FFmpeg kapanmadı ama hiç veri de üretmedi (ör. QSV/ddagrab kilitlenmesi):
            // süreci sonlandır ve bir sonraki ekran/encoder yedeğine geç.
            let _ = child.kill();
            let _ = child.wait();
            drop(audio_handles);
            if let Some(join) = ram_reader_join {
                let _ = join.join();
            }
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
        self.audio_track_labels = planned_track_labels;
        self.ram_ring = ram_ring;
        self.ram_reader_join = ram_reader_join;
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
        self.ring_dir = if config.recorder.replay_storage == ReplayStorage::Ram {
            None
        } else {
            Some(ring_dir.clone())
        };
        self.replay_seconds = config.recorder.replay_seconds;
        self.container = config.recorder.container;
        self.restart_replay_on_save = config.recorder.restart_replay_on_save;
        self.ring_reset_after = None;

        let cache_path = encoder_cache_path(config);
        let cache_key = encoder_cache_key(
            config.recorder.codec,
            &config.recorder.capture_target,
            config.recorder.resolution,
        );
        let mut cache = load_encoder_cache(&cache_path);
        let cached_pair: Option<(CaptureMode, &'static str)> =
            cache.entries.get(&cache_key).and_then(|entry| {
                let mode = CaptureMode::from_cache_str(&entry.mode)?;
                let enc = candidates
                    .iter()
                    .copied()
                    .find(|c| *c == entry.encoder.as_str())?;
                if mode == CaptureMode::DdagrabD3d11 && !supports_d3d11_input(enc) {
                    return None;
                }
                Some((mode, enc))
            });

        let mut last_err: Option<RecorderError> = None;
        if let Some((cached_mode, cached_encoder)) = cached_pair {
            match self.launch_ffmpeg(config, &ring_dir, cached_mode, cached_encoder) {
                Ok(pid) => {
                    tracing::info!(
                        ?cached_mode,
                        encoder = cached_encoder,
                        pid,
                        storage = ?config.recorder.replay_storage,
                        "Windows kayıt motoru önbellekten başlatıldı"
                    );
                    return Ok(pid);
                }
                Err(err) => {
                    tracing::warn!(
                        ?cached_mode,
                        encoder = cached_encoder,
                        error = %err,
                        "Önbellekteki encoder başlatılamadı; yeniden deneniyor"
                    );
                    last_err = Some(err);
                }
            }
        }

        for mode in [
            CaptureMode::DdagrabD3d11,
            CaptureMode::DdagrabCpu,
            CaptureMode::Gdigrab,
        ] {
            for &encoder in &candidates {
                if mode == CaptureMode::DdagrabD3d11 && !supports_d3d11_input(encoder) {
                    continue;
                }
                if cached_pair == Some((mode, encoder)) {
                    continue;
                }
                match self.launch_ffmpeg(config, &ring_dir, mode, encoder) {
                    Ok(pid) => {
                        let new_entry = CachedEncoderEntry {
                            mode: mode.as_cache_str().to_string(),
                            encoder: encoder.to_string(),
                        };
                        if cache.entries.get(&cache_key) != Some(&new_entry) {
                            cache.entries.insert(cache_key, new_entry);
                            save_encoder_cache(&cache_path, &cache);
                        }
                        tracing::info!(
                            ?mode,
                            encoder,
                            pid,
                            storage = ?config.recorder.replay_storage,
                            "Windows kayıt motoru başlatıldı"
                        );
                        return Ok(pid);
                    }
                    Err(err) => {
                        let scale_d3d11_failed = mode == CaptureMode::DdagrabD3d11
                            && err
                                .to_string()
                                .to_ascii_lowercase()
                                .contains("scale_d3d11");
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
                        if ddag_failed || scale_d3d11_failed {
                            break;
                        }
                    }
                }
            }
        }

        let err = last_err.unwrap_or_else(|| {
            RecorderError::IpcError(
                "Hiçbir video/encoder kombinasyonu başlatılamadı".to_string(),
            )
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
        let out_dir = self.output_dir.as_deref().ok_or(RecorderError::NotRunning)?.to_path_buf();
        let target_secs = seconds.unwrap_or(self.replay_seconds).max(2);
        let stamp = Local::now().format("%Y%m%d_%H%M%S_%3f");
        let ext = self.container.extension();
        let out_path = out_dir.join(format!("replay_{stamp}.{ext}"));

        if let Some(ring_arc) = self.ram_ring.as_ref().map(Arc::clone) {
            let chunks = ring_arc
                .lock()
                .map(|r| r.snapshot_for_seconds(target_secs))
                .unwrap_or_default();
            if chunks.is_empty() {
                let detail = self.stderr_summary();
                let msg = if detail == "çıktı yok" {
                    "Henüz yeterli kayıt verisi birikmedi (birkaç saniye bekleyin)".to_string()
                } else {
                    format!("Henüz kayıt verisi oluşmadı: {detail}")
                };
                return Err(RecorderError::IpcError(msg));
            }

            let mut cmd = Command::new(&self.binary);
            configure_background_command(&mut cmd);
            cmd.args([
                "-y",
                "-v",
                "error",
                "-fflags",
                "+genpts+discardcorrupt",
                "-probesize",
                "32M",
                "-analyzeduration",
                "10M",
                "-f",
                "mpegts",
                "-i",
                "pipe:0",
                "-map",
                "0",
                "-c",
                "copy",
                "-avoid_negative_ts",
                "make_zero",
            ]);
            apply_container_mux_flags(&mut cmd, self.container);
            apply_audio_track_metadata(&mut cmd, &self.audio_track_labels);
            let mut mux_child = cmd
                .arg(&out_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()?;

            let writer_join = mux_child.stdin.take().map(|mut pipe_in| {
                thread::spawn(move || {
                    let pat_start: Option<(usize, usize)> = chunks.iter().enumerate().find_map(|(idx, chunk)| {
                        let off = find_ts_pat_or_sync_offset(chunk);
                        is_ts_pat_header(chunk, off).then_some((idx, off))
                    });
                    let (start_idx, start_off) = match pat_start {
                        Some(pos) => pos,
                        None => (
                            0,
                            chunks.first().map(|c| find_ts_sync_offset(c)).unwrap_or(0),
                        ),
                    };
                    for (idx, chunk) in chunks.iter().enumerate().skip(start_idx) {
                        let slice = if idx == start_idx {
                            &chunk[start_off..]
                        } else {
                            &chunk[..]
                        };
                        if !slice.is_empty() && pipe_in.write_all(slice).is_err() {
                            break;
                        }
                    }
                    let _ = pipe_in.flush();
                })
            });

            let output = mux_child.wait_with_output()?;
            if let Some(j) = writer_join {
                let _ = j.join();
            }

            if !output.status.success() {
                let _ = fs::remove_file(&out_path);
                return Err(RecorderError::CommandFailed {
                    command: "ffmpeg ram replay mux".to_string(),
                    code: output.status.code(),
                    stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                });
            }
        } else {
            let ring_dir = self.ring_dir.as_deref().ok_or(RecorderError::NotRunning)?;
            let max_segments = ((target_secs / SEGMENT_SECS) + 1) as usize;

            let reset_after = self.ring_reset_after;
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
                    if reset_after.is_some_and(|cutoff| mtime < cutoff) {
                        return None;
                    }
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

            let Some(newest_mtime) = segments.last().map(|(t, _)| *t) else {
                return Err(RecorderError::IpcError(
                    "Henüz yeterli kayıt segmenti birikmedi (birkaç saniye bekleyin)".to_string(),
                ));
            };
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

            let list_path = out_dir.join(format!(".concat_{stamp}.txt"));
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
            cmd.args([
                "-y",
                "-v",
                "error",
                "-fflags",
                "+genpts",
                "-f",
                "concat",
                "-safe",
                "0",
                "-i",
            ])
                .arg(&list_path)
                .args([
                    "-map",
                    "0",
                    "-c",
                    "copy",
                    "-avoid_negative_ts",
                    "make_zero",
                ]);
            apply_container_mux_flags(&mut cmd, self.container);
            apply_audio_track_metadata(&mut cmd, &self.audio_track_labels);
            let output = cmd.arg(&out_path).output()?;
            let _ = fs::remove_file(&list_path);

            if !output.status.success() {
                let _ = fs::remove_file(&out_path);
                return Err(RecorderError::CommandFailed {
                    command: "ffmpeg concat replay".to_string(),
                    code: output.status.code(),
                    stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                });
            }
        }

        // Emniyet kemeri: FPS düşüşü nedeniyle kayıt uzamışsa klibin son `target_secs` saniyesini kes.
        if let Some(actual_secs) = probe_duration_secs(&out_path) {
            if actual_secs > f64::from(target_secs) + 2.5 {
                let trim_path = out_dir.join(format!(".trim_{stamp}.{ext}"));
                let sseof = format!("-{target_secs}");
                let mut trim_cmd = Command::new(&self.binary);
                configure_background_command(&mut trim_cmd);
                trim_cmd
                    .args(["-y", "-v", "error", "-sseof", &sseof, "-i"])
                    .arg(&out_path)
                    .args([
                        "-map",
                        "0",
                        "-c",
                        "copy",
                        "-avoid_negative_ts",
                        "make_zero",
                    ]);
                apply_container_mux_flags(&mut trim_cmd, self.container);
                apply_audio_track_metadata(&mut trim_cmd, &self.audio_track_labels);
                let trim_out = trim_cmd.arg(&trim_path).output();
                if let Ok(o) = trim_out {
                    if o.status.success()
                        && trim_path.metadata().map(|m| m.len() > 0).unwrap_or(false)
                    {
                        if fs::rename(&trim_path, &out_path).is_err() {
                            let _ = fs::remove_file(&trim_path);
                        }
                    } else {
                        let _ = fs::remove_file(&trim_path);
                    }
                }
            }
        }

        if self.restart_replay_on_save {
            if let Some(ref ring) = self.ram_ring {
                if let Ok(mut guard) = ring.lock() {
                    guard.clear();
                }
            } else {
                self.ring_reset_after = Some(SystemTime::now());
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
        self.audio_track_labels.clear();
        self.ram_ring = None;
        if let Some(join) = self.ram_reader_join.take() {
            let _ = join.join();
        }
        if let Some(ring_dir) = self.ring_dir.take() {
            let _ = fs::remove_dir_all(ring_dir);
        }
        self.ring_reset_after = None;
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

/// Windows FFmpeg DXGI/GDI + WASAPI ile tam oturum / uzun manuel kayıt yöneticisi.
pub struct ManualRecorder {
    binary: PathBuf,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    audio_handles: Vec<AudioCaptureHandle>,
    mic_muted: Arc<AtomicBool>,
    ptt_held: Arc<AtomicBool>,
    started_at: Option<DateTime<Utc>>,
    output_file: Option<PathBuf>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

impl Default for ManualRecorder {
    fn default() -> Self {
        Self::new(resolve_bundled_binary("ffmpeg"))
    }
}

impl ManualRecorder {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            child: None,
            stdin: None,
            audio_handles: Vec::new(),
            mic_muted: Arc::new(AtomicBool::new(false)),
            ptt_held: Arc::new(AtomicBool::new(false)),
            started_at: None,
            output_file: None,
            stderr_tail: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES))),
        }
    }

    pub fn set_mic_muted(&self, muted: bool) {
        self.mic_muted.store(muted, Ordering::Release);
    }

    pub fn is_mic_muted(&self) -> bool {
        self.mic_muted.load(Ordering::Acquire)
    }

    pub fn set_ptt_active(&self, active: bool) {
        self.ptt_held.store(active, Ordering::Release);
    }

    pub fn is_ptt_active(&self) -> bool {
        self.ptt_held.load(Ordering::Acquire)
    }

    fn stderr_summary(&self) -> String {
        let logs = self
            .stderr_tail
            .lock()
            .map(|buf| buf.iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        if logs.is_empty() {
            "çıktı yok".to_string()
        } else {
            logs.join(" | ")
        }
    }

    fn poll_child_exit(&mut self) {
        let exited = match self.child.as_mut() {
            Some(child) => child.try_wait().ok().flatten(),
            None => return,
        };
        if exited.is_some() {
            self.child = None;
            self.stdin = None;
            for handle in self.audio_handles.drain(..) {
                handle.stop();
            }
            self.started_at = None;
        }
    }

    pub fn is_recording(&mut self) -> bool {
        self.poll_child_exit();
        self.child.is_some()
    }

    pub fn started_at(&mut self) -> Option<DateTime<Utc>> {
        self.poll_child_exit();
        if self.child.is_some() {
            self.started_at
        } else {
            None
        }
    }

    fn launch_ffmpeg_manual(
        &mut self,
        config: &AppConfig,
        output_file: &Path,
        mode: CaptureMode,
        encoder: &str,
    ) -> Result<u32, RecorderError> {
        if let Ok(mut buf) = self.stderr_tail.lock() {
            buf.clear();
        }
        let _ = fs::remove_file(output_file);

        let mut audio_handles = Vec::new();
        let mut raw_audio_labels: Vec<String> = Vec::new();
        let mut raw_roles: Vec<&'static str> = Vec::new();
        let mut mic_pos: Option<usize> = None;

        let mic_dsp = MicDspSettings::from_audio_config(&config.audio);
        for spec in resolve_windows_audio_plan(&config.audio) {
            let muted_flag = if spec.is_mic {
                Arc::clone(&self.mic_muted)
            } else {
                Arc::new(AtomicBool::new(false))
            };
            let dsp_opt = spec.is_mic.then_some(mic_dsp);
            let ptt_opt = spec.is_mic.then(|| Arc::clone(&self.ptt_held));
            match spawn_audio_pipe_for_target_with_dsp(
                spec.role,
                spec.target,
                muted_flag,
                dsp_opt,
                ptt_opt,
            ) {
                Ok(h) => {
                    if spec.is_mic {
                        mic_pos = Some(audio_handles.len());
                    }
                    audio_handles.push(h);
                    raw_audio_labels.push(spec.label);
                    raw_roles.push(spec.role);
                }
                Err(e) => {
                    tracing::warn!(role = spec.role, error = %e, "WASAPI ses kanalı başlatılamadı (manuel kayıt)");
                }
            }
        }

        let fps = config.recorder.fps;
        let out_idx = monitor_output_idx(&config.recorder.capture_target);
        let draw_mouse = if config.recorder.record_cursor { 1 } else { 0 };
        let cq = quality_cq(config.recorder.quality);
        let maxrate_m = max_bitrate_mbps(config);
        let maxrate = format!("{maxrate_m}M");
        let bufsize = format!("{}M", maxrate_m * 2);

        let mut cmd = Command::new(&self.binary);
        configure_background_command(&mut cmd);
        cmd.args(["-y", "-hide_banner", "-loglevel", "error"]);

        match mode {
            CaptureMode::DdagrabD3d11 => {
                cmd.args(["-filter_threads", "1", "-f", "lavfi", "-i"]);
                let res = config.recorder.resolution;
                let native_res = list_windows_monitor_entries()
                    .get(out_idx)
                    .map(|m| (m.info.width, m.info.height));
                let scale_d3d11 = if res.width > 0 && res.height > 0 {
                    let w = (res.width / 2 * 2).max(2);
                    let h = (res.height / 2 * 2).max(2);
                    let matches_native = native_res.is_some_and(|(nw, nh)| {
                        (nw / 2 * 2).max(2) == w && (nh / 2 * 2).max(2) == h
                    });
                    if matches_native {
                        String::new()
                    } else {
                        format!(",scale_d3d11=width={w}:height={h}:format=nv12")
                    }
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

        let audio_filter = build_audio_filter_graph(
            audio_handles.len(),
            mic_pos,
            config.audio.mic_noise_suppression,
        );
        let planned_track_labels = if let Some((filter, maps)) = audio_filter {
            cmd.args(["-filter_complex", &filter, "-map", "0:v:0"]);
            for m in &maps {
                cmd.args(["-map", m]);
            }
            if audio_handles.len() >= 2 {
                let combined_label = if raw_roles.len() == 2
                    && raw_roles[0] == "desktop"
                    && raw_roles[1] == "mic"
                {
                    "Birleşik (Oyun + Mikrofon)".to_string()
                } else {
                    format!("Birleşik ({})", raw_audio_labels.join(" + "))
                };
                let mut labels = Vec::with_capacity(raw_audio_labels.len() + 1);
                labels.push(combined_label);
                labels.extend(raw_audio_labels);
                labels
            } else {
                raw_audio_labels
            }
        } else {
            cmd.args(["-map", "0:v:0"]);
            for i in 0..audio_handles.len() {
                cmd.args(["-map", &format!("{}:a:0", i + 1)]);
            }
            raw_audio_labels
        };

        if mode == CaptureMode::Gdigrab {
            let res = config.recorder.resolution;
            if res.width > 0 && res.height > 0 {
                cmd.args(["-vf", &format!("scale={}:{}", res.width, res.height)]);
            }
        }

        let gop = (fps.max(15) * 2).to_string();
        cmd.args(["-fps_mode", "cfr", "-c:v", encoder, "-g", &gop]);

        if encoder.ends_with("_nvenc") {
            cmd.args([
                "-preset",
                "p5",
                "-tune",
                "hq",
                "-bf",
                "0",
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
                "-maxrate",
                &maxrate,
                "-bufsize",
                &bufsize,
            ]);
        } else {
            cmd.args([
                "-preset",
                "veryfast",
                "-bf",
                "0",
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

        apply_container_mux_flags(&mut cmd, config.recorder.container);
        apply_audio_track_metadata(&mut cmd, &planned_track_labels);
        cmd.arg(output_file);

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

        let mut ready = false;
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
            if output_file
                .metadata()
                .map(|m| m.len() > 0)
                .unwrap_or(false)
            {
                ready = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }

        if !ready {
            let _ = child.kill();
            let _ = child.wait();
            drop(audio_handles);
            if let Some(join) = stderr_join {
                let _ = join.join();
            }
            return Err(RecorderError::ProcessExitedEarly {
                code: None,
                stderr: format!("manuel kayıt dosyası zamanında oluşturulamadı ({})", self.stderr_summary()),
            });
        }

        self.child = Some(child);
        self.stdin = stdin;
        self.audio_handles = audio_handles;
        self.started_at = Some(Utc::now());
        self.output_file = Some(output_file.to_path_buf());
        Ok(pid)
    }

    pub fn start(
        &mut self,
        config: &AppConfig,
        output_file: PathBuf,
        _portal_token_path: Option<PathBuf>,
    ) -> Result<u32, RecorderError> {
        config.validate()?;
        self.poll_child_exit();
        if let Some(child) = &self.child {
            return Err(RecorderError::AlreadyRunning { pid: child.id() });
        }

        if let Some(parent) = output_file.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }

        let encoders = query_ffmpeg_encoders();
        let candidates = candidate_encoders(config.recorder.codec, &encoders);

        let cache_path = encoder_cache_path(config);
        let cache_key = encoder_cache_key(
            config.recorder.codec,
            &config.recorder.capture_target,
            config.recorder.resolution,
        );
        let mut cache = load_encoder_cache(&cache_path);
        let cached_pair: Option<(CaptureMode, &'static str)> =
            cache.entries.get(&cache_key).and_then(|entry| {
                let mode = CaptureMode::from_cache_str(&entry.mode)?;
                let enc = candidates
                    .iter()
                    .copied()
                    .find(|c| *c == entry.encoder.as_str())?;
                if mode == CaptureMode::DdagrabD3d11 && !supports_d3d11_input(enc) {
                    return None;
                }
                Some((mode, enc))
            });

        let mut last_err: Option<RecorderError> = None;
        if let Some((cached_mode, cached_encoder)) = cached_pair {
            match self.launch_ffmpeg_manual(config, &output_file, cached_mode, cached_encoder) {
                Ok(pid) => {
                    tracing::info!(
                        ?cached_mode,
                        encoder = cached_encoder,
                        pid,
                        output = %output_file.display(),
                        "Windows manuel kayıt motoru önbellekten başlatıldı"
                    );
                    return Ok(pid);
                }
                Err(err) => {
                    tracing::warn!(
                        ?cached_mode,
                        encoder = cached_encoder,
                        error = %err,
                        "Önbellekteki encoder manuel kayıtta başlatılamadı; yeniden deneniyor"
                    );
                    last_err = Some(err);
                }
            }
        }

        for mode in [
            CaptureMode::DdagrabD3d11,
            CaptureMode::DdagrabCpu,
            CaptureMode::Gdigrab,
        ] {
            for &encoder in &candidates {
                if mode == CaptureMode::DdagrabD3d11 && !supports_d3d11_input(encoder) {
                    continue;
                }
                if cached_pair == Some((mode, encoder)) {
                    continue;
                }
                match self.launch_ffmpeg_manual(config, &output_file, mode, encoder) {
                    Ok(pid) => {
                        let new_entry = CachedEncoderEntry {
                            mode: mode.as_cache_str().to_string(),
                            encoder: encoder.to_string(),
                        };
                        if cache.entries.get(&cache_key) != Some(&new_entry) {
                            cache.entries.insert(cache_key, new_entry);
                            save_encoder_cache(&cache_path, &cache);
                        }
                        tracing::info!(
                            ?mode,
                            encoder,
                            pid,
                            output = %output_file.display(),
                            "Windows manuel kayıt motoru başlatıldı"
                        );
                        return Ok(pid);
                    }
                    Err(err) => {
                        let scale_d3d11_failed = mode == CaptureMode::DdagrabD3d11
                            && err
                                .to_string()
                                .to_ascii_lowercase()
                                .contains("scale_d3d11");
                        let ddag_failed = matches!(
                            mode,
                            CaptureMode::DdagrabD3d11 | CaptureMode::DdagrabCpu
                        ) && is_ddagrab_failure(&err);
                        tracing::warn!(
                            ?mode,
                            encoder,
                            error = %err,
                            "FFmpeg manuel kayıt başlatılamadı; sonraki seçenek deneniyor"
                        );
                        last_err = Some(err);
                        if ddag_failed || scale_d3d11_failed {
                            break;
                        }
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            RecorderError::IpcError(
                "Manuel kayıt için hiçbir video/encoder kombinasyonu başlatılamadı".to_string(),
            )
        }))
    }

    pub fn stop(&mut self, timeout: Duration) -> Result<Option<PathBuf>, RecorderError> {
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
        self.started_at = None;
        let saved = self.output_file.take().filter(|p| {
            fs::metadata(p).map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
        });
        Ok(saved)
    }
}

impl Drop for ManualRecorder {
    fn drop(&mut self) {
        let _ = self.stop(Duration::from_secs(3));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_ring_prunes_by_bytes_and_age() {
        let base = Instant::now();
        let mut ring = RamRingBuffer::with_limits(Duration::from_secs(5), 10);
        ring.push(base, vec![1; 4]);
        ring.push(base + Duration::from_secs(2), vec![2; 4]);
        ring.push(base + Duration::from_secs(4), vec![3; 4]);
        // Toplam 12 byte > 10 byte -> ilk parça silinmeli.
        assert_eq!(ring.total_bytes, 8);
        assert_eq!(ring.chunks.len(), 2);

        // Yaş sınırı: 10. saniyede 4. saniyedeki parça da (yaş 6 > 5) silinmeli.
        ring.push(base + Duration::from_secs(10), vec![4; 4]);
        assert_eq!(ring.chunks.len(), 1);
        assert_eq!(ring.chunks[0].1, vec![4; 4]);
    }

    #[test]
    fn ts_sync_offset_finds_0x47_boundary() {
        let mut buf = vec![0u8; 20 + MPEG_TS_PACKET_SIZE * 3];
        buf[17] = 0x47;
        buf[17 + MPEG_TS_PACKET_SIZE] = 0x47;
        buf[17 + MPEG_TS_PACKET_SIZE * 2] = 0x47;
        assert_eq!(find_ts_sync_offset(&buf), 17);
    }

    #[test]
    fn ts_pat_offset_prefers_pid0_pusi_and_falls_back_to_sync() {
        // İlk paket video (PID 0x100), ikinci paket PAT (PID 0x00, PUSI=1)
        let mut buf = vec![0u8; MPEG_TS_PACKET_SIZE * 3];
        buf[0] = 0x47;
        buf[1] = 0x41;
        buf[2] = 0x00;
        buf[MPEG_TS_PACKET_SIZE] = 0x47;
        buf[MPEG_TS_PACKET_SIZE + 1] = 0x40; // PUSI=1, PID hi=0
        buf[MPEG_TS_PACKET_SIZE + 2] = 0x00; // PID lo=0
        buf[MPEG_TS_PACKET_SIZE * 2] = 0x47;
        assert_eq!(find_ts_pat_or_sync_offset(&buf), MPEG_TS_PACKET_SIZE);

        // PAT yoksa find_ts_sync_offset yedeğine düşmeli
        let mut no_pat = vec![0u8; 20 + MPEG_TS_PACKET_SIZE * 2];
        no_pat[11] = 0x47;
        no_pat[11 + MPEG_TS_PACKET_SIZE] = 0x47;
        assert_eq!(find_ts_pat_or_sync_offset(&no_pat), 11);

        // Yük (payload) içindeki rastgele 0x47 0x40 0x00 dizisi yanlış PAT olarak eşleşmemeli
        let mut false_payload = vec![0u8; MPEG_TS_PACKET_SIZE * 3];
        false_payload[0] = 0x47;
        false_payload[1] = 0x41; // PID 0x100
        false_payload[2] = 0x00;
        // İlk paketin yükünde sahte PAT baytları
        false_payload[50] = 0x47;
        false_payload[51] = 0x40;
        false_payload[52] = 0x00;
        // İkinci paketin aynı ofsetinde de tesadüfen 0x47 olsun
        false_payload[MPEG_TS_PACKET_SIZE] = 0x47;
        false_payload[MPEG_TS_PACKET_SIZE + 1] = 0x41;
        false_payload[MPEG_TS_PACKET_SIZE + 50] = 0x47;
        // Son paketin yükünde sahte PAT baytları (son pakette next_ok otomatik true olurdu)
        false_payload[MPEG_TS_PACKET_SIZE * 2] = 0x47;
        false_payload[MPEG_TS_PACKET_SIZE * 2 + 1] = 0x41;
        false_payload[MPEG_TS_PACKET_SIZE * 2 + 70] = 0x47;
        false_payload[MPEG_TS_PACKET_SIZE * 2 + 71] = 0x40;
        false_payload[MPEG_TS_PACKET_SIZE * 2 + 72] = 0x00;
        assert_eq!(find_ts_pat_or_sync_offset(&false_payload), 0);
        assert!(!is_ts_pat_header(&false_payload, 0));
    }

    #[test]
    fn audio_filter_graph_handles_noise_suppression_3_and_4_tracks() {
        let (both_ns, both_maps) = build_audio_filter_graph(2, Some(1), true).unwrap();
        assert!(both_ns.contains(MIC_NOISE_FILTER));
        assert!(both_ns.contains("[mixed]"));
        assert_eq!(both_maps, vec!["[mixed]", "[iso_0]", "[iso_1]"]);

        let (three_raw, three_maps) = build_audio_filter_graph(3, Some(2), true).unwrap();
        assert!(three_raw.contains("amix=inputs=3:duration=longest:dropout_transition=0:normalize=0[mixed]"));
        assert!(three_raw.contains(&format!("[3:a:0]{MIC_NOISE_FILTER},asplit=2[mix_2][iso_2]")));
        assert_eq!(three_maps, vec!["[mixed]", "[iso_0]", "[iso_1]", "[iso_2]"]);

        let (mic_only_ns, mic_maps) = build_audio_filter_graph(1, Some(0), true).unwrap();
        assert!(mic_only_ns.contains(MIC_NOISE_FILTER));
        assert_eq!(mic_maps, vec!["[a0_clean]"]);

        assert!(build_audio_filter_graph(1, None, true).is_none());
        assert!(build_audio_filter_graph(0, None, false).is_none());
    }

    #[test]
    fn resolve_windows_audio_plan_handles_app_separation() {
        let mut cfg = AppConfig::default();
        let default_plan = resolve_windows_audio_plan(&cfg.audio);
        assert_eq!(default_plan.len(), 2);
        assert_eq!(default_plan[0].role, "desktop");
        assert_eq!(default_plan[1].role, "mic");

        cfg.audio.desktop_mode = DesktopAudioMode::ExcludeApps;
        cfg.audio.desktop_apps = vec!["Spotify".to_string()];
        cfg.audio.app_track.enabled = true;
        cfg.audio.app_track.apps = vec!["Discord".to_string()];
        cfg.audio.app_track.exclude_from_desktop = true;
        let plan = resolve_windows_audio_plan(&cfg.audio);
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0].target, WindowsAudioCaptureTarget::DesktopExcludeApps {
            fallback_device: "default_output".to_string(),
            excluded_apps: vec!["Spotify".to_string(), "Discord".to_string()],
        });
        assert_eq!(plan[1].role, "app");
        assert_eq!(plan[1].label, "Sohbet (Discord)");
        assert_eq!(plan[1].target, WindowsAudioCaptureTarget::IncludeApps {
            apps: vec!["Discord".to_string()],
        });
        assert_eq!(plan[2].role, "mic");
    }

    #[test]
    fn encoder_cache_key_is_stable() {
        let k1 = encoder_cache_key(
            VideoCodec::H264,
            &CaptureTarget::Monitor("DISPLAY1".to_string()),
            Resolution {
                width: 1920,
                height: 1080,
            },
        );
        assert_eq!(k1, "h264|DISPLAY1|1920x1080");
    }
}
