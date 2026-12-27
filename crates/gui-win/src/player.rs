use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use rustrec_core::{configure_background_command, resolve_bundled_binary};
use rustrec_media::{AudioChannelMix, AudioMuteRange};

const MIN_PREVIEW_W: u32 = 640;
const MIN_PREVIEW_H: u32 = 360;
const MAX_PREVIEW_W: u32 = 1920;
const MAX_PREVIEW_H: u32 = 1080;
const MAX_PREVIEW_FPS: u32 = 60;
const SCRUB_THROTTLE: Duration = Duration::from_millis(75);
const VIEWPORT_RESIZE_THROTTLE: Duration = Duration::from_millis(250);
const AUDIO_SR: u32 = 48_000;
const AUDIO_CHANNELS: u32 = 2;
const FIRST_FRAME_AUDIO_WAIT_MAX: Duration = Duration::from_millis(350);

// Doğrudan raw RGBA -> Color32 okumanın bellek düzeni güvenliği.
const _: () = assert!(std::mem::size_of::<egui::Color32>() == 4);
const _: () = assert!(std::mem::align_of::<egui::Color32>() == 1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoDecodeBackend {
    D3d11va,
    Dxva2,
    Cpu,
}

impl VideoDecodeBackend {
    fn to_cache_code(self) -> u8 {
        match self {
            Self::D3d11va => 1,
            Self::Dxva2 => 2,
            Self::Cpu => 3,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::D3d11va => "GPU (D3D11)",
            Self::Dxva2 => "GPU (DXVA2)",
            Self::Cpu => "CPU",
        }
    }
}

/// `0`: otomatik, `1`: D3D11VA, `2`: DXVA2, `3`: CPU
static CACHED_DECODE_BACKEND: AtomicU8 = AtomicU8::new(0);

#[cfg(windows)]
fn decode_backend_chain() -> &'static [VideoDecodeBackend] {
    match CACHED_DECODE_BACKEND.load(Ordering::Acquire) {
        2 => &[VideoDecodeBackend::Dxva2, VideoDecodeBackend::Cpu],
        3 => &[VideoDecodeBackend::Cpu],
        _ => &[
            VideoDecodeBackend::D3d11va,
            VideoDecodeBackend::Dxva2,
            VideoDecodeBackend::Cpu,
        ],
    }
}

#[cfg(not(windows))]
fn decode_backend_chain() -> &'static [VideoDecodeBackend] {
    &[VideoDecodeBackend::Cpu]
}

fn apply_decode_backend_args(cmd: &mut Command, backend: VideoDecodeBackend) {
    match backend {
        VideoDecodeBackend::D3d11va => {
            cmd.args(["-hwaccel", "d3d11va", "-threads", "2"]);
        }
        VideoDecodeBackend::Dxva2 => {
            cmd.args(["-hwaccel", "dxva2", "-threads", "2"]);
        }
        VideoDecodeBackend::Cpu => {
            cmd.args(["-threads", "4"]);
        }
    }
}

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
    first_frame_ready: Arc<AtomicBool>,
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

/// Saf Rust + GPU destekli `ffmpeg.exe` + Windows `waveOut` gömülü video oynatıcı.
/// 1080p/60fps'e kadar donanım hızlandırmalı çözme (D3D11VA -> DXVA2 -> CPU yedeği).
/// Harici `libmpv` / `libvlc` / GTK DLL'lerine sıfır bağımlılık.
pub struct EmbeddedPlayer {
    path: PathBuf,
    src_w: u32,
    src_h: u32,
    src_fps: f64,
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
    mute_ranges: Vec<AudioMuteRange>,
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
        let safe_src_fps = if src_fps.is_finite() && src_fps > 1.0 {
            src_fps.clamp(15.0, 120.0)
        } else {
            MAX_PREVIEW_FPS as f64
        };
        let preview_fps = safe_src_fps.clamp(24.0, MAX_PREVIEW_FPS as f64).round() as u32;
        let initial_vol: f32 = 0.8;
        let mut player = Self {
            path,
            src_w: src_w.max(2),
            src_h: src_h.max(2),
            src_fps: safe_src_fps,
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
            mute_ranges: Vec::new(),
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

    pub fn active_decode_label(&self) -> &'static str {
        match CACHED_DECODE_BACKEND.load(Ordering::Acquire) {
            1 => VideoDecodeBackend::D3d11va.label(),
            2 => VideoDecodeBackend::Dxva2.label(),
            3 => VideoDecodeBackend::Cpu.label(),
            _ => "Otomatik",
        }
    }

    pub fn preview_dimensions(&self) -> (u32, u32, u32) {
        (self.width, self.height, self.preview_fps)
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

    /// Önizleme çözünürlüğünü görünüm alanına göre `640x360..=1920x1080` aralığında günceller.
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

    pub fn set_mute_ranges(&mut self, mute_ranges: Vec<AudioMuteRange>) {
        if self.mute_ranges == mute_ranges {
            return;
        }
        self.mute_ranges = mute_ranges;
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
        let step = 1.0 / self.src_fps.clamp(15.0, 120.0);
        let delta = if forward { step } else { -step };
        self.seek(self.position + delta, true);
    }

    pub fn tick(&mut self, ctx: &egui::Context) -> Option<&egui::TextureHandle> {
        if self.egui_ctx.is_none() {
            self.egui_ctx = Some(ctx.clone());
        }

        if !self.paused {
            let waiting_first_frame = self
                .session
                .as_ref()
                .is_some_and(|s| !s.first_frame_ready.load(Ordering::Acquire));
            if waiting_first_frame {
                // İlk kare ekrana düşene kadar oynatma imlecini sabit tut.
                self.clock_anchor = Instant::now();
                self.clock_pos = self.position;
                ctx.request_repaint_after(Duration::from_millis(16));
            } else {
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
                    let wait_ms = (1000 / self.preview_fps.max(1)).clamp(8, 33);
                    ctx.request_repaint_after(Duration::from_millis(u64::from(wait_ms)));
                }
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
            // Sıfır kopya: decode iş parçacığında doğrudan RGBA olarak doldurulmuş `Vec<Color32>` GPU'ya aktarılır.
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
        let first_frame_ready = Arc::new(AtomicBool::new(false));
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
        let first_v = Arc::clone(&first_frame_ready);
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
                    first_v,
                    child_v,
                    slot,
                    ctx_v,
                );
            });

        let spawn_audio = with_audio
            && play_continuous
            && !self.muted
            && self.volume > 0.005
            && self.audio_stream_count > 0;
        if spawn_audio {
            let path_a = self.path.clone();
            let stop_a = Arc::clone(&stop);
            let first_a = Arc::clone(&first_frame_ready);
            let mixes = self.mixes.clone();
            let mute_ranges = self.mute_ranges.clone();
            let duration = self.duration;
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
                        duration,
                        speed,
                        live_vol,
                        live_muted,
                        count,
                        &mixes,
                        &mute_ranges,
                        stop_a,
                        first_a,
                        child_a,
                    );
                });
        }

        self.clock_anchor = Instant::now();
        self.clock_pos = start_secs;
        self.session = Some(SessionHandles {
            stop,
            first_frame_ready,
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

fn build_video_filter(
    src_w: u32,
    src_h: u32,
    w: u32,
    h: u32,
    preview_fps: u32,
    speed: f64,
    continuous: bool,
) -> Option<String> {
    let mut parts = Vec::new();
    if continuous {
        if (speed - 1.0).abs() > 0.01 {
            parts.push(format!("setpts=PTS/{speed:.3}"));
        }
        parts.push(format!("fps={preview_fps}"));
    }
    if w != src_w || h != src_h {
        parts.push(format!("scale={w}:{h}:flags=bilinear"));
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
    first_frame_ready: Arc<AtomicBool>,
    child_slot: Arc<Mutex<Option<Child>>>,
    slot: Arc<Mutex<Option<SharedFrame>>>,
    ctx_opt: Option<egui::Context>,
) {
    let ffmpeg = resolve_bundled_binary("ffmpeg");
    let vf = build_video_filter(src_w, src_h, w, h, preview_fps, speed, continuous);
    let pixel_count = (w as usize) * (h as usize);
    let frame_bytes = pixel_count * 4;
    let mut pixel_buf: Vec<egui::Color32> = vec![egui::Color32::BLACK; pixel_count];
    let frame_interval = Duration::from_secs_f64(1.0 / preview_fps.max(1) as f64);

    for &backend in decode_backend_chain() {
        if stop.load(Ordering::Acquire) || current_gen.load(Ordering::Acquire) != my_gen {
            break;
        }

        let mut cmd = Command::new(&ffmpeg);
        configure_background_command(&mut cmd);
        cmd.args(["-hide_banner", "-v", "error", "-fflags", "nobuffer"]);
        apply_decode_backend_args(&mut cmd, backend);
        cmd.args(["-ss", &format!("{start_secs:.3}"), "-i"])
            .arg(path)
            .args(["-an"]);

        if let Some(ref filter) = vf {
            cmd.args(["-vf", filter]);
        }
        if !continuous {
            cmd.args(["-frames:v", "1"]);
        }
        cmd.args(["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let Ok(mut child) = cmd.spawn() else {
            continue;
        };
        let Some(mut stdout) = child.stdout.take() else {
            kill_child(&mut child);
            continue;
        };
        if let Ok(mut guard) = child_slot.lock() {
            *guard = Some(child);
        } else {
            kill_child(&mut child);
            return;
        }

        let mut got_any_frame = false;
        let mut start_wall = Instant::now();
        let mut paced_frames: u32 = 0;
        let mut seq: u64 = 0;

        while !stop.load(Ordering::Acquire) && current_gen.load(Ordering::Acquire) == my_gen {
            if pixel_buf.len() != pixel_count {
                pixel_buf.resize(pixel_count, egui::Color32::BLACK);
            }
            let raw_slice: &mut [u8] = unsafe {
                std::slice::from_raw_parts_mut(pixel_buf.as_mut_ptr().cast::<u8>(), frame_bytes)
            };
            if stdout.read_exact(raw_slice).is_err() {
                break;
            }
            if stop.load(Ordering::Acquire) || current_gen.load(Ordering::Acquire) != my_gen {
                break;
            }

            if !got_any_frame {
                got_any_frame = true;
                CACHED_DECODE_BACKEND.store(backend.to_cache_code(), Ordering::Release);
                // İlk kare geldiğinde duvar saatini sıfırla ki FFmpeg başlatma gecikmesi akışı kaydırmasın.
                start_wall = Instant::now();
                paced_frames = 0;
                first_frame_ready.store(true, Ordering::Release);
            } else {
                paced_frames = paced_frames.saturating_add(1);
            }
            seq += 1;

            if let Ok(mut guard) = slot.lock() {
                if current_gen.load(Ordering::Acquire) != my_gen {
                    break;
                }
                let mut next_pixels = match guard.take() {
                    Some(old) if old.pixels.capacity() >= pixel_count => old.pixels,
                    _ => Vec::with_capacity(pixel_count),
                };
                next_pixels.resize(pixel_count, egui::Color32::BLACK);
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
            let target_wall = start_wall + frame_interval * paced_frames;
            let now = Instant::now();
            if target_wall > now {
                let sleep = (target_wall - now).min(Duration::from_millis(50));
                thread::sleep(sleep);
            } else if now.duration_since(target_wall) > Duration::from_millis(120) {
                // Decode takılması sonrası hızlı sarma sıçramasını önle.
                start_wall = now;
                paced_frames = 0;
            }
        }

        drop(stdout);
        if let Ok(mut guard) = child_slot.lock() {
            if let Some(mut c) = guard.take() {
                kill_child(&mut c);
            }
        }

        if got_any_frame {
            break;
        }
    }
}

fn kill_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn build_preview_audio_filter(
    audio_count: usize,
    mixes: &[AudioChannelMix],
    mute_ranges: &[AudioMuteRange],
    start_secs: f64,
    duration: f64,
    speed: f64,
) -> Option<String> {
    if audio_count == 0 {
        return None;
    }
    let active: Vec<(usize, f64)> = if mixes.is_empty() {
        (0..audio_count).map(|i| (i, 1.0)).collect()
    } else {
        let mut seen = HashSet::new();
        mixes
            .iter()
            .filter(|m| {
                m.stream_index < audio_count
                    && !m.muted
                    && m.volume.is_finite()
                    && m.volume > 0.001
                    && seen.insert(m.stream_index)
            })
            .map(|m| (m.stream_index, m.volume.clamp(0.0, 2.0)))
            .collect()
    };
    if active.is_empty() {
        return None;
    }

    let win_start = if start_secs.is_finite() {
        start_secs.max(0.0)
    } else {
        0.0
    };
    let win_end = if duration.is_finite() && duration > win_start {
        duration
    } else {
        f64::INFINITY
    };

    let format_stream = |idx: usize, vol: f64| -> String {
        let mut ranges: Vec<(f64, f64)> = mute_ranges
            .iter()
            .filter(|m| m.stream_index == idx && m.start_secs.is_finite() && m.end_secs.is_finite())
            .map(|m| (m.start_secs.clamp(win_start, win_end), m.end_secs.clamp(win_start, win_end)))
            .filter(|&(s, e)| e - s > 0.001)
            .collect();
        ranges.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        let mut merged: Vec<(f64, f64)> = Vec::with_capacity(ranges.len());
        for (s, e) in ranges {
            if let Some(last) = merged.last_mut() {
                if s <= last.1 + 1e-6 {
                    if e > last.1 {
                        last.1 = e;
                    }
                    continue;
                }
            }
            merged.push((s, e));
        }

        let mut filters: Vec<String> = merged
            .into_iter()
            .map(|(s, e)| {
                let rs = (s - win_start).max(0.0);
                let re = (e - win_start).max(0.0);
                format!("volume=enable='between(t,{rs:.3},{re:.3})':volume=0")
            })
            .collect();
        filters.push(format!("volume={vol:.2}"));
        format!("[0:a:{idx}]{}", filters.join(","))
    };

    let base_filter = if active.len() == 1 {
        let (idx, vol) = active[0];
        format!("{}[aout]", format_stream(idx, vol))
    } else {
        let mut parts = Vec::with_capacity(active.len());
        let mut labels = String::new();
        for (pos, &(idx, vol)) in active.iter().enumerate() {
            parts.push(format!("{}[a{pos}]", format_stream(idx, vol)));
            labels.push_str(&format!("[a{pos}]"));
        }
        format!(
            "{};{labels}amix=inputs={}:duration=longest:normalize=0[aout]",
            parts.join(";"),
            active.len()
        )
    };

    if (speed - 1.0).abs() > 0.01 {
        Some(format!(
            "{base_filter};[aout]atempo={:.2}[final]",
            speed.clamp(0.5, 2.0)
        ))
    } else {
        Some(format!("{base_filter};[aout]anull[final]"))
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn run_audio_pipe(
    path: &Path,
    start_secs: f64,
    duration: f64,
    speed: f64,
    live_volume_bits: Arc<AtomicU32>,
    live_muted: Arc<AtomicBool>,
    audio_count: usize,
    mixes: &[AudioChannelMix],
    mute_ranges: &[AudioMuteRange],
    stop: Arc<AtomicBool>,
    first_frame_ready: Arc<AtomicBool>,
    child_slot: Arc<Mutex<Option<Child>>>,
) {
    use windows_sys::Win32::Media::Audio::{
        waveOutClose, waveOutOpen, waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader,
        waveOutWrite, HWAVEOUT, WAVEFORMATEX, WAVEHDR, WAVE_FORMAT_PCM,
    };

    if audio_count == 0 {
        return;
    }

    let Some(filter) =
        build_preview_audio_filter(audio_count, mixes, mute_ranges, start_secs, duration, speed)
    else {
        return;
    };

    let ffmpeg = resolve_bundled_binary("ffmpeg");
    let mut cmd = Command::new(&ffmpeg);
    configure_background_command(&mut cmd);
    cmd.args([
        "-hide_banner",
        "-v",
        "error",
        "-fflags",
        "nobuffer",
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
        let mut synced_first_frame = false;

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

            // İlk video karesi hazır olana kadar kısa süre bekleyerek ses/görüntü hizasını sıkı tut.
            if !synced_first_frame {
                let wait_deadline = Instant::now() + FIRST_FRAME_AUDIO_WAIT_MAX;
                while !first_frame_ready.load(Ordering::Acquire)
                    && !stop.load(Ordering::Acquire)
                    && Instant::now() < wait_deadline
                {
                    thread::sleep(Duration::from_millis(5));
                }
                if stop.load(Ordering::Acquire) {
                    break;
                }
                synced_first_frame = true;
            }

            // Canlı ses seviyesi ve susturma doğrudan PCM alanında uygulanır (FFmpeg yeniden başlatılmaz).
            let muted = live_muted.load(Ordering::Acquire);
            let vol = f32::from_bits(live_volume_bits.load(Ordering::Acquire)).clamp(0.0, 1.0);
            let pcm = &mut buffers[idx][..sample_bytes];
            if muted || vol <= 0.001 {
                pcm.fill(0);
            } else if (vol - 1.0).abs() > 0.005 {
                for s in pcm.chunks_exact_mut(2) {
                    let v = i16::from_le_bytes([s[0], s[1]]);
                    let scaled = (v as f32 * vol)
                        .round()
                        .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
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
    _duration: f64,
    _speed: f64,
    _live_volume_bits: Arc<AtomicU32>,
    _live_muted: Arc<AtomicBool>,
    _audio_count: usize,
    _mixes: &[AudioChannelMix],
    _mute_ranges: &[AudioMuteRange],
    _stop: Arc<AtomicBool>,
    _first_frame_ready: Arc<AtomicBool>,
    _child_slot: Arc<Mutex<Option<Child>>>,
) {
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_preview_size_caps_at_1080p_and_preserves_aspect() {
        assert_eq!(compute_preview_size(3840, 2160, 1920, 1080), (1920, 1080));
        assert_eq!(compute_preview_size(1920, 1080, 1920, 1080), (1920, 1080));
        assert_eq!(compute_preview_size(1280, 720, 1920, 1080), (1280, 720));
        assert_eq!(compute_preview_size(2560, 1440, 1280, 720), (1280, 720));
    }

    #[test]
    fn build_video_filter_omits_scale_on_native_and_uses_bilinear_when_scaling() {
        assert_eq!(
            build_video_filter(1920, 1080, 1920, 1080, 60, 1.0, true).as_deref(),
            Some("fps=60")
        );
        assert_eq!(
            build_video_filter(3840, 2160, 1920, 1080, 60, 1.5, true).as_deref(),
            Some("setpts=PTS/1.500,fps=60,scale=1920:1080:flags=bilinear")
        );
        assert!(build_video_filter(1920, 1080, 1920, 1080, 60, 1.0, false).is_none());
    }

    #[test]
    fn decode_backend_labels_are_readable() {
        assert_eq!(VideoDecodeBackend::D3d11va.label(), "GPU (D3D11)");
        assert_eq!(VideoDecodeBackend::Dxva2.label(), "GPU (DXVA2)");
        assert_eq!(VideoDecodeBackend::Cpu.label(), "CPU");
    }

    #[test]
    fn preview_audio_filter_shifts_regional_mutes_by_start_secs() {
        let mixes = vec![
            AudioChannelMix {
                stream_index: 0,
                volume: 1.0,
                muted: false,
            },
            AudioChannelMix {
                stream_index: 1,
                volume: 0.8,
                muted: false,
            },
        ];
        let mutes = vec![
            AudioMuteRange {
                stream_index: 1,
                start_secs: 2.0,
                end_secs: 4.0,
            },
            AudioMuteRange {
                stream_index: 1,
                start_secs: 10.0,
                end_secs: 14.0,
            },
        ];
        let f = build_preview_audio_filter(2, &mixes, &mutes, 3.0, 20.0, 1.0)
            .unwrap_or_default();
        assert!(f.contains("[0:a:0]volume=1.00[a0]"));
        assert!(f.contains("volume=enable='between(t,0.000,1.000)':volume=0"));
        assert!(f.contains("volume=enable='between(t,7.000,11.000)':volume=0"));
        assert!(f.contains("volume=0.80[a1]"));
        assert!(f.contains("amix=inputs=2:duration=longest:normalize=0[aout]"));
    }
}
