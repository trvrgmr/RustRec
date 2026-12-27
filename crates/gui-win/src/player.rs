use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use rustrec_core::{configure_background_command, resolve_bundled_binary};
use rustrec_media::{build_mixed_audio_filter, AudioChannelMix};

const MIN_PREVIEW_W: u32 = 640;
const MIN_PREVIEW_H: u32 = 360;
const MAX_PREVIEW_W: u32 = 1280;
const MAX_PREVIEW_H: u32 = 720;
const MAX_PREVIEW_FPS: u32 = 30;
const SCRUB_THROTTLE: Duration = Duration::from_millis(90);
const VIEWPORT_RESIZE_THROTTLE: Duration = Duration::from_millis(250);
const AUDIO_SR: u32 = 48_000;
const AUDIO_CHANNELS: u32 = 2;

fn compute_preview_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let w = src_w.max(2);
    let h = src_h.max(2);
    let cap_w = max_w.clamp(MIN_PREVIEW_W, MAX_PREVIEW_W);
    let cap_h = max_h.clamp(MIN_PREVIEW_H, MAX_PREVIEW_H);
    let scale = (cap_w as f64 / w as f64)
        .min(cap_h as f64 / h as f64)
        .min(1.0);
    let out_w = ((w as f64 * scale).round() as u32 / 2 * 2).max(2);
    let out_h = ((h as f64 * scale).round() as u32 / 2 * 2).max(2);
    (out_w, out_h)
}

struct SharedFrame {
    width: usize,
    height: usize,
    pixels: Vec<egui::Color32>,
    gen: u64,
    seq: u64,
}

struct SessionHandles {
    stop: Arc<AtomicBool>,
    video_child: Arc<Mutex<Option<Child>>>,
    audio_child: Arc<Mutex<Option<Child>>>,
    has_audio: bool,
}

impl SessionHandles {
    /// UI iş parçacığını bloke etmeden (`join` yok) aktif FFmpeg alt süreçlerini sonlandırır.
    fn stop_nonblocking(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut guard) = self.video_child.lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.kill();
            }
        }
        if let Ok(mut guard) = self.audio_child.lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.kill();
            }
        }
    }

    /// Silme/yeniden adlandırma öncesi Windows dosya kilidinin bırakılması için
    /// aktif FFmpeg süreçlerini sonlandırıp kısa süreliğine çıkmalarını bekler.
    fn stop_and_wait(&mut self, max_wait: Duration) {
        self.stop.store(true, Ordering::Release);
        let deadline = Instant::now() + max_wait;
        for slot in [&self.video_child, &self.audio_child] {
            if let Ok(mut guard) = slot.lock() {
                if let Some(child) = guard.as_mut() {
                    let _ = child.kill();
                    while Instant::now() < deadline {
                        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(15));
                    }
                }
            }
        }
    }
}

/// Saf Rust + `ffmpeg.exe` + Windows `waveOut` gömülü video oynatıcı.
/// Harici `libmpv` / `libvlc` / GTK DLL'lerine sıfır bağımlılık.
pub struct EmbeddedPlayer {
    path: PathBuf,
    src_w: u32,
    src_h: u32,
    width: u32,
    height: u32,
    preview_fps: u32,
    duration: f64,
    audio_stream_count: usize,
    position: f64,
    play_bounds: Option<(f64, f64)>,
    paused: bool,
    speed: f64,
    muted: bool,
    volume: f32,
    live_volume_bits: Arc<AtomicU32>,
    live_muted: Arc<AtomicBool>,
    mixes: Vec<AudioChannelMix>,
    clock_anchor: Instant,
    clock_pos: f64,
    last_scrub_restart: Option<Instant>,
    last_resize_restart: Option<Instant>,
    generation: Arc<AtomicU64>,
    frame_slot: Arc<Mutex<Option<SharedFrame>>>,
    egui_ctx: Option<egui::Context>,
    last_uploaded_gen: u64,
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
        let (width, height) = compute_preview_size(src_w, src_h, MAX_PREVIEW_W, MAX_PREVIEW_H);
        let preview_fps = if src_fps.is_finite() && src_fps > 1.0 {
            src_fps.clamp(24.0, MAX_PREVIEW_FPS as f64).round() as u32
        } else {
            MAX_PREVIEW_FPS
        };
        let initial_vol: f32 = 0.8;
        let mut player = Self {
            path,
            src_w: src_w.max(2),
            src_h: src_h.max(2),
            width,
            height,
            preview_fps,
            duration: duration.max(0.0),
            audio_stream_count,
            position: 0.0,
            play_bounds: Some((0.0, duration.max(0.0))),
            paused: false,
            speed: 1.0,
            muted: false,
            volume: initial_vol,
            live_volume_bits: Arc::new(AtomicU32::new(initial_vol.to_bits())),
            live_muted: Arc::new(AtomicBool::new(false)),
            mixes,
            clock_anchor: Instant::now(),
            clock_pos: 0.0,
            last_scrub_restart: None,
            last_resize_restart: None,
            generation: Arc::new(AtomicU64::new(0)),
            frame_slot: Arc::new(Mutex::new(None)),
            egui_ctx: None,
            last_uploaded_gen: 0,
            last_uploaded_seq: 0,
            texture: None,
            session: None,
        };
        player.restart_stream(0.0, true, true);
        player
    }

    pub fn set_path(&mut self, path: PathBuf) {
        self.path = path;
    }

    pub fn set_play_bounds(&mut self, start: f64, end: f64) {
        let dur = self.duration.max(0.0);
        let s = start.clamp(0.0, dur);
        let e = end.clamp(s, dur);
        self.play_bounds = Some((s, e));
    }

    fn effective_bounds(&self) -> (f64, f64) {
        let dur = self.duration.max(0.0);
        match self.play_bounds {
            Some((s, e)) => {
                let start = s.clamp(0.0, dur);
                let end = e.clamp(start, dur);
                (start, end)
            }
            None => (0.0, dur),
        }
    }

    pub fn pause_at(&mut self, pos: f64) {
        let clamped = pos.clamp(0.0, self.duration.max(0.0));
        self.position = clamped;
        self.clock_pos = clamped;
        self.clock_anchor = Instant::now();
        self.paused = true;
        self.restart_stream(clamped, false, false);
    }

    /// Önizleme çözünürlüğünü görünüm alanına göre `640x360..=1280x720` aralığında günceller.
    pub fn set_viewport_hint(&mut self, w: u32, h: u32) {
        let cap_w = w.clamp(MIN_PREVIEW_W, MAX_PREVIEW_W);
        let cap_h = h.clamp(MIN_PREVIEW_H, MAX_PREVIEW_H);
        let (target_w, target_h) = compute_preview_size(self.src_w, self.src_h, cap_w, cap_h);
        let dw = target_w.abs_diff(self.width);
        let dh = target_h.abs_diff(self.height);
        if dw < 96 && dh < 64 {
            return;
        }
        let ready = self
            .last_resize_restart
            .is_none_or(|t| t.elapsed() >= VIEWPORT_RESIZE_THROTTLE);
        if !ready {
            return;
        }
        self.width = target_w;
        self.height = target_h;
        self.last_resize_restart = Some(Instant::now());
        let continuous = !self.paused;
        self.restart_stream(self.position, continuous, continuous);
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

    fn has_active_audio(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.has_audio)
    }

    pub fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        if self.paused {
            self.stop_session();
            self.restart_stream(self.position, false, false);
        } else {
            let (trim_start, trim_end) = self.effective_bounds();
            if trim_end > trim_start + 0.05
                && (self.position < trim_start - 0.05 || self.position >= trim_end - 0.05)
            {
                self.position = trim_start;
            } else if self.duration.is_finite()
                && self.duration > 0.2
                && self.position >= self.duration - 0.1
            {
                self.position = trim_start;
            }
            self.clock_anchor = Instant::now();
            self.clock_pos = self.position;
            self.restart_stream(self.position, true, true);
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        self.live_muted.store(muted, Ordering::Release);
        if !muted && !self.paused && self.volume > 0.005 && !self.has_active_audio() {
            self.restart_stream(self.position, true, true);
        }
    }

    pub fn set_volume(&mut self, vol: f32) {
        let clamped = vol.clamp(0.0, 1.0);
        self.volume = clamped;
        self.live_volume_bits.store(clamped.to_bits(), Ordering::Release);
        if !self.paused && !self.muted && clamped > 0.005 && !self.has_active_audio() {
            self.restart_stream(self.position, true, true);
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
            self.restart_stream(self.position, true, true);
        }
    }

    pub fn set_audio_mixer(&mut self, mixes: Vec<AudioChannelMix>) {
        self.mixes = mixes;
        if !self.paused && !self.muted {
            self.restart_stream(self.position, true, true);
        }
    }

    pub fn seek(&mut self, secs: f64, exact: bool) {
        let clamped = secs.clamp(0.0, self.duration.max(0.0));
        self.position = clamped;
        self.clock_pos = clamped;
        self.clock_anchor = Instant::now();
        if exact {
            self.last_scrub_restart = None;
            self.restart_stream(clamped, !self.paused, !self.paused);
        } else {
            let ready = self
                .last_scrub_restart
                .is_none_or(|t| t.elapsed() >= SCRUB_THROTTLE);
            if ready {
                self.last_scrub_restart = Some(Instant::now());
                self.restart_stream(clamped, false, false);
            }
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
        if self.egui_ctx.is_none() {
            self.egui_ctx = Some(ctx.clone());
        }

        if !self.paused {
            let (trim_start, trim_end) = self.effective_bounds();
            let bound_end = if trim_end > trim_start {
                trim_end
            } else {
                self.duration.max(0.0)
            };
            let elapsed = self.clock_anchor.elapsed().as_secs_f64() * self.speed;
            let next = (self.clock_pos + elapsed).min(bound_end);
            self.position = next;
            if bound_end > 0.0 && next >= bound_end {
                self.position = bound_end;
                self.paused = true;
                self.stop_session();
            } else {
                let wait_ms = (1000 / self.preview_fps.max(1)).clamp(20, 40);
                ctx.request_repaint_after(Duration::from_millis(u64::from(wait_ms)));
            }
        }

        let current_gen = self.generation.load(Ordering::Acquire);
        let new_frame = self.frame_slot.lock().ok().and_then(|mut g| {
            let f = g.as_ref()?;
            if f.gen == current_gen
                && (f.gen > self.last_uploaded_gen
                    || (f.gen == self.last_uploaded_gen && f.seq > self.last_uploaded_seq))
            {
                g.take()
            } else {
                None
            }
        });

        if let Some(frame) = new_frame {
            self.last_uploaded_gen = frame.gen;
            self.last_uploaded_seq = frame.seq;
            // Sıfır kopya: decode iş parçacığında hazırlanmış `Vec<Color32>` doğrudan GPU'ya aktarılır.
            let img = egui::ColorImage {
                size: [frame.width, frame.height],
                pixels: frame.pixels,
            };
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
        }

        self.texture.as_ref()
    }

    fn stop_session(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        if let Some(mut s) = self.session.take() {
            s.stop_nonblocking();
        }
    }

    /// Dosya silme veya yeniden adlandırma öncesi oynatıcının dosya tanıtıcısını serbest bırakır.
    pub fn stop_for_file_op(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        if let Some(mut s) = self.session.take() {
            s.stop_and_wait(Duration::from_millis(600));
        }
    }

    pub fn reload_current(&mut self) {
        let continuous = !self.paused;
        self.restart_stream(self.position, continuous, continuous);
    }

    fn restart_stream(&mut self, start_secs: f64, play_continuous: bool, with_audio: bool) {
        self.stop_session();
        let my_gen = self.generation.load(Ordering::Acquire);
        let stop = Arc::new(AtomicBool::new(false));
        let video_child = Arc::new(Mutex::new(None));
        let audio_child = Arc::new(Mutex::new(None));

        let path = self.path.clone();
        let src_w = self.src_w;
        let src_h = self.src_h;
        let w = self.width;
        let h = self.height;
        let preview_fps = self.preview_fps;
        let speed = self.speed;
        let slot = Arc::clone(&self.frame_slot);
        let stop_v = Arc::clone(&stop);
        let gen_v = Arc::clone(&self.generation);
        let child_v = Arc::clone(&video_child);
        let ctx_v = self.egui_ctx.clone();

        let _ = thread::Builder::new()
            .name("win-video-decode".to_string())
            .spawn(move || {
                run_video_pipe(
                    &path,
                    start_secs,
                    src_w,
                    src_h,
                    w,
                    h,
                    preview_fps,
                    speed,
                    play_continuous,
                    my_gen,
                    gen_v,
                    stop_v,
                    child_v,
                    slot,
                    ctx_v,
                );
            });

        let spawn_audio =
            with_audio && play_continuous && !self.muted && self.volume > 0.005 && self.audio_stream_count > 0;
        if spawn_audio {
            let path_a = self.path.clone();
            let stop_a = Arc::clone(&stop);
            let mixes = self.mixes.clone();
            let count = self.audio_stream_count;
            let live_vol = Arc::clone(&self.live_volume_bits);
            let live_muted = Arc::clone(&self.live_muted);
            let child_a = Arc::clone(&audio_child);
            let _ = thread::Builder::new()
                .name("win-audio-decode".to_string())
                .spawn(move || {
                    run_audio_pipe(
                        &path_a,
                        start_secs,
                        speed,
                        live_vol,
                        live_muted,
                        count,
                        &mixes,
                        stop_a,
                        child_a,
                    );
                });
        }

        self.clock_anchor = Instant::now();
        self.clock_pos = start_secs;
        self.session = Some(SessionHandles {
            stop,
            video_child,
            audio_child,
            has_audio: spawn_audio,
        });
    }
}

impl Drop for EmbeddedPlayer {
    fn drop(&mut self) {
        self.stop_session();
    }
}

fn build_video_filter(src_w: u32, src_h: u32, w: u32, h: u32, preview_fps: u32, speed: f64, continuous: bool) -> Option<String> {
    let mut parts = Vec::new();
    if continuous {
        if (speed - 1.0).abs() > 0.01 {
            parts.push(format!("setpts=PTS/{speed:.3}"));
        }
        parts.push(format!("fps={preview_fps}"));
    }
    if w != src_w || h != src_h {
        parts.push(format!("scale={w}:{h}:flags=fast_bilinear"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(","))
    }
}

#[allow(clippy::too_many_arguments)]
fn run_video_pipe(
    path: &Path,
    start_secs: f64,
    src_w: u32,
    src_h: u32,
    w: u32,
    h: u32,
    preview_fps: u32,
    speed: f64,
    continuous: bool,
    my_gen: u64,
    current_gen: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    child_slot: Arc<Mutex<Option<Child>>>,
    slot: Arc<Mutex<Option<SharedFrame>>>,
    ctx_opt: Option<egui::Context>,
) {
    let ffmpeg = resolve_bundled_binary("ffmpeg");
    let mut cmd = Command::new(&ffmpeg);
    configure_background_command(&mut cmd);

    cmd.args([
        "-hide_banner",
        "-v",
        "error",
        "-threads",
        "2",
        "-ss",
        &format!("{start_secs:.3}"),
        "-i",
    ])
    .arg(path)
    .args(["-an"]);

    if let Some(vf) = build_video_filter(src_w, src_h, w, h, preview_fps, speed, continuous) {
        cmd.args(["-vf", &vf]);
    }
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
        kill_child(&mut child);
        return;
    };
    if let Ok(mut guard) = child_slot.lock() {
        *guard = Some(child);
    } else {
        kill_child(&mut child);
        return;
    }

    let pixel_count = (w as usize) * (h as usize);
    let frame_bytes = pixel_count * 4;
    let mut raw_buf = vec![0u8; frame_bytes];
    let mut pixel_buf: Vec<egui::Color32> = Vec::with_capacity(pixel_count);
    let frame_interval = Duration::from_secs_f64(1.0 / preview_fps.max(1) as f64);
    let start_wall = Instant::now();
    let mut frame_idx: u64 = 0;
    let mut seq: u64 = 0;

    while !stop.load(Ordering::Acquire) && current_gen.load(Ordering::Acquire) == my_gen {
        if stdout.read_exact(&mut raw_buf).is_err() {
            break;
        }
        if stop.load(Ordering::Acquire) || current_gen.load(Ordering::Acquire) != my_gen {
            break;
        }
        frame_idx += 1;
        seq += 1;

        pixel_buf.clear();
        for px in raw_buf.chunks_exact(4) {
            pixel_buf.push(egui::Color32::from_rgb(px[0], px[1], px[2]));
        }

        if let Ok(mut guard) = slot.lock() {
            if current_gen.load(Ordering::Acquire) != my_gen {
                break;
            }
            let next_pixels = match guard.take() {
                Some(old) if old.pixels.capacity() >= pixel_count => old.pixels,
                _ => Vec::with_capacity(pixel_count),
            };
            let ready = std::mem::replace(&mut pixel_buf, next_pixels);
            *guard = Some(SharedFrame {
                width: w as usize,
                height: h as usize,
                pixels: ready,
                gen: my_gen,
                seq,
            });
        }

        if let Some(ref ctx) = ctx_opt {
            ctx.request_repaint();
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

    drop(stdout);
    if let Ok(mut guard) = child_slot.lock() {
        if let Some(mut c) = guard.take() {
            kill_child(&mut c);
        }
    }
}

fn kill_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn run_audio_pipe(
    path: &Path,
    start_secs: f64,
    speed: f64,
    live_volume_bits: Arc<AtomicU32>,
    live_muted: Arc<AtomicBool>,
    audio_count: usize,
    mixes: &[AudioChannelMix],
    stop: Arc<AtomicBool>,
    child_slot: Arc<Mutex<Option<Child>>>,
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
    let filter = if (speed - 1.0).abs() > 0.01 {
        format!("{base_filter};[aout]atempo={:.2}[final]", speed.clamp(0.5, 2.0))
    } else {
        format!("{base_filter};[aout]anull[final]")
    };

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
    if let Ok(mut guard) = child_slot.lock() {
        *guard = Some(child);
    } else {
        kill_child(&mut child);
        return;
    }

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
            drop(stdout);
            if let Ok(mut guard) = child_slot.lock() {
                if let Some(mut c) = guard.take() {
                    kill_child(&mut c);
                }
            }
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
            let sample_bytes = filled & !3; // 16-bit stereo frame hizalaması
            if sample_bytes == 0 || stop.load(Ordering::Acquire) {
                break;
            }

            // Canlı ses seviyesi ve susturma doğrudan PCM tamponunda uygulanır (FFmpeg yeniden başlatılmaz).
            let muted = live_muted.load(Ordering::Acquire);
            let vol = f32::from_bits(live_volume_bits.load(Ordering::Acquire)).clamp(0.0, 1.0);
            let pcm = &mut buffers[idx][..sample_bytes];
            if muted || vol <= 0.001 {
                pcm.fill(0);
            } else if (vol - 1.0).abs() > 0.005 {
                for s in pcm.chunks_exact_mut(2) {
                    let v = i16::from_le_bytes([s[0], s[1]]);
                    let scaled = (v as f32 * vol).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                    s.copy_from_slice(&scaled.to_le_bytes());
                }
            }

            headers[idx] = std::mem::zeroed();
            headers[idx].lpData = buffers[idx].as_mut_ptr();
            headers[idx].dwBufferLength = sample_bytes as u32;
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

    drop(stdout);
    if let Ok(mut guard) = child_slot.lock() {
        if let Some(mut c) = guard.take() {
            kill_child(&mut c);
        }
    }
}

#[cfg(not(windows))]
#[allow(clippy::too_many_arguments)]
fn run_audio_pipe(
    _path: &Path,
    _start_secs: f64,
    _speed: f64,
    _live_volume_bits: Arc<AtomicU32>,
    _live_muted: Arc<AtomicBool>,
    _audio_count: usize,
    _mixes: &[AudioChannelMix],
    _stop: Arc<AtomicBool>,
    _child_slot: Arc<Mutex<Option<Child>>>,
) {
}
