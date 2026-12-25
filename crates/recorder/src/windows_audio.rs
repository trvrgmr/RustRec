use std::collections::VecDeque;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wasapi::{
    initialize_mta, Device, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{WriteFile, PIPE_ACCESS_OUTBOUND};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};

use crate::discover::AudioDeviceInfo;

pub const CAPTURE_SAMPLE_RATE: usize = 48_000;
pub const CAPTURE_CHANNELS: usize = 2;
pub const BYTES_PER_FRAME: usize = CAPTURE_CHANNELS * 2; // s16le stereo = 4 bytes/frame
const BYTES_PER_SEC: usize = CAPTURE_SAMPLE_RATE * BYTES_PER_FRAME;
const SILENCE_CHUNK_BYTES: usize = (BYTES_PER_SEC / 100) * 2; // 20 ms silence

static PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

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
        let _ = open_pipe_dummy(&self.pipe_name);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioCaptureHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if self.join.is_some() {
            let _ = open_pipe_dummy(&self.pipe_name);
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
            run_capture_thread(raw_handle as HANDLE, source, is_input, stop_clone, muted_clone);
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

fn run_capture_thread(
    pipe: HANDLE,
    source: String,
    is_input: bool,
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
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

    let capture_res = (|| -> Result<(), String> {
        let enumerator =
            DeviceEnumerator::new().map_err(|e| format!("DeviceEnumerator hatası: {e}"))?;
        let device = resolve_device(&enumerator, &source, is_input)
            .ok_or_else(|| format!("Ses cihazı bulunamadı: {source}"))?;
        let mut audio_client = device
            .get_iaudioclient()
            .map_err(|e| format!("IAudioClient alınamadı: {e}"))?;

        let desired = WaveFormat::new(
            16,
            16,
            &SampleType::Int,
            CAPTURE_SAMPLE_RATE,
            CAPTURE_CHANNELS,
            None,
        );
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

        let mut queue: VecDeque<u8> = VecDeque::with_capacity(BYTES_PER_SEC / 2);
        let mut chunk = Vec::with_capacity(32_768);
        let mut last_packet_at = Instant::now();

        while !stop.load(Ordering::Acquire) {
            queue.clear();
            let mut got_audio = false;
            while let Ok(Some(frames)) = capture_client.get_next_packet_size() {
                if frames == 0 {
                    break;
                }
                if capture_client.read_from_device_to_deque(&mut queue).is_ok() {
                    got_audio = true;
                } else {
                    break;
                }
            }

            if got_audio && !queue.is_empty() {
                last_packet_at = Instant::now();
                chunk.clear();
                if is_input && muted.load(Ordering::Acquire) {
                    // Canlı mikrofon susturma: süreci yeniden başlatmadan PCM verisini sıfırla.
                    chunk.resize(queue.len(), 0);
                } else {
                    chunk.extend(queue.iter().copied());
                }
                if !write_all_pipe(pipe, &chunk) {
                    break;
                }
            } else if last_packet_at.elapsed() >= Duration::from_millis(20) {
                // WASAPI loopback sessizken paket üretmez; A/V senkronunun durmaması için sessizlik yaz.
                last_packet_at = Instant::now();
                if !write_all_pipe(pipe, &silence) {
                    break;
                }
            }

            thread::sleep(Duration::from_millis(8));
        }

        let _ = audio_client.stop_stream();
        Ok(())
    })();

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
