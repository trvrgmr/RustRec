use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustrec_core::normalize_app_match_key;
use wasapi::{
    initialize_mta, AudioCaptureClient, AudioClient, Device, DeviceEnumerator, Direction,
    SampleType, SessionState, StreamMode, WaveFormat,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{WriteFile, PIPE_ACCESS_OUTBOUND};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};

use crate::discover::AudioDeviceInfo;
use crate::mic_monitor::{apply_mic_dsp_s16le, MicDspSettings, MicGateState};

pub const CAPTURE_SAMPLE_RATE: usize = 48_000;
pub const CAPTURE_CHANNELS: usize = 2;
pub const BYTES_PER_FRAME: usize = CAPTURE_CHANNELS * 2; // s16le stereo = 4 bytes/frame
const BYTES_PER_SEC: usize = CAPTURE_SAMPLE_RATE * BYTES_PER_FRAME;
const SILENCE_CHUNK_BYTES: usize = (BYTES_PER_SEC / 100) * 2; // 20 ms silence
const SESSION_RESCAN_INTERVAL: Duration = Duration::from_millis(1500);
const MAX_INCLUDE_APP_CLIENTS: usize = 6;

static PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowsAudioCaptureTarget {
    Device {
        source: String,
        is_input: bool,
    },
    DesktopExcludeApps {
        fallback_device: String,
        excluded_apps: Vec<String>,
    },
    IncludeApps {
        apps: Vec<String>,
    },
}

pub struct AudioCaptureHandle {
    pub pipe_name: String,
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl AudioCaptureHandle {
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        // If ConnectNamedPipe is still waiting on a client, unblock it cleanly by opening briefly.
        open_pipe_dummy(&self.pipe_name);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioCaptureHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if self.join.is_some() {
            open_pipe_dummy(&self.pipe_name);
            if let Some(handle) = self.join.take() {
                let _ = handle.join();
            }
        }
    }
}

fn open_pipe_dummy(pipe_name: &str) {
    let _ = std::fs::OpenOptions::new().read(true).open(pipe_name);
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn mix_pcm_i16_saturating(buffers: &[&[u8]], out: &mut Vec<u8>) {
    out.clear();
    let max_len = buffers.iter().map(|b| b.len() & !3).max().unwrap_or(0);
    if max_len == 0 {
        return;
    }
    if buffers.len() == 1 {
        let len = buffers[0].len() & !3;
        out.extend_from_slice(&buffers[0][..len]);
        return;
    }
    out.resize(max_len, 0);
    let sample_count = max_len / 2;
    for s_idx in 0..sample_count {
        let byte_off = s_idx * 2;
        let mut acc: i32 = 0;
        for buf in buffers {
            let valid_len = buf.len() & !3;
            if byte_off + 2 <= valid_len {
                let v = i16::from_le_bytes([buf[byte_off], buf[byte_off + 1]]);
                acc += i32::from(v);
            }
        }
        let clamped = acc.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let bytes = clamped.to_le_bytes();
        out[byte_off] = bytes[0];
        out[byte_off + 1] = bytes[1];
    }
}

fn desired_wave_format() -> WaveFormat {
    WaveFormat::new(
        16,
        16,
        &SampleType::Int,
        CAPTURE_SAMPLE_RATE,
        CAPTURE_CHANNELS,
        None,
    )
}

fn is_system_process_stem(key: &str) -> bool {
    matches!(key, "" | "svchost" | "audiodg" | "system" | "idle")
}

fn query_process_exe_stem(pid: u32) -> Option<String> {
    if pid == 0 || pid == 4 || pid == std::process::id() {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut buf = vec![0u16; 520];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(handle) };
    if ok == 0 || len == 0 {
        return None;
    }
    let path_str = String::from_utf16_lossy(&buf[..len as usize]);
    let stem = Path::new(&path_str)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let key = normalize_app_match_key(stem);
    if is_system_process_stem(&key) {
        return None;
    }
    Some(stem.to_string())
}

fn collect_device_sessions(device: &Device, out: &mut Vec<(String, u32, bool)>) {
    let Ok(mgr) = device.get_iaudiosessionmanager() else {
        return;
    };
    let Ok(enumerator) = mgr.get_audiosessionenumerator() else {
        return;
    };
    let Ok(count) = enumerator.get_count() else {
        return;
    };
    for idx in 0..count {
        let Ok(session) = enumerator.get_session(idx) else {
            continue;
        };
        let Ok(state) = session.get_state() else {
            continue;
        };
        if state == SessionState::Expired {
            continue;
        }
        let Ok(pid) = session.get_process_id() else {
            continue;
        };
        if let Some(stem) = query_process_exe_stem(pid) {
            out.push((stem, pid, state == SessionState::Active));
        }
    }
}

fn find_audio_session_entries() -> Vec<(String, u32, bool)> {
    let _ = initialize_mta();
    let Ok(enumerator) = DeviceEnumerator::new() else {
        return Vec::new();
    };
    let mut entries: Vec<(String, u32, bool)> = Vec::new();
    let mut seen_pids = HashSet::new();

    let mut raw = Vec::new();
    if let Ok(default_dev) = enumerator.get_default_device(&Direction::Render) {
        collect_device_sessions(&default_dev, &mut raw);
    }
    if let Ok(col) = enumerator.get_device_collection(&Direction::Render) {
        if let Ok(count) = col.get_nbr_devices() {
            for idx in 0..count {
                if let Ok(dev) = col.get_device_at_index(idx) {
                    collect_device_sessions(&dev, &mut raw);
                }
            }
        }
    }

    for (stem, pid, is_active) in raw {
        if seen_pids.insert(pid) {
            entries.push((stem, pid, is_active));
        } else if is_active {
            if let Some(existing) = entries.iter_mut().find(|(_, p, _)| *p == pid) {
                existing.2 = true;
            }
        }
    }
    entries
}

/// Çalışan ve aktif/bekleyen ses oturumu bulunan Windows uygulamalarının adlarını döndürür.
pub fn list_application_audio() -> Vec<String> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for (stem, _pid, _active) in find_audio_session_entries() {
        let key = normalize_app_match_key(&stem);
        if !key.is_empty() && seen.insert(key) {
            names.push(stem);
        }
    }
    names.sort_by_key(|a| a.to_ascii_lowercase());
    names
}

fn find_matching_session_pids(apps: &[String]) -> Vec<u32> {
    let target_keys: Vec<String> = apps
        .iter()
        .map(|a| normalize_app_match_key(a))
        .filter(|k| !k.is_empty())
        .collect();
    if target_keys.is_empty() {
        return Vec::new();
    }

    let entries = find_audio_session_entries();
    let mut matched = Vec::new();
    let mut seen = HashSet::new();

    for key in &target_keys {
        // Önce aktif ses üreten süreçler, ardından pasif oturumlar (istenen uygulama öncelik sırasıyla)
        for is_active_pass in [true, false] {
            for (stem, pid, is_active) in &entries {
                if *is_active != is_active_pass {
                    continue;
                }
                let stem_key = normalize_app_match_key(stem);
                if (stem_key == *key || stem_key.contains(key.as_str())) && seen.insert(*pid) {
                    matched.push(*pid);
                }
            }
        }
    }
    matched
}

pub fn list_audio_devices() -> Vec<AudioDeviceInfo> {
    let mut devices = vec![
        AudioDeviceInfo {
            id: "default_output".to_string(),
            description: "Varsayılan Masaüstü / Oyun Sesi (Loopback)".to_string(),
            is_input: false,
            is_default: true,
        },
        AudioDeviceInfo {
            id: "default_input".to_string(),
            description: "Varsayılan Mikrofon".to_string(),
            is_input: true,
            is_default: true,
        },
    ];

    let _ = initialize_mta();
    let Ok(enumerator) = DeviceEnumerator::new() else {
        return devices;
    };

    for (dir, is_input) in [(Direction::Render, false), (Direction::Capture, true)] {
        if let Ok(col) = enumerator.get_device_collection(&dir) {
            if let Ok(count) = col.get_nbr_devices() {
                for idx in 0..count {
                    if let Ok(dev) = col.get_device_at_index(idx) {
                        let Ok(id) = dev.get_id() else {
                            continue;
                        };
                        let desc = dev
                            .get_friendlyname()
                            .or_else(|_| dev.get_description())
                            .unwrap_or_else(|_| id.clone());
                        devices.push(AudioDeviceInfo {
                            id,
                            description: desc,
                            is_input,
                            is_default: false,
                        });
                    }
                }
            }
        }
    }

    devices
}

fn resolve_device(enumerator: &DeviceEnumerator, source: &str, is_input: bool) -> Option<Device> {
    let trimmed = source.trim();
    let dir = if is_input {
        Direction::Capture
    } else {
        Direction::Render
    };
    if trimmed.is_empty() || trimmed == "default_output" || trimmed == "default_input" {
        return enumerator.get_default_device(&dir).ok();
    }
    let clean = trimmed.strip_prefix("device:").unwrap_or(trimmed);
    // wasapi 0.22.0 DeviceEnumerator::get_device() içinde geçici HSTRING drop (UAF) hatası olduğundan
    // cihazı güvenli şekilde koleksiyondan ID eşleşmesiyle bul:
    if let Ok(col) = enumerator.get_device_collection(&dir) {
        if let Ok(count) = col.get_nbr_devices() {
            for idx in 0..count {
                if let Ok(dev) = col.get_device_at_index(idx) {
                    if dev.get_id().ok().as_deref() == Some(clean) {
                        return Some(dev);
                    }
                }
            }
        }
    }
    enumerator.get_default_device(&dir).ok()
}

pub fn spawn_audio_pipe(
    role: &'static str,
    source: String,
    is_input: bool,
    muted: Arc<AtomicBool>,
) -> Result<AudioCaptureHandle, String> {
    spawn_audio_pipe_for_target(
        role,
        WindowsAudioCaptureTarget::Device { source, is_input },
        muted,
    )
}

pub fn spawn_audio_pipe_for_target(
    role: &'static str,
    target: WindowsAudioCaptureTarget,
    muted: Arc<AtomicBool>,
) -> Result<AudioCaptureHandle, String> {
    spawn_audio_pipe_for_target_with_dsp(role, target, muted, None, None)
}

pub fn spawn_audio_pipe_for_target_with_dsp(
    role: &'static str,
    target: WindowsAudioCaptureTarget,
    muted: Arc<AtomicBool>,
    mic_dsp: Option<MicDspSettings>,
    ptt_held: Option<Arc<AtomicBool>>,
) -> Result<AudioCaptureHandle, String> {
    let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pipe_name = format!(
        r"\\.\pipe\rustrec-audio-{role}-{}-{seq}",
        std::process::id()
    );
    let wide = to_wide_null(&pipe_name);

    let pipe_handle: HANDLE = unsafe {
        CreateNamedPipeW(
            wide.as_ptr(),
            PIPE_ACCESS_OUTBOUND,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            131_072,
            131_072,
            0,
            ptr::null(),
        )
    };
    if pipe_handle == INVALID_HANDLE_VALUE || pipe_handle.is_null() {
        return Err(format!("Named pipe oluşturulamadı: {pipe_name}"));
    }

    let raw_handle = pipe_handle as usize;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);
    let muted_clone = Arc::clone(&muted);

    let join = thread::Builder::new()
        .name(format!("wasapi-{role}"))
        .spawn(move || {
            run_capture_thread(
                raw_handle as HANDLE,
                target,
                stop_clone,
                muted_clone,
                mic_dsp.unwrap_or_default(),
                ptt_held,
            );
        })
        .map_err(|e| {
            unsafe { CloseHandle(pipe_handle) };
            format!("WASAPI iş parçacığı başlatılamadı: {e}")
        })?;

    Ok(AudioCaptureHandle {
        pipe_name,
        stop,
        muted,
        join: Some(join),
    })
}

fn write_all_pipe(pipe: HANDLE, mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        let mut written: u32 = 0;
        let ok = unsafe {
            WriteFile(
                pipe,
                bytes.as_ptr(),
                bytes.len().min(65_536) as u32,
                &mut written,
                ptr::null_mut(),
            )
        };
        if ok == 0 || written == 0 {
            return false;
        }
        bytes = &bytes[written as usize..];
    }
    true
}

/// `AudioCaptureClient`'tan bekleyen paketleri `queue` sonuna ekler ve
/// `AUDCLNT_BUFFERFLAGS_SILENT` işaretli paketleri güvenle sıfırlar.
fn drain_capture_packets(capture_client: &AudioCaptureClient, queue: &mut VecDeque<u8>) -> Result<bool, ()> {
    let mut got_audio = false;
    loop {
        let frames = match capture_client.get_next_packet_size() {
            Ok(Some(f)) => f,
            Ok(None) | Err(_) => break,
        };
        if frames == 0 {
            break;
        }
        let before_len = queue.len();
        match capture_client.read_from_device_to_deque(queue) {
            Ok(info) => {
                if info.flags.silent && queue.len() > before_len {
                    for b in queue.iter_mut().skip(before_len) {
                        *b = 0;
                    }
                }
                got_audio = true;
            }
            Err(_) => {
                return if got_audio { Ok(true) } else { Err(()) };
            }
        }
    }
    Ok(got_audio)
}

fn open_device_capture(
    source: &str,
    is_input: bool,
) -> Result<(AudioClient, AudioCaptureClient), String> {
    let enumerator =
        DeviceEnumerator::new().map_err(|e| format!("DeviceEnumerator hatası: {e}"))?;
    let device = resolve_device(&enumerator, source, is_input)
        .ok_or_else(|| format!("Ses cihazı bulunamadı: {source}"))?;
    let mut audio_client = device
        .get_iaudioclient()
        .map_err(|e| format!("IAudioClient alınamadı: {e}"))?;
    let desired = desired_wave_format();
    let mode = StreamMode::PollingShared {
        autoconvert: true,
        buffer_duration_hns: 400_000, // 40 ms
    };
    audio_client
        .initialize_client(&desired, &Direction::Capture, &mode)
        .map_err(|e| format!("WASAPI initialize başarısız: {e}"))?;
    let capture_client = audio_client
        .get_audiocaptureclient()
        .map_err(|e| format!("IAudioCaptureClient alınamadı: {e}"))?;
    audio_client
        .start_stream()
        .map_err(|e| format!("WASAPI akışı başlatılamadı: {e}"))?;
    Ok((audio_client, capture_client))
}

fn open_process_loopback_capture(
    pid: u32,
    include_tree: bool,
) -> Result<(AudioClient, AudioCaptureClient), String> {
    let mut audio_client = AudioClient::new_application_loopback_client(pid, include_tree)
        .map_err(|e| format!("Process loopback başlatılamadı (pid={pid}): {e}"))?;
    let desired = desired_wave_format();
    let mode = StreamMode::PollingShared {
        autoconvert: true,
        buffer_duration_hns: 400_000,
    };
    // Process loopback istemcilerinde get_mixformat / get_device_period / get_buffer_size çalışmaz;
    // doğrudan initialize_client çağrılır.
    audio_client
        .initialize_client(&desired, &Direction::Capture, &mode)
        .map_err(|e| format!("Process loopback initialize başarısız (pid={pid}): {e}"))?;
    let capture_client = audio_client
        .get_audiocaptureclient()
        .map_err(|e| format!("Process loopback capture client alınamadı (pid={pid}): {e}"))?;
    audio_client
        .start_stream()
        .map_err(|e| format!("Process loopback akışı başlatılamadı (pid={pid}): {e}"))?;
    Ok((audio_client, capture_client))
}

struct DeviceMicControl<'a> {
    muted: &'a AtomicBool,
    dsp: MicDspSettings,
    ptt_held: Option<&'a AtomicBool>,
}

fn run_device_loop(
    pipe: HANDLE,
    source: &str,
    is_input: bool,
    stop: &AtomicBool,
    mic: DeviceMicControl<'_>,
    silence: &[u8],
) -> Result<(), String> {
    let (audio_client, capture_client) = open_device_capture(source, is_input)?;
    let mut queue: VecDeque<u8> = VecDeque::with_capacity(BYTES_PER_SEC / 2);
    let mut chunk = Vec::with_capacity(32_768);
    let mut last_packet_at = Instant::now();
    let mut gate = MicGateState::default();

    while !stop.load(Ordering::Acquire) {
        queue.clear();
        let got_audio = drain_capture_packets(&capture_client, &mut queue).unwrap_or(false);

        if got_audio && !queue.is_empty() {
            last_packet_at = Instant::now();
            chunk.clear();
            chunk.extend(queue.iter().copied());
            if is_input {
                // Canlı mikrofon DSP: susturma, bas-konuş (PTT), kazanç (gain) ve gürültü kapısı.
                let is_muted = mic.muted.load(Ordering::Acquire);
                let is_ptt_held = mic.ptt_held.is_some_and(|p| p.load(Ordering::Acquire));
                apply_mic_dsp_s16le(&mut chunk, &mic.dsp, &mut gate, is_muted, is_ptt_held);
            }
            if !write_all_pipe(pipe, &chunk) {
                break;
            }
        } else if last_packet_at.elapsed() >= Duration::from_millis(20) {
            // WASAPI loopback sessizken paket üretmez; A/V senkronunun durmaması için sessizlik yaz.
            last_packet_at = Instant::now();
            if !write_all_pipe(pipe, silence) {
                break;
            }
        }

        thread::sleep(Duration::from_millis(8));
    }

    let _ = audio_client.stop_stream();
    Ok(())
}

enum DesktopExcludeState {
    StandardDevice {
        client: AudioClient,
        capture: AudioCaptureClient,
    },
    ProcessExclude {
        pid: u32,
        client: AudioClient,
        capture: AudioCaptureClient,
    },
    None,
}

impl DesktopExcludeState {
    fn stop_and_clear(&mut self) {
        match std::mem::replace(self, Self::None) {
            Self::StandardDevice { client, .. } | Self::ProcessExclude { client, .. } => {
                let _ = client.stop_stream();
            }
            Self::None => {}
        }
    }

    fn capture_mut(&mut self) -> Option<&AudioCaptureClient> {
        match self {
            Self::StandardDevice { capture, .. } | Self::ProcessExclude { capture, .. } => {
                Some(capture)
            }
            Self::None => None,
        }
    }
}

fn run_desktop_exclude_loop(
    pipe: HANDLE,
    fallback_device: &str,
    excluded_apps: &[String],
    stop: &AtomicBool,
    silence: &[u8],
) -> Result<(), String> {
    let mut state = DesktopExcludeState::None;
    let mut loopback_unsupported = false;
    let mut last_scan = Instant::now() - SESSION_RESCAN_INTERVAL;
    let mut queue: VecDeque<u8> = VecDeque::with_capacity(BYTES_PER_SEC / 2);
    let mut chunk = Vec::with_capacity(32_768);
    let mut last_packet_at = Instant::now();

    while !stop.load(Ordering::Acquire) {
        if last_scan.elapsed() >= SESSION_RESCAN_INTERVAL {
            last_scan = Instant::now();
            let desired_pid = if loopback_unsupported {
                None
            } else {
                find_matching_session_pids(excluded_apps).into_iter().next()
            };

            let needs_switch = match (&state, desired_pid) {
                (DesktopExcludeState::ProcessExclude { pid, .. }, Some(want)) => *pid != want,
                (DesktopExcludeState::ProcessExclude { .. }, None) => true,
                (DesktopExcludeState::StandardDevice { .. }, Some(_)) => true,
                (DesktopExcludeState::None, _) => true,
                (DesktopExcludeState::StandardDevice { .. }, None) => false,
            };

            if needs_switch {
                if let Some(pid) = desired_pid {
                    match open_process_loopback_capture(pid, false) {
                        Ok((client, capture)) => {
                            tracing::info!(pid, "Masaüstü sesi uygulama hariç tutarak başlatıldı");
                            state.stop_and_clear();
                            state = DesktopExcludeState::ProcessExclude {
                                pid,
                                client,
                                capture,
                            };
                        }
                        Err(err) => {
                            tracing::warn!(
                                pid,
                                error = %err,
                                "WASAPI process loopback kullanılamadı; standart masaüstü kaydına dönülüyor"
                            );
                            loopback_unsupported = true;
                            if !matches!(state, DesktopExcludeState::StandardDevice { .. }) {
                                if let Ok((client, capture)) =
                                    open_device_capture(fallback_device, false)
                                {
                                    state.stop_and_clear();
                                    state = DesktopExcludeState::StandardDevice { client, capture };
                                }
                            }
                        }
                    }
                } else if !matches!(state, DesktopExcludeState::StandardDevice { .. }) {
                    match open_device_capture(fallback_device, false) {
                        Ok((client, capture)) => {
                            state.stop_and_clear();
                            state = DesktopExcludeState::StandardDevice { client, capture };
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "Standart masaüstü ses cihazı açılamadı");
                        }
                    }
                }
            }
        }

        queue.clear();
        let read_res = match state.capture_mut() {
            Some(cap) => drain_capture_packets(cap, &mut queue),
            None => Ok(false),
        };

        match read_res {
            Ok(true) if !queue.is_empty() => {
                last_packet_at = Instant::now();
                chunk.clear();
                chunk.extend(queue.iter().copied());
                if !write_all_pipe(pipe, &chunk) {
                    break;
                }
            }
            Ok(_) => {
                if last_packet_at.elapsed() >= Duration::from_millis(20) {
                    last_packet_at = Instant::now();
                    if !write_all_pipe(pipe, silence) {
                        break;
                    }
                }
            }
            Err(()) => {
                // Hedef süreç kapandı veya akış geçersizleşti; sonraki döngüde yeniden bağlan.
                state.stop_and_clear();
                last_scan = Instant::now() - SESSION_RESCAN_INTERVAL;
                if last_packet_at.elapsed() >= Duration::from_millis(20) {
                    last_packet_at = Instant::now();
                    if !write_all_pipe(pipe, silence) {
                        break;
                    }
                }
            }
        }

        thread::sleep(Duration::from_millis(8));
    }

    state.stop_and_clear();
    Ok(())
}

struct ActiveAppClient {
    pid: u32,
    client: AudioClient,
    capture: AudioCaptureClient,
    queue: VecDeque<u8>,
    flat: Vec<u8>,
}

fn run_include_apps_loop(
    pipe: HANDLE,
    apps: &[String],
    stop: &AtomicBool,
    silence: &[u8],
) -> Result<(), String> {
    let mut clients: Vec<ActiveAppClient> = Vec::new();
    let mut loopback_unsupported = false;
    let mut last_scan = Instant::now() - SESSION_RESCAN_INTERVAL;
    let mut mixed = Vec::with_capacity(32_768);
    let mut last_packet_at = Instant::now();

    while !stop.load(Ordering::Acquire) {
        if !loopback_unsupported && last_scan.elapsed() >= SESSION_RESCAN_INTERVAL {
            last_scan = Instant::now();
            let wanted = find_matching_session_pids(apps);
            let wanted_set: HashSet<u32> = wanted.iter().copied().collect();

            // Artık eşleşmeyen süreç istemcilerini temizle.
            let mut idx = 0;
            while idx < clients.len() {
                if !wanted_set.contains(&clients[idx].pid) {
                    let removed = clients.swap_remove(idx);
                    let _ = removed.client.stop_stream();
                } else {
                    idx += 1;
                }
            }

            // Yeni eşleşen süreçlere bağlan.
            for pid in wanted {
                if clients.len() >= MAX_INCLUDE_APP_CLIENTS {
                    break;
                }
                if clients.iter().any(|c| c.pid == pid) {
                    continue;
                }
                match open_process_loopback_capture(pid, true) {
                    Ok((client, capture)) => {
                        tracing::info!(pid, "Uygulama ses kanalı bağlandı");
                        clients.push(ActiveAppClient {
                            pid,
                            client,
                            capture,
                            queue: VecDeque::with_capacity(BYTES_PER_SEC / 4),
                            flat: Vec::with_capacity(16_384),
                        });
                    }
                    Err(err) => {
                        tracing::warn!(
                            pid,
                            error = %err,
                            "Uygulama bazlı process loopback kullanılamadı; sessizlik gönderilecek"
                        );
                        loopback_unsupported = true;
                        break;
                    }
                }
            }
        }

        let mut any_audio = false;
        let mut idx = 0;
        while idx < clients.len() {
            let entry = &mut clients[idx];
            entry.queue.clear();
            match drain_capture_packets(&entry.capture, &mut entry.queue) {
                Ok(got) => {
                    entry.flat.clear();
                    if got && !entry.queue.is_empty() {
                        entry.flat.extend(entry.queue.iter().copied());
                        any_audio = true;
                    }
                    idx += 1;
                }
                Err(()) => {
                    let removed = clients.swap_remove(idx);
                    let _ = removed.client.stop_stream();
                    last_scan = Instant::now() - SESSION_RESCAN_INTERVAL;
                }
            }
        }

        if any_audio {
            let slices: Vec<&[u8]> = clients
                .iter()
                .filter(|c| !c.flat.is_empty())
                .map(|c| c.flat.as_slice())
                .collect();
            mix_pcm_i16_saturating(&slices, &mut mixed);
            if !mixed.is_empty() {
                last_packet_at = Instant::now();
                if !write_all_pipe(pipe, &mixed) {
                    break;
                }
            }
        } else if last_packet_at.elapsed() >= Duration::from_millis(20) {
            last_packet_at = Instant::now();
            if !write_all_pipe(pipe, silence) {
                break;
            }
        }

        thread::sleep(Duration::from_millis(8));
    }

    for entry in clients.drain(..) {
        let _ = entry.client.stop_stream();
    }
    Ok(())
}

fn run_capture_thread(
    pipe: HANDLE,
    target: WindowsAudioCaptureTarget,
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    mic_dsp: MicDspSettings,
    ptt_held: Option<Arc<AtomicBool>>,
) {
    let connected = unsafe { ConnectNamedPipe(pipe, ptr::null_mut()) };
    if connected == 0 && unsafe { GetLastError() } != ERROR_PIPE_CONNECTED {
        unsafe { CloseHandle(pipe) };
        return;
    }
    if stop.load(Ordering::Acquire) {
        unsafe {
            DisconnectNamedPipe(pipe);
            CloseHandle(pipe);
        }
        return;
    }

    let _ = initialize_mta();
    let silence = vec![0u8; SILENCE_CHUNK_BYTES];

    let is_input = matches!(
        target,
        WindowsAudioCaptureTarget::Device { is_input: true, .. }
    );
    let capture_res = match target {
        WindowsAudioCaptureTarget::Device { source, is_input } => run_device_loop(
            pipe,
            &source,
            is_input,
            &stop,
            DeviceMicControl {
                muted: &muted,
                dsp: mic_dsp,
                ptt_held: ptt_held.as_deref(),
            },
            &silence,
        ),
        WindowsAudioCaptureTarget::DesktopExcludeApps {
            fallback_device,
            excluded_apps,
        } => run_desktop_exclude_loop(pipe, &fallback_device, &excluded_apps, &stop, &silence),
        WindowsAudioCaptureTarget::IncludeApps { apps } => {
            run_include_apps_loop(pipe, &apps, &stop, &silence)
        }
    };

    if let Err(err) = capture_res {
        tracing::warn!(role_input = is_input, error = %err, "WASAPI ses akışı durdu; sessizlik gönderiliyor");
        while !stop.load(Ordering::Acquire) {
            if !write_all_pipe(pipe, &silence) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    unsafe {
        DisconnectNamedPipe(pipe);
        CloseHandle(pipe);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_pcm_i16_saturates_and_aligns() {
        let a: Vec<u8> = [30_000i16, -30_000, 1_000, -1_000]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        let b: Vec<u8> = [20_000i16, -20_000]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        let mut out = Vec::new();
        mix_pcm_i16_saturating(&[&a, &b], &mut out);
        assert_eq!(out.len(), 8);
        let samples: Vec<i16> = out
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(samples, vec![i16::MAX, i16::MIN, 1_000, -1_000]);
    }
}
