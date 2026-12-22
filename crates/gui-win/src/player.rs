use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eframe::egui;
use rustrec_core::{configure_background_command, resolve_bundled_binary};
use rustrec_media::{build_mixed_audio_filter, AudioChannelMix};

const MAX_PREVIEW_W: u32 = 1920;
const MAX_PREVIEW_H: u32 = 1080;
const AUDIO_SR: u32 = 48_000;
const AUDIO_CHANNELS: u32 = 2;

fn compute_preview_size(src_w: u32, src_h: u32) -> (u32, u32) {
    let w = src_w.max(2);
    let h = src_h.max(2);
    let scale = (MAX_PREVIEW_W as f64 / w as f64)
        .min(MAX_PREVIEW_H as f64 / h as f64)
        .min(1.0);
    let out_w = ((w as f64 * scale).round() as u32 / 2 * 2).max(2);
    let out_h = ((h as f64 * scale).round() as u32 / 2 * 2).max(2);
    (out_w, out_h)
}

struct SharedFrame {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
    seq: u64,
}

struct SessionHandles {
    stop: Arc<AtomicBool>,
    video_join: Option<JoinHandle<()>>,
    audio_join: Option<JoinHandle<()>>,
}

impl SessionHandles {
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.video_join.take() {
            let _ = j.join();
        }
        if let Some(j) = self.audio_join.take() {
            let _ = j.join();
        }
    }
}

/// Saf Rust + `ffmpeg.exe` + Windows `waveOut` gömülü video oynatıcı.
/// Harici `libmpv` / `libvlc` / GTK DLL'lerine sıfır bağımlılık.
pub struct EmbeddedPlayer {
    path: PathBuf,
    width: u32,
    height: u32,
    preview_fps: u32,
    duration: f64,
    audio_stream_count: usize,
    position: f64,
    paused: bool,
    speed: f64,
    muted: bool,
    volume: f32,
    mixes: Vec<AudioChannelMix>,
    clock_anchor: Instant,
    clock_pos: f64,
    frame_slot: Arc<Mutex<Option<SharedFrame>>>,
    last_uploaded_seq: u64,
    texture: Option<egui::TextureHandle>,
    session: Option<SessionHandles>,
}

impl EmbeddedPlayer {
    pub fn new(
        path: PathBuf,
        src_w: u32,
        src_h: u32,
        src_fps: f64,
        duration: f64,
        mixes: Vec<AudioChannelMix>,
        audio_stream_count: usize,
    ) -> Self {
        let (width, height) = compute_preview_size(src_w, src_h);
        let preview_fps = if src_fps.is_finite() && src_fps > 1.0 {
            src_fps.clamp(24.0, 60.0).round() as u32
        } else {
            60
        };
        let mut player = Self {
            path,
            width,
            height,
            preview_fps,
            duration: duration.max(0.0),
            audio_stream_count,
            position: 0.0,
            paused: false,
            speed: 1.0,
            muted: false,
            volume: 0.8,
            mixes,
            clock_anchor: Instant::now(),
            clock_pos: 0.0,
            frame_slot: Arc::new(Mutex::new(None)),
            last_uploaded_seq: 0,
            texture: None,
            session: None,
        };
        player.restart_stream(0.0, true);
        player
    }

    pub fn set_path(&mut self, path: PathBuf) {
        self.path = path;
    }

    pub fn position(&self) -> f64 {
        self.position
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn is_muted(&self) -> bool {
        self.muted
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    pub fn speed(&self) -> f64 {
        self.speed
    }

    pub fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        if self.paused {
            self.stop_session();
            self.restart_stream(self.position, false);
        } else {
            self.clock_anchor = Instant::now();
            self.clock_pos = self.position;
            self.restart_stream(self.position, true);
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if !self.paused {
            self.restart_stream(self.position, true);
        }
    }

    pub fn set_volume(&mut self, vol: f32) {
        self.volume = vol.clamp(0.0, 1.0);
        if !self.paused && !self.muted {
            self.restart_stream(self.position, true);
        }
    }

    pub fn set_speed(&mut self, speed: f64) {
        let clamped = speed.clamp(0.5, 2.0);
        if (self.speed - clamped).abs() < 0.01 {
            return;
        }
        self.speed = clamped;
        self.clock_anchor = Instant::now();
        self.clock_pos = self.position;
        if !self.paused {
            self.restart_stream(self.position, true);
        }
    }

    pub fn set_audio_mixer(&mut self, mixes: Vec<AudioChannelMix>) {
        self.mixes = mixes;
        if !self.paused && !self.muted {
            self.restart_stream(self.position, true);
        }
    }

    pub fn seek(&mut self, secs: f64, exact: bool) {
        let clamped = secs.clamp(0.0, self.duration.max(0.0));
        self.position = clamped;
        self.clock_pos = clamped;
        self.clock_anchor = Instant::now();
        if exact || !self.paused {
            self.restart_stream(clamped, !self.paused);
        } else {
            self.restart_stream(clamped, false);
        }
    }

    pub fn seek_relative(&mut self, delta: f64) {
        self.seek(self.position + delta, true);
    }

    pub fn step_frame(&mut self, forward: bool) {
        self.paused = true;
        let delta = if forward { 1.0 / 30.0 } else { -1.0 / 30.0 };
        self.seek(self.position + delta, true);
    }

    pub fn tick(&mut self, ctx: &egui::Context) -> Option<&egui::TextureHandle> {
        if !self.paused {
            let elapsed = self.clock_anchor.elapsed().as_secs_f64() * self.speed;
            let next = (self.clock_pos + elapsed).min(self.duration.max(0.0));
            self.position = next;
            if self.duration > 0.0 && next >= self.duration {
                self.paused = true;
                self.stop_session();
            } else {
                let wait_ms = (1000 / self.preview_fps.max(1)).clamp(12, 33);
                ctx.request_repaint_after(Duration::from_millis(u64::from(wait_ms)));
            }
        }

        // Sıfır-klonlama swap: 1080p RGBA kareyi bellek kopyalamadan çek.
        let new_frame = self.frame_slot.lock().ok().and_then(|mut g| {
            let f = g.as_ref()?;
            if f.seq > self.last_uploaded_seq {
                g.take()
            } else {
                None
            }
        });

        if let Some(frame) = new_frame {
            let img = egui::ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.rgba);
            match self.texture.as_mut() {
                Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
                None => {
                    self.texture = Some(ctx.load_texture(
                        "rustrec_editor_frame",
                        img,
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }
            self.last_uploaded_seq = frame.seq;
        }

        self.texture.as_ref()
    }

    fn stop_session(&mut self) {
        if let Some(mut s) = self.session.take() {
            s.stop();
        }
    }

    fn restart_stream(&mut self, start_secs: f64, play_continuous: bool) {
        self.stop_session();
        let stop = Arc::new(AtomicBool::new(false));
        let path = self.path.clone();
        let w = self.width;
        let h = self.height;
        let preview_fps = self.preview_fps;
        let speed = self.speed;
        let slot = Arc::clone(&self.frame_slot);
        let stop_v = Arc::clone(&stop);

        let video_join = thread::Builder::new()
            .name("win-video-decode".to_string())
            .spawn(move || {
                run_video_pipe(
                    &path,
                    start_secs,
                    w,
                    h,
                    preview_fps,
                    speed,
                    play_continuous,
                    stop_v,
                    slot,
                );
            })
            .ok();

        let audio_join = if play_continuous && !self.muted && self.volume > 0.005 {
            let path_a = self.path.clone();
            let stop_a = Arc::clone(&stop);
            let mixes = self.mixes.clone();
            let count = self.audio_stream_count;
            let vol = self.volume;
            thread::Builder::new()
                .name("win-audio-decode".to_string())
                .spawn(move || {
                    run_audio_pipe(&path_a, start_secs, speed, vol, count, &mixes, stop_a);
                })
                .ok()
        } else {
            None
        };

        self.clock_anchor = Instant::now();
        self.clock_pos = start_secs;
        self.session = Some(SessionHandles {
            stop,
            video_join,
            audio_join,
        });
    }
}

impl Drop for EmbeddedPlayer {
    fn drop(&mut self) {
        self.stop_session();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_video_pipe(
    path: &Path,
    start_secs: f64,
    w: u32,
    h: u32,
    preview_fps: u32,
    speed: f64,
    continuous: bool,
    stop: Arc<AtomicBool>,
    slot: Arc<Mutex<Option<SharedFrame>>>,
) {
    let ffmpeg = resolve_bundled_binary("ffmpeg");
    let mut cmd = Command::new(&ffmpeg);
    configure_background_command(&mut cmd);
    let vf = if continuous {
        if (speed - 1.0).abs() > 0.01 {
            format!(
                "setpts=PTS/{speed:.3},fps={preview_fps},scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=#0b0e14"
            )
        } else {
            format!(
                "fps={preview_fps},scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=#0b0e14"
            )
        }
    } else {
        format!(
            "scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=#0b0e14"
        )
    };

    cmd.args([
        "-hide_banner",
        "-v",
        "error",
        "-hwaccel",
        "auto",
        "-threads",
        "2",
        "-ss",
        &format!("{start_secs:.3}"),
        "-i",
    ])
    .arg(path)
    .args(["-an", "-vf", &vf]);
    if !continuous {
        cmd.args(["-frames:v", "1"]);
    }
    cmd.args(["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };

    let frame_bytes = (w as usize) * (h as usize) * 4;
    let mut buf = vec![0u8; frame_bytes];
    let frame_interval = Duration::from_secs_f64(1.0 / preview_fps.max(1) as f64);
    let start_wall = Instant::now();
    let mut frame_idx: u64 = 0;
    let mut seq: u64 = 0;

    while !stop.load(Ordering::Acquire) {
        if stdout.read_exact(&mut buf).is_err() {
            break;
        }
        frame_idx += 1;
        seq += 1;
        if let Ok(mut guard) = slot.lock() {
            let next_buf = match guard.take() {
                Some(old) => old.rgba,
                None => vec![0u8; frame_bytes],
            };
            let ready = std::mem::replace(&mut buf, next_buf);
            *guard = Some(SharedFrame {
                width: w as usize,
                height: h as usize,
                rgba: ready,
                seq,
            });
        }
        if !continuous {
            break;
        }
        let target_wall = start_wall + frame_interval * (frame_idx as u32);
        let now = Instant::now();
        if target_wall > now {
            let sleep = (target_wall - now).min(Duration::from_millis(50));
            thread::sleep(sleep);
        }
    }

    kill_child(&mut child);
}

fn kill_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(windows)]
fn run_audio_pipe(
    path: &Path,
    start_secs: f64,
    speed: f64,
    master_vol: f32,
    audio_count: usize,
    mixes: &[AudioChannelMix],
    stop: Arc<AtomicBool>,
) {
    use windows_sys::Win32::Media::Audio::{
        waveOutClose, waveOutOpen, waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader,
        waveOutWrite, HWAVEOUT, WAVEFORMATEX, WAVEHDR, WAVE_FORMAT_PCM,
    };

    if audio_count == 0 {
        return;
    }

    let Some(base_filter) = build_mixed_audio_filter(audio_count, mixes) else {
        return;
    };
    let atempo = if (speed - 1.0).abs() > 0.01 {
        format!(",atempo={:.2}", speed.clamp(0.5, 2.0))
    } else {
        String::new()
    };
    let filter = format!("{base_filter};[aout]volume={master_vol:.2}{atempo}[final]");

    let ffmpeg = resolve_bundled_binary("ffmpeg");
    let mut cmd = Command::new(&ffmpeg);
    configure_background_command(&mut cmd);
    cmd.args([
        "-hide_banner",
        "-v",
        "error",
        "-threads",
        "1",
        "-ss",
        &format!("{start_secs:.3}"),
        "-i",
    ])
    .arg(path)
    .args([
        "-vn",
        "-filter_complex",
        &filter,
        "-map",
        "[final]",
        "-ar",
        &AUDIO_SR.to_string(),
        "-ac",
        &AUDIO_CHANNELS.to_string(),
        "-f",
        "s16le",
        "pipe:1",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    let Some(mut stdout) = child.stdout.take() else {
        kill_child(&mut child);
        return;
    };

    unsafe {
        let mut hwo: HWAVEOUT = std::ptr::null_mut();
        let wfx = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: AUDIO_CHANNELS as u16,
            nSamplesPerSec: AUDIO_SR,
            nAvgBytesPerSec: AUDIO_SR * AUDIO_CHANNELS * 2,
            nBlockAlign: (AUDIO_CHANNELS * 2) as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        if waveOutOpen(&mut hwo, u32::MAX, &wfx, 0, 0, 0) != 0 || hwo.is_null() {
            kill_child(&mut child);
            return;
        }

        const NUM_BUFS: usize = 4;
        const BUF_BYTES: usize = (AUDIO_SR as usize) * (AUDIO_CHANNELS as usize) * 2 / 20; // 50 ms
        let mut buffers: Vec<Vec<u8>> = (0..NUM_BUFS).map(|_| vec![0u8; BUF_BYTES]).collect();
        let mut headers: Vec<WAVEHDR> = (0..NUM_BUFS)
            .map(|_| std::mem::zeroed::<WAVEHDR>())
            .collect();
        let mut idx = 0usize;

        const WHDR_DONE: u32 = 0x01;
        const WHDR_PREPARED: u32 = 0x02;

        while !stop.load(Ordering::Acquire) {
            if headers[idx].dwFlags & WHDR_PREPARED != 0 {
                if headers[idx].dwFlags & WHDR_DONE == 0 {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                waveOutUnprepareHeader(
                    hwo,
                    &mut headers[idx],
                    std::mem::size_of::<WAVEHDR>() as u32,
                );
                headers[idx].dwFlags = 0;
            }

            let mut filled = 0usize;
            while filled < BUF_BYTES && !stop.load(Ordering::Acquire) {
                match stdout.read(&mut buffers[idx][filled..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => filled += n,
                }
            }
            if filled == 0 || stop.load(Ordering::Acquire) {
                break;
            }

            headers[idx] = std::mem::zeroed();
            headers[idx].lpData = buffers[idx].as_mut_ptr();
            headers[idx].dwBufferLength = filled as u32;
            waveOutPrepareHeader(
                hwo,
                &mut headers[idx],
                std::mem::size_of::<WAVEHDR>() as u32,
            );
            waveOutWrite(
                hwo,
                &mut headers[idx],
                std::mem::size_of::<WAVEHDR>() as u32,
            );
            idx = (idx + 1) % NUM_BUFS;
        }

        waveOutReset(hwo);
        for hdr in &mut headers {
            if hdr.dwFlags & 0x02 != 0 {
                waveOutUnprepareHeader(hwo, hdr, std::mem::size_of::<WAVEHDR>() as u32);
            }
        }
        waveOutClose(hwo);
    }

    kill_child(&mut child);
}

#[cfg(not(windows))]
fn run_audio_pipe(
    _path: &Path,
    _start_secs: f64,
    _speed: f64,
    _master_vol: f32,
    _audio_count: usize,
    _mixes: &[AudioChannelMix],
    _stop: Arc<AtomicBool>,
) {
}
