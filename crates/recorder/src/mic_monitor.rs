use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use rustrec_core::AudioConfig;

#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
#[cfg(unix)]
use std::sync::Mutex;

const GATE_HOLD_FRAMES: usize = 7_200; // ~150 ms @ 48 kHz stereo
const GATE_HYSTERESIS_DB: f32 = 4.0;
const MIN_DBFS: f32 = -60.0;
const MIN_GAIN_DB: f32 = -12.0;
const MAX_GAIN_DB: f32 = 18.0;
const MIN_GATE_DB: f32 = -60.0;
const MAX_GATE_DB: f32 = -10.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MicDspSettings {
    pub gain_db: f32,
    pub noise_gate_enabled: bool,
    pub noise_gate_db: f32,
    pub ptt_enabled: bool,
}

impl Default for MicDspSettings {
    fn default() -> Self {
        Self {
            gain_db: 0.0,
            noise_gate_enabled: false,
            noise_gate_db: -40.0,
            ptt_enabled: false,
        }
    }
}

impl MicDspSettings {
    pub fn from_audio_config(audio: &AudioConfig) -> Self {
        let gain_db = if audio.mic_gain_db.is_finite() {
            audio.mic_gain_db.clamp(MIN_GAIN_DB, MAX_GAIN_DB)
        } else {
            0.0
        };
        let noise_gate_db = if audio.mic_noise_gate_db.is_finite() {
            audio.mic_noise_gate_db.clamp(MIN_GATE_DB, MAX_GATE_DB)
        } else {
            -40.0
        };
        Self {
            gain_db,
            noise_gate_enabled: audio.mic_noise_gate_enabled,
            noise_gate_db,
            ptt_enabled: audio.mic_ptt_enabled,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MicGateState {
    hold_samples_remaining: usize,
    is_open: bool,
    envelope: f32,
}

impl MicGateState {
    pub fn is_open(&self) -> bool {
        self.is_open
    }
}

/// 16-bit signed little-endian PCM verisinden `(peak_0_to_1, dbfs_clamped_neg60_to_0)` hesaplar.
pub fn compute_pcm_s16le_level(bytes: &[u8]) -> (f32, f32) {
    let mut max_abs: u32 = 0;
    for pair in bytes.as_chunks::<2>().0 {
        let sample = i16::from_le_bytes([pair[0], pair[1]]);
        let abs = u32::from(sample.unsigned_abs());
        if abs > max_abs {
            max_abs = abs;
        }
    }
    let peak = (max_abs as f32 / 32_768.0).clamp(0.0, 1.0);
    let dbfs = if peak <= 1e-6 {
        MIN_DBFS
    } else {
        (20.0 * peak.log10()).clamp(MIN_DBFS, 0.0)
    };
    (peak, dbfs)
}

/// Mikrofon s16le PCM verisine sırasıyla susturma / bas-konuş (PTT), doğrusal kazanç (gain)
/// ve histerezisli gürültü kapısı (noise gate) uygular.
pub fn apply_mic_dsp_s16le(
    pcm: &mut [u8],
    dsp: &MicDspSettings,
    gate: &mut MicGateState,
    muted: bool,
    ptt_held: bool,
) {
    if muted || (dsp.ptt_enabled && !ptt_held) {
        pcm.fill(0);
        gate.is_open = false;
        gate.hold_samples_remaining = 0;
        gate.envelope = 0.0;
        return;
    }

    let safe_gain_db = if dsp.gain_db.is_finite() {
        dsp.gain_db.clamp(MIN_GAIN_DB, MAX_GAIN_DB)
    } else {
        0.0
    };
    let linear_gain = 10f32.powf(safe_gain_db / 20.0);

    if (linear_gain - 1.0).abs() > f32::EPSILON {
        for pair in pcm.as_chunks_mut::<2>().0 {
            let sample = i16::from_le_bytes([pair[0], pair[1]]);
            let scaled = (f32::from(sample) * linear_gain)
                .round()
                .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
            let bytes = scaled.to_le_bytes();
            pair[0] = bytes[0];
            pair[1] = bytes[1];
        }
    }

    if !dsp.noise_gate_enabled {
        gate.is_open = true;
        gate.envelope = 1.0;
        return;
    }

    let threshold_db = if dsp.noise_gate_db.is_finite() {
        dsp.noise_gate_db.clamp(MIN_GATE_DB, MAX_GATE_DB)
    } else {
        -40.0
    };
    let close_threshold_db = threshold_db - GATE_HYSTERESIS_DB;
    let (_, chunk_dbfs) = compute_pcm_s16le_level(pcm);
    let frames = (pcm.len() / 4).max(1);

    if chunk_dbfs >= threshold_db {
        gate.is_open = true;
        gate.hold_samples_remaining = GATE_HOLD_FRAMES;
    } else if gate.is_open {
        if gate.hold_samples_remaining > 0 {
            gate.hold_samples_remaining = gate.hold_samples_remaining.saturating_sub(frames);
        }
        if gate.hold_samples_remaining == 0 && chunk_dbfs < close_threshold_db {
            gate.is_open = false;
        }
    }

    if gate.is_open {
        gate.envelope = 1.0;
    } else {
        let mut env = gate.envelope;
        for pair in pcm.as_chunks_mut::<2>().0 {
            env *= 0.99;
            if env < 0.001 {
                env = 0.0;
            }
            if env == 0.0 {
                pair[0] = 0;
                pair[1] = 0;
            } else {
                let sample = i16::from_le_bytes([pair[0], pair[1]]);
                let att = (f32::from(sample) * env)
                    .round()
                    .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
                let bytes = att.to_le_bytes();
                pair[0] = bytes[0];
                pair[1] = bytes[1];
            }
        }
        gate.envelope = env;
    }
}

/// Yalnızca Ayarlar ekranındaki mikrofon testi açıkken çalışan talep-üzerine VU metre.
/// `stop()` veya `Drop` çağrıldığında arka plan iş parçacığını/sürecini hemen kapatır (%0 boşta CPU).
pub struct MicLevelMonitor {
    stop: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    peak_bits: Arc<AtomicU32>,
    dbfs_bits: Arc<AtomicU32>,
    #[cfg(unix)]
    child_slot: Arc<Mutex<Option<Child>>>,
    join: Option<JoinHandle<()>>,
}

impl MicLevelMonitor {
    pub fn start(source: String) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicBool::new(false));
        let peak_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let dbfs_bits = Arc::new(AtomicU32::new(MIN_DBFS.to_bits()));

        let stop_clone = Arc::clone(&stop);
        let active_clone = Arc::clone(&active);
        let peak_clone = Arc::clone(&peak_bits);
        let dbfs_clone = Arc::clone(&dbfs_bits);

        #[cfg(unix)]
        let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        #[cfg(unix)]
        let child_clone = Arc::clone(&child_slot);

        let join = thread::Builder::new()
            .name("mic-level-monitor".to_string())
            .spawn(move || {
                #[cfg(windows)]
                run_windows_monitor(source, stop_clone, active_clone, peak_clone, dbfs_clone);
                #[cfg(unix)]
                run_unix_monitor(
                    source,
                    stop_clone,
                    active_clone,
                    peak_clone,
                    dbfs_clone,
                    child_clone,
                );
                #[cfg(not(any(unix, windows)))]
                {
                    let _ = (source, stop_clone, active_clone, peak_clone, dbfs_clone);
                }
            })
            .ok();

        Self {
            stop,
            active,
            peak_bits,
            dbfs_bits,
            #[cfg(unix)]
            child_slot,
            join,
        }
    }

    pub fn level(&self) -> (f32, f32) {
        let peak = f32::from_bits(self.peak_bits.load(Ordering::Acquire));
        let dbfs = f32::from_bits(self.dbfs_bits.load(Ordering::Acquire));
        (peak, dbfs)
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(unix)]
        {
            if let Ok(mut guard) = self.child_slot.lock() {
                if let Some(mut child) = guard.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
        self.active.store(false, Ordering::Release);
    }
}

impl Drop for MicLevelMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(unix)]
fn clean_unix_source(source: &str) -> String {
    let trimmed = source.trim();
    trimmed.strip_prefix("device:").unwrap_or(trimmed).to_string()
}

#[cfg(unix)]
fn spawn_unix_meter_child(source: &str) -> Option<Child> {
    let clean = clean_unix_source(source);
    let mut parec = Command::new("parec");
    parec.args([
        "--format=s16le",
        "--rate=16000",
        "--channels=1",
        "--latency-msec=40",
    ]);
    if !clean.is_empty() && clean != "default_input" {
        parec.arg(format!("--device={clean}"));
    }
    parec
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    if let Ok(child) = parec.spawn() {
        return Some(child);
    }

    let ff_src = if clean.is_empty() || clean == "default_input" {
        "default"
    } else {
        clean.as_str()
    };
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "pulse",
            "-i",
            ff_src,
            "-ar",
            "16000",
            "-ac",
            "1",
            "-f",
            "s16le",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    ffmpeg.spawn().ok()
}

#[cfg(unix)]
fn run_unix_monitor(
    source: String,
    stop: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    peak_bits: Arc<AtomicU32>,
    dbfs_bits: Arc<AtomicU32>,
    child_slot: Arc<Mutex<Option<Child>>>,
) {
    let Some(mut child) = spawn_unix_meter_child(&source) else {
        tracing::warn!(source = %source, "Mikrofon seviye izleyici başlatılamadı (parec / ffmpeg yok)");
        return;
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };

    if let Ok(mut guard) = child_slot.lock() {
        if stop.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        *guard = Some(child);
    }

    active.store(true, Ordering::Release);
    // 16 kHz * 1 kanal * 2 bayt * 40 ms = 1280 bayt
    let mut buf = [0u8; 1_280];
    while !stop.load(Ordering::Acquire) {
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let (peak, dbfs) = compute_pcm_s16le_level(&buf[..n]);
                peak_bits.store(peak.to_bits(), Ordering::Release);
                dbfs_bits.store(dbfs.to_bits(), Ordering::Release);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    active.store(false, Ordering::Release);
    if let Ok(mut guard) = child_slot.lock() {
        if let Some(mut c) = guard.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[cfg(windows)]
fn run_windows_monitor(
    source: String,
    stop: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    peak_bits: Arc<AtomicU32>,
    dbfs_bits: Arc<AtomicU32>,
) {
    use std::collections::VecDeque;
    use std::time::Duration;
    use wasapi::{
        initialize_mta, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat,
    };

    let _ = initialize_mta();
    let Ok(enumerator) = DeviceEnumerator::new() else {
        tracing::warn!("Mikrofon seviye izleyici için WASAPI başlatılamadı");
        return;
    };

    let trimmed = source.trim();
    let device = if trimmed.is_empty() || trimmed == "default_input" {
        enumerator.get_default_device(&Direction::Capture).ok()
    } else {
        let clean = trimmed.strip_prefix("device:").unwrap_or(trimmed);
        // wasapi 0.22.0 DeviceEnumerator::get_device() içinde UAF hatası olduğundan
        // cihaz koleksiyonunu ID eşleşmesiyle tara.
        let mut found = None;
        if let Ok(col) = enumerator.get_device_collection(&Direction::Capture) {
            if let Ok(count) = col.get_nbr_devices() {
                for idx in 0..count {
                    if let Ok(dev) = col.get_device_at_index(idx) {
                        if dev.get_id().ok().as_deref() == Some(clean) {
                            found = Some(dev);
                            break;
                        }
                    }
                }
            }
        }
        found.or_else(|| enumerator.get_default_device(&Direction::Capture).ok())
    };

    let Some(device) = device else {
        tracing::warn!(source = %source, "Mikrofon seviye izleyici için ses cihazı bulunamadı");
        return;
    };

    let Ok(mut audio_client) = device.get_iaudioclient() else {
        return;
    };
    let desired = WaveFormat::new(16, 16, &SampleType::Int, 48_000, 2, None);
    let mode = StreamMode::PollingShared {
        autoconvert: true,
        buffer_duration_hns: 400_000,
    };
    if audio_client
        .initialize_client(&desired, &Direction::Capture, &mode)
        .is_err()
    {
        return;
    }
    let Ok(capture_client) = audio_client.get_audiocaptureclient() else {
        return;
    };
    if audio_client.start_stream().is_err() {
        return;
    }

    active.store(true, Ordering::Release);
    let mut queue: VecDeque<u8> = VecDeque::with_capacity(32_768);
    let mut flat: Vec<u8> = Vec::with_capacity(32_768);

    while !stop.load(Ordering::Acquire) {
        queue.clear();
        let mut got = false;
        loop {
            let frames = match capture_client.get_next_packet_size() {
                Ok(Some(f)) => f,
                Ok(None) | Err(_) => break,
            };
            if frames == 0 {
                break;
            }
            let before_len = queue.len();
            match capture_client.read_from_device_to_deque(&mut queue) {
                Ok(info) => {
                    if info.flags.silent && queue.len() > before_len {
                        for b in queue.iter_mut().skip(before_len) {
                            *b = 0;
                        }
                    }
                    got = true;
                }
                Err(_) => break,
            }
        }

        if got && !queue.is_empty() {
            flat.clear();
            flat.extend(queue.iter().copied());
            let (peak, dbfs) = compute_pcm_s16le_level(&flat);
            peak_bits.store(peak.to_bits(), Ordering::Release);
            dbfs_bits.store(dbfs.to_bits(), Ordering::Release);
        }

        thread::sleep(Duration::from_millis(20));
    }

    let _ = audio_client.stop_stream();
    active.store(false, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples_to_s16le(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    fn s16le_to_samples(bytes: &[u8]) -> Vec<i16> {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect()
    }

    #[test]
    fn compute_pcm_s16le_level_silence_and_full_scale() {
        let silence = vec![0u8; 64];
        let (peak, dbfs) = compute_pcm_s16le_level(&silence);
        assert_eq!(peak, 0.0);
        assert_eq!(dbfs, -60.0);

        let full = samples_to_s16le(&[0, 16_384, -32_768, 0]);
        let (peak, dbfs) = compute_pcm_s16le_level(&full);
        assert!((peak - 1.0).abs() < 1e-4);
        assert!(dbfs.abs() < 0.01);

        let half = samples_to_s16le(&[16_384, -16_384]);
        let (peak, dbfs) = compute_pcm_s16le_level(&half);
        assert!((peak - 0.5).abs() < 1e-4);
        assert!((dbfs - (-6.02)).abs() < 0.1);
    }

    #[test]
    fn apply_mic_dsp_handles_mute_and_ptt_silence() {
        let dsp = MicDspSettings {
            gain_db: 6.0,
            noise_gate_enabled: false,
            noise_gate_db: -40.0,
            ptt_enabled: true,
        };
        let mut gate = MicGateState::default();

        // PTT basılı değil -> tamamen sıfırlanmalı
        let mut pcm = samples_to_s16le(&[5_000, -5_000, 3_000, -3_000]);
        apply_mic_dsp_s16le(&mut pcm, &dsp, &mut gate, false, false);
        assert!(pcm.iter().all(|&b| b == 0));

        // Susturulmuş ve PTT basılı -> tamamen sıfırlanmalı
        let mut pcm_muted = samples_to_s16le(&[5_000, -5_000, 3_000, -3_000]);
        apply_mic_dsp_s16le(&mut pcm_muted, &dsp, &mut gate, true, true);
        assert!(pcm_muted.iter().all(|&b| b == 0));

        // Susturulmamış ve PTT basılı -> kazanç uygulanmalı (+6 dB ~ 2x)
        let mut pcm_live = samples_to_s16le(&[4_000, -4_000, 20_000, -20_000]);
        apply_mic_dsp_s16le(&mut pcm_live, &dsp, &mut gate, false, true);
        let out = s16le_to_samples(&pcm_live);
        assert!((out[0] - 7_981).abs() < 20);
        assert!((out[1] - (-7_981)).abs() < 20);
        assert_eq!(out[2], i16::MAX);
        assert_eq!(out[3], i16::MIN);
    }

    #[test]
    fn apply_mic_dsp_noise_gate_open_hold_hysteresis_and_close() {
        let dsp = MicDspSettings {
            gain_db: 0.0,
            noise_gate_enabled: true,
            noise_gate_db: -30.0, // close threshold = -34 dB (~654 amplitude)
            ptt_enabled: false,
        };
        let mut gate = MicGateState::default();

        // Başlangıçta eşik altı sinyal -> kapı kapalı, sönümlenip sıfırlanmalı
        let quiet_sample = 100i16; // ~-50 dBFS
        let mut quiet = samples_to_s16le(&vec![quiet_sample; 400]);
        apply_mic_dsp_s16le(&mut quiet, &dsp, &mut gate, false, true);
        assert!(!gate.is_open());
        assert!(quiet.iter().all(|&b| b == 0));

        // Eşik üstü sinyal (-12 dBFS) -> kapı açılmalı ve veri bozulmadan geçmeli
        let loud_sample = 8_000i16;
        let mut loud = samples_to_s16le(&vec![loud_sample; 400]);
        apply_mic_dsp_s16le(&mut loud, &dsp, &mut gate, false, true);
        assert!(gate.is_open());
        assert_eq!(s16le_to_samples(&loud)[0], loud_sample);

        // Tutma (hold) süresi boyunca sessiz sinyal gelse bile açık kalmalı (400 sample = 200 frame < 7200)
        let mut hold_chunk = samples_to_s16le(&vec![quiet_sample; 400]);
        apply_mic_dsp_s16le(&mut hold_chunk, &dsp, &mut gate, false, true);
        assert!(gate.is_open());
        assert_eq!(s16le_to_samples(&hold_chunk)[0], quiet_sample);

        // 7200 frame dolana kadar devam edelim; histerezis bandında (-32 dBFS ~ 823) açık kalmalı
        let mid_sample = 823i16;
        for _ in 0..40 {
            let mut mid = samples_to_s16le(&vec![mid_sample; 400]);
            apply_mic_dsp_s16le(&mut mid, &dsp, &mut gate, false, true);
            assert!(gate.is_open(), "histerezis bandında kapı açık kalmalı");
        }

        // Kapanma eşiğinin (-34 dBFS) altına düşünce (hold süresi bitti) kapanmalı
        let mut close_chunk = samples_to_s16le(&vec![quiet_sample; 2_000]);
        apply_mic_dsp_s16le(&mut close_chunk, &dsp, &mut gate, false, true);
        assert!(!gate.is_open());
        let tail = s16le_to_samples(&close_chunk);
        assert_eq!(*tail.last().unwrap(), 0);
    }

    #[test]
    fn mic_dsp_from_audio_config_clamps_bounds() {
        let audio = AudioConfig {
            mic_gain_db: 99.0,
            mic_noise_gate_enabled: true,
            mic_noise_gate_db: -120.0,
            mic_ptt_enabled: true,
            ..Default::default()
        };
        let dsp = MicDspSettings::from_audio_config(&audio);
        assert_eq!(dsp.gain_db, 18.0);
        assert!(dsp.noise_gate_enabled);
        assert_eq!(dsp.noise_gate_db, -60.0);
        assert!(dsp.ptt_enabled);
    }
}
