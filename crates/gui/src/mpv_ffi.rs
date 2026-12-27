use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_double, c_int, c_void, CStr, CString};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rustrec_media::AudioChannelMix;

#[repr(C)]
struct MpvHandle {
    _private: [u8; 0],
}

#[repr(C)]
struct MpvRenderContext {
    _private: [u8; 0],
}

#[repr(C)]
struct MpvRenderParam {
    param_type: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct MpvOpenGlInitParams {
    get_proc_address: Option<unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void>,
    get_proc_address_ctx: *mut c_void,
}

#[repr(C)]
struct MpvOpenGlFbo {
    fbo: c_int,
    w: c_int,
    h: c_int,
    internal_format: c_int,
}

#[repr(C)]
struct MpvEventProperty {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct MpvEvent {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

const MPV_FORMAT_STRING: c_int = 1;
const MPV_FORMAT_FLAG: c_int = 3;
const MPV_FORMAT_DOUBLE: c_int = 5;

const MPV_EVENT_NONE: c_int = 0;
const MPV_EVENT_PROPERTY_CHANGE: c_int = 22;

const MPV_RENDER_PARAM_INVALID: c_int = 0;
const MPV_RENDER_PARAM_API_TYPE: c_int = 1;
const MPV_RENDER_PARAM_OPENGL_INIT_PARAMS: c_int = 2;
const MPV_RENDER_PARAM_OPENGL_FBO: c_int = 3;
const MPV_RENDER_PARAM_FLIP_Y: c_int = 4;
const MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;

const MPV_RENDER_UPDATE_FRAME: u64 = 1;

const OBS_TIME_POS: u64 = 1;
const OBS_DURATION: u64 = 2;
const OBS_PAUSE: u64 = 3;

const GL_FRAMEBUFFER_BINDING: u32 = 0x8CA6;

extern "C" {
    fn mpv_create() -> *mut MpvHandle;
    fn mpv_initialize(ctx: *mut MpvHandle) -> c_int;
    fn mpv_terminate_destroy(ctx: *mut MpvHandle);
    fn mpv_set_option_string(ctx: *mut MpvHandle, name: *const c_char, data: *const c_char)
        -> c_int;
    fn mpv_set_property_async(
        ctx: *mut MpvHandle,
        reply_userdata: u64,
        name: *const c_char,
        format: c_int,
        data: *mut c_void,
    ) -> c_int;
    fn mpv_command_async(
        ctx: *mut MpvHandle,
        reply_userdata: u64,
        args: *const *const c_char,
    ) -> c_int;
    fn mpv_observe_property(
        mpv: *mut MpvHandle,
        reply_userdata: u64,
        name: *const c_char,
        format: c_int,
    ) -> c_int;
    fn mpv_wait_event(ctx: *mut MpvHandle, timeout: c_double) -> *const MpvEvent;

    fn mpv_render_context_create(
        res: *mut *mut MpvRenderContext,
        mpv: *mut MpvHandle,
        params: *mut MpvRenderParam,
    ) -> c_int;
    fn mpv_render_context_set_update_callback(
        ctx: *mut MpvRenderContext,
        callback: Option<unsafe extern "C" fn(*mut c_void)>,
        callback_ctx: *mut c_void,
    );
    fn mpv_render_context_update(ctx: *mut MpvRenderContext) -> u64;
    fn mpv_render_context_render(ctx: *mut MpvRenderContext, params: *mut MpvRenderParam) -> c_int;
    fn mpv_render_context_report_swap(ctx: *mut MpvRenderContext);
    fn mpv_render_context_free(ctx: *mut MpvRenderContext);

    fn eglGetProcAddress(procname: *const c_char) -> *mut c_void;
    fn glXGetProcAddress(procname: *const u8) -> *mut c_void;
    fn glGetIntegerv(pname: u32, data: *mut c_int);
}

unsafe extern "C" fn get_proc_address(_ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    let egl = eglGetProcAddress(name);
    if !egl.is_null() {
        return egl;
    }
    let glx = glXGetProcAddress(name.cast::<u8>());
    if !glx.is_null() {
        return glx;
    }
    libc::dlsym(libc::RTLD_DEFAULT, name)
}

struct RenderWake {
    queued: AtomicBool,
    wake_fn: Box<dyn Fn() + Send + Sync>,
}

unsafe extern "C" fn mpv_update_callback(ctx: *mut c_void) {
    if !ctx.is_null() {
        let wake = &*(ctx.cast::<RenderWake>());
        if !wake.queued.swap(true, Ordering::AcqRel) {
            (wake.wake_fn)();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AudioMixerSpec {
    pub lavfi_complex: String,
    pub aid: String,
}

pub(crate) fn build_audio_mixer_spec(mixes: &[AudioChannelMix]) -> AudioMixerSpec {
    let active: Vec<(usize, f64)> = mixes
        .iter()
        .filter_map(|m| {
            if m.muted || !m.volume.is_finite() {
                return None;
            }
            let vol = m.volume.clamp(0.0, 2.0);
            if vol <= 0.001 {
                return None;
            }
            Some((m.stream_index + 1, vol))
        })
        .collect();

    if active.is_empty() {
        return AudioMixerSpec {
            lavfi_complex: String::new(),
            aid: "no".to_string(),
        };
    }

    if active.len() == 1 {
        let (aid, vol) = active[0];
        if (vol - 1.0).abs() < 0.005 {
            return AudioMixerSpec {
                lavfi_complex: String::new(),
                aid: aid.to_string(),
            };
        }
        return AudioMixerSpec {
            lavfi_complex: format!("[aid{aid}]volume={vol:.2}[ao]"),
            aid: "auto".to_string(),
        };
    }

    let all_unity = active.iter().all(|(_, v)| (*v - 1.0).abs() < 0.005);
    let filter = if all_unity {
        let inputs: String = active.iter().map(|(aid, _)| format!("[aid{aid}]")).collect();
        format!(
            "{inputs}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0[ao]",
            active.len()
        )
    } else {
        let mut parts = Vec::with_capacity(active.len());
        let mut labels = String::with_capacity(active.len() * 4);
        for (pos, (aid, vol)) in active.iter().enumerate() {
            parts.push(format!("[aid{aid}]volume={vol:.2}[a{pos}]"));
            labels.push_str(&format!("[a{pos}]"));
        }
        format!(
            "{};{labels}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0[ao]",
            parts.join(";"),
            active.len()
        )
    };

    AudioMixerSpec {
        lavfi_complex: filter,
        aid: "auto".to_string(),
    }
}

pub struct MpvPlayer {
    handle: *mut MpvHandle,
    render_ctx: *mut MpvRenderContext,
    render_wake: Option<Arc<RenderWake>>,
    last_mixer: RefCell<Option<AudioMixerSpec>>,
    cached_time_pos: Cell<f64>,
    cached_duration: Cell<f64>,
    cached_paused: Cell<bool>,
}

pub(crate) const TRIM_BOUND_EPSILON: f64 = 0.05;

pub(crate) fn should_restart_from_beginning(position: f64, duration: f64) -> bool {
    duration.is_finite()
        && position.is_finite()
        && duration > 0.2
        && position >= duration - 0.15
}

/// Duraklatılmışken oynatma başlatıldığında kırpma başlangıcına atlanıp atlanmayacağını döndürür.
pub(crate) fn play_start_seek_target(
    position: f64,
    trim_start: f64,
    trim_end: f64,
) -> Option<f64> {
    if !position.is_finite() || !trim_start.is_finite() || !trim_end.is_finite() {
        return None;
    }
    if trim_end <= trim_start {
        return None;
    }
    if position < trim_start - TRIM_BOUND_EPSILON || position >= trim_end - TRIM_BOUND_EPSILON {
        Some(trim_start.max(0.0))
    } else {
        None
    }
}

/// Oynatma sürerken konum kırpma bitişine ulaştıysa (veya geçtiyse) duraklatma gerektiğini belirtir.
/// Başa sarma yapılmaz (A-B döngü yok).
pub(crate) fn should_pause_at_trim_end(position: f64, paused: bool, trim_end: f64) -> bool {
    !paused
        && position.is_finite()
        && trim_end.is_finite()
        && trim_end > 0.0
        && position >= trim_end
}

impl MpvPlayer {
    pub fn new() -> Result<Self, String> {
        // KRİTİK: Türkçe vb. yerel ayarlarda virgül ondalık ayracı libmpv init'ini bozar.
        unsafe {
            libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr());
        }

        let handle = unsafe { mpv_create() };
        if handle.is_null() {
            return Err("libmpv örneği oluşturulamadı".to_string());
        }

        let player = Self {
            handle,
            render_ctx: ptr::null_mut(),
            render_wake: None,
            last_mixer: RefCell::new(None),
            cached_time_pos: Cell::new(0.0),
            cached_duration: Cell::new(0.0),
            cached_paused: Cell::new(false),
        };

        for (k, v) in [
            ("vo", "libmpv"),
            ("hwdec", "auto-copy"),
            ("video-timing-offset", "0"),
            ("hr-seek", "yes"),
            ("keep-open", "yes"),
            ("osc", "no"),
            ("osd-level", "0"),
            ("terminal", "no"),
            ("input-default-bindings", "no"),
            ("input-vo-keyboard", "no"),
        ] {
            player.set_option_string(k, v);
        }

        let rc = unsafe { mpv_initialize(player.handle) };
        if rc < 0 {
            return Err(format!("mpv_initialize başarısız oldu (kod: {rc})"));
        }

        unsafe {
            mpv_observe_property(
                player.handle,
                OBS_TIME_POS,
                c"time-pos".as_ptr(),
                MPV_FORMAT_DOUBLE,
            );
            mpv_observe_property(
                player.handle,
                OBS_DURATION,
                c"duration".as_ptr(),
                MPV_FORMAT_DOUBLE,
            );
            mpv_observe_property(
                player.handle,
                OBS_PAUSE,
                c"pause".as_ptr(),
                MPV_FORMAT_FLAG,
            );
        }

        Ok(player)
    }

    pub fn init_gl(&mut self, on_wake: impl Fn() + Send + Sync + 'static) -> Result<(), String> {
        if !self.render_ctx.is_null() {
            return Ok(());
        }

        let api_type = c"opengl";
        let mut init_params = MpvOpenGlInitParams {
            get_proc_address: Some(get_proc_address),
            get_proc_address_ctx: ptr::null_mut(),
        };

        let mut params = [
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_API_TYPE,
                data: api_type.as_ptr() as *mut c_void,
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_OPENGL_INIT_PARAMS,
                data: (&raw mut init_params).cast::<c_void>(),
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_INVALID,
                data: ptr::null_mut(),
            },
        ];

        let mut ctx: *mut MpvRenderContext = ptr::null_mut();
        let rc = unsafe { mpv_render_context_create(&raw mut ctx, self.handle, params.as_mut_ptr()) };
        if rc < 0 || ctx.is_null() {
            return Err(format!(
                "mpv OpenGL render context oluşturulamadı (kod: {rc})"
            ));
        }

        let wake = Arc::new(RenderWake {
            queued: AtomicBool::new(false),
            wake_fn: Box::new(on_wake),
        });
        let wake_ptr = Arc::as_ptr(&wake) as *mut c_void;

        self.render_ctx = ctx;
        self.render_wake = Some(wake);

        unsafe {
            mpv_render_context_set_update_callback(
                self.render_ctx,
                Some(mpv_update_callback),
                wake_ptr,
            );
        }

        Ok(())
    }

    /// Bekleyen libmpv olaylarını tüketerek önbellekli konum, süre ve duraklatma
    /// durumunu günceller (event kuyruğunun tıkanmasını ve render thread bloklamasını önler).
    pub fn drain_events(&self) {
        if self.handle.is_null() {
            return;
        }
        loop {
            let ev_ptr = unsafe { mpv_wait_event(self.handle, 0.0) };
            if ev_ptr.is_null() {
                break;
            }
            let ev = unsafe { &*ev_ptr };
            if ev.event_id == MPV_EVENT_NONE {
                break;
            }
            if ev.event_id == MPV_EVENT_PROPERTY_CHANGE && !ev.data.is_null() {
                let prop = unsafe { &*(ev.data.cast::<MpvEventProperty>()) };
                match (ev.reply_userdata, prop.format) {
                    (OBS_TIME_POS, MPV_FORMAT_DOUBLE) if !prop.data.is_null() => {
                        let v = unsafe { *(prop.data.cast::<c_double>()) };
                        if v.is_finite() && v >= 0.0 {
                            self.cached_time_pos.set(v);
                        }
                    }
                    (OBS_DURATION, MPV_FORMAT_DOUBLE) if !prop.data.is_null() => {
                        let v = unsafe { *(prop.data.cast::<c_double>()) };
                        if v.is_finite() && v >= 0.0 {
                            self.cached_duration.set(v);
                        }
                    }
                    (OBS_PAUSE, MPV_FORMAT_FLAG) if !prop.data.is_null() => {
                        let v = unsafe { *(prop.data.cast::<c_int>()) };
                        self.cached_paused.set(v != 0);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Ana iş parçacığında `update_needs_frame` öncesinde çağrılır; eşzamanlı yeni kare bildirimlerinin kaçırılmasını önler.
    pub fn ack_render_wake(&self) {
        if let Some(wake) = self.render_wake.as_ref() {
            wake.queued.store(false, Ordering::Release);
        }
    }

    /// libmpv'nin yeni bir video karesi çizmek isteyip istemediğini döndürür.
    /// Duraklatılmışken `false` dönerek gereksiz `queue_render` / GPU tüketimini önler.
    pub fn update_needs_frame(&self) -> bool {
        if self.render_ctx.is_null() {
            return false;
        }
        let flags = unsafe { mpv_render_context_update(self.render_ctx) };
        (flags & MPV_RENDER_UPDATE_FRAME) != 0
    }

    pub fn render_to_current_fbo(&self, width: i32, height: i32) {
        if self.render_ctx.is_null() || width <= 0 || height <= 0 {
            return;
        }

        let mut current_fbo: c_int = 0;
        unsafe {
            glGetIntegerv(GL_FRAMEBUFFER_BINDING, &raw mut current_fbo);
        }

        let mut fbo = MpvOpenGlFbo {
            fbo: current_fbo,
            w: width,
            h: height,
            internal_format: 0,
        };
        let mut flip_y: c_int = 1;
        let mut block_for_target: c_int = 0;

        let mut params = [
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_OPENGL_FBO,
                data: (&raw mut fbo).cast::<c_void>(),
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_FLIP_Y,
                data: (&raw mut flip_y).cast::<c_void>(),
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                data: (&raw mut block_for_target).cast::<c_void>(),
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_INVALID,
                data: ptr::null_mut(),
            },
        ];

        unsafe {
            mpv_render_context_render(self.render_ctx, params.as_mut_ptr());
            mpv_render_context_report_swap(self.render_ctx);
        }
    }

    pub fn shutdown_gl(&mut self) {
        if !self.render_ctx.is_null() {
            unsafe {
                // Önce callback'i kaldırıp libmpv render kilidiyle senkronize ol; ardından context ve wake nesnesini serbest bırak.
                mpv_render_context_set_update_callback(self.render_ctx, None, ptr::null_mut());
                mpv_render_context_free(self.render_ctx);
            }
            self.render_ctx = ptr::null_mut();
        }
        self.render_wake = None;
    }

    pub fn load_file(&self, path: &Path, initial_mixes: &[AudioChannelMix]) {
        let Ok(c_path) = CString::new(path.to_string_lossy().as_bytes()) else {
            return;
        };
        self.cached_time_pos.set(0.0);
        self.cached_paused.set(false);
        *self.last_mixer.borrow_mut() = None;
        self.set_audio_mixer(initial_mixes);

        let cmd = c"loadfile";
        let args = [cmd.as_ptr(), c_path.as_ptr(), ptr::null()];
        unsafe {
            mpv_command_async(self.handle, 0, args.as_ptr());
        }
    }

    pub fn set_pause(&self, paused: bool) {
        self.cached_paused.set(paused);
        let mut flag: c_int = i32::from(paused);
        self.set_property_async_raw(c"pause", MPV_FORMAT_FLAG, (&raw mut flag).cast::<c_void>());
    }

    pub fn is_paused(&self) -> bool {
        self.cached_paused.get()
    }

    pub fn toggle_pause_in_range(&self, trim_start: f64, trim_end: f64) -> bool {
        let next = !self.is_paused();
        if !next {
            if let Some(target) =
                play_start_seek_target(self.cached_time_pos.get(), trim_start, trim_end)
            {
                self.seek_absolute(target);
            } else if should_restart_from_beginning(
                self.cached_time_pos.get(),
                self.cached_duration.get(),
            ) {
                let start = if trim_start.is_finite() {
                    trim_start.max(0.0)
                } else {
                    0.0
                };
                self.seek_absolute(start);
            }
        }
        self.set_pause(next);
        next
    }

    /// Zaman çizelgesi sürüklerken akıcı önizleme için anahtar kareye hızlı atlama.
    pub fn seek_fast(&self, secs: f64) {
        if !secs.is_finite() {
            return;
        }
        let clamped = secs.max(0.0);
        self.cached_time_pos.set(clamped);
        let val = format!("{clamped:.3}");
        let Ok(c_val) = CString::new(val) else {
            return;
        };
        let args = [
            c"seek".as_ptr(),
            c_val.as_ptr(),
            c"absolute+keyframes".as_ptr(),
            ptr::null(),
        ];
        unsafe {
            mpv_command_async(self.handle, 0, args.as_ptr());
        }
    }

    pub fn seek_absolute(&self, secs: f64) {
        if !secs.is_finite() {
            return;
        }
        let clamped = secs.max(0.0);
        self.cached_time_pos.set(clamped);
        let val = format!("{clamped:.3}");
        let Ok(c_val) = CString::new(val) else {
            return;
        };
        let args = [
            c"seek".as_ptr(),
            c_val.as_ptr(),
            c"absolute+exact".as_ptr(),
            ptr::null(),
        ];
        unsafe {
            mpv_command_async(self.handle, 0, args.as_ptr());
        }
    }

    pub fn time_pos(&self) -> f64 {
        self.cached_time_pos.get()
    }

    pub fn duration(&self) -> f64 {
        self.cached_duration.get()
    }

    pub fn set_volume(&self, vol_0_to_100: f64) {
        if !vol_0_to_100.is_finite() {
            return;
        }
        let mut vol: c_double = vol_0_to_100.clamp(0.0, 100.0);
        self.set_property_async_raw(
            c"volume",
            MPV_FORMAT_DOUBLE,
            (&raw mut vol).cast::<c_void>(),
        );
    }

    pub fn set_audio_mixer(&self, mixes: &[AudioChannelMix]) {
        let spec = build_audio_mixer_spec(mixes);
        if self.last_mixer.borrow().as_ref() == Some(&spec) {
            return;
        }

        if spec.lavfi_complex.is_empty() {
            self.set_property_string_async("lavfi-complex", "");
            self.set_property_string_async("aid", &spec.aid);
        } else {
            // Önceden `aid=no` kaldıysa lavfi-complex etkinleşmeden önce sesi yeniden aç
            self.set_property_string_async("aid", &spec.aid);
            self.set_property_string_async("lavfi-complex", &spec.lavfi_complex);
        }

        *self.last_mixer.borrow_mut() = Some(spec);
    }

    pub fn set_speed(&self, speed: f64) {
        if !speed.is_finite() {
            return;
        }
        let mut clamped: c_double = speed.clamp(0.25, 4.0);
        self.set_property_async_raw(
            c"speed",
            MPV_FORMAT_DOUBLE,
            (&raw mut clamped).cast::<c_void>(),
        );
    }

    pub fn seek_relative(&self, delta_secs: f64) {
        if !delta_secs.is_finite() {
            return;
        }
        let val = format!("{delta_secs:.3}");
        let Ok(c_val) = CString::new(val) else {
            return;
        };
        let args = [
            c"seek".as_ptr(),
            c_val.as_ptr(),
            c"relative+exact".as_ptr(),
            ptr::null(),
        ];
        unsafe {
            mpv_command_async(self.handle, 0, args.as_ptr());
        }
    }

    pub fn step_frame(&self, forward: bool) {
        let cmd = if forward {
            c"frame-step"
        } else {
            c"frame-back-step"
        };
        let args = [cmd.as_ptr(), ptr::null()];
        unsafe {
            mpv_command_async(self.handle, 0, args.as_ptr());
        }
    }

    pub fn set_mute(&self, muted: bool) {
        let mut flag: c_int = i32::from(muted);
        self.set_property_async_raw(c"mute", MPV_FORMAT_FLAG, (&raw mut flag).cast::<c_void>());
    }

    fn set_option_string(&self, name: &str, value: &str) {
        if let (Ok(c_name), Ok(c_val)) = (CString::new(name), CString::new(value)) {
            unsafe {
                mpv_set_option_string(self.handle, c_name.as_ptr(), c_val.as_ptr());
            }
        }
    }

    fn set_property_string_async(&self, name: &str, value: &str) {
        if let (Ok(c_name), Ok(c_val)) = (CString::new(name), CString::new(value)) {
            let mut ptr = c_val.as_ptr();
            unsafe {
                mpv_set_property_async(
                    self.handle,
                    0,
                    c_name.as_ptr(),
                    MPV_FORMAT_STRING,
                    (&raw mut ptr).cast::<c_void>(),
                );
            }
        }
    }

    fn set_property_async_raw(&self, name: &CStr, format: c_int, data: *mut c_void) {
        unsafe {
            mpv_set_property_async(self.handle, 0, name.as_ptr(), format, data);
        }
    }
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        self.shutdown_gl();
        if !self.handle.is_null() {
            unsafe {
                mpv_terminate_destroy(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(stream_index: usize, volume: f64, muted: bool) -> AudioChannelMix {
        AudioChannelMix {
            stream_index,
            volume,
            muted,
        }
    }

    #[test]
    fn audio_mixer_spec_handles_zero_and_all_muted_channels() {
        let empty = build_audio_mixer_spec(&[]);
        assert_eq!(empty.lavfi_complex, "");
        assert_eq!(empty.aid, "no");

        let all_muted = build_audio_mixer_spec(&[ch(0, 1.0, true), ch(1, 0.0, false)]);
        assert_eq!(all_muted.lavfi_complex, "");
        assert_eq!(all_muted.aid, "no");

        let nan_and_neg = build_audio_mixer_spec(&[ch(0, f64::NAN, false), ch(1, -0.5, false)]);
        assert_eq!(nan_and_neg.lavfi_complex, "");
        assert_eq!(nan_and_neg.aid, "no");
    }

    #[test]
    fn audio_mixer_spec_handles_single_and_multi_channel_gains() {
        // Tek kanal %100 -> lavfi-complex olmadan doğrudan aid seçimi
        let single_unity = build_audio_mixer_spec(&[ch(0, 1.0, false)]);
        assert_eq!(single_unity.lavfi_complex, "");
        assert_eq!(single_unity.aid, "1");

        // İki kanaldan yalnızca ikincisi %100 -> doğrudan aid=2
        let second_only = build_audio_mixer_spec(&[ch(0, 1.0, true), ch(1, 1.0, false)]);
        assert_eq!(second_only.lavfi_complex, "");
        assert_eq!(second_only.aid, "2");

        // Tek kanal %200 (üst sınıra kırpılmış %300)
        let boosted = build_audio_mixer_spec(&[ch(0, 3.0, false)]);
        assert_eq!(boosted.aid, "auto");
        assert_eq!(boosted.lavfi_complex, "[aid1]volume=2.00[ao]");

        // İki kanal %100 -> gereksiz volume düğümü olmadan temiz amix
        let dual_unity = build_audio_mixer_spec(&[ch(0, 1.0, false), ch(1, 1.0, false)]);
        assert_eq!(dual_unity.aid, "auto");
        assert_eq!(
            dual_unity.lavfi_complex,
            "[aid1][aid2]amix=inputs=2:duration=longest:dropout_transition=0:normalize=0[ao]"
        );

        // İki kanal farklı kazançlarla
        let dual_gain = build_audio_mixer_spec(&[ch(0, 0.5, false), ch(1, 1.5, false)]);
        assert_eq!(dual_gain.aid, "auto");
        assert_eq!(
            dual_gain.lavfi_complex,
            "[aid1]volume=0.50[a0];[aid2]volume=1.50[a1];[a0][a1]amix=inputs=2:duration=longest:dropout_transition=0:normalize=0[ao]"
        );
    }

    #[test]
    fn should_restart_from_beginning_detects_eof_safely() {
        assert!(should_restart_from_beginning(10.0, 10.0));
        assert!(should_restart_from_beginning(9.9, 10.0));
        assert!(!should_restart_from_beginning(5.0, 10.0));
        assert!(!should_restart_from_beginning(0.0, 0.0));
        assert!(!should_restart_from_beginning(f64::NAN, 10.0));
        assert!(!should_restart_from_beginning(10.0, f64::NAN));
    }

    #[test]
    fn play_start_seek_target_respects_trim_bounds() {
        // Kırpma aralığının öncesinde -> trim_start'a atla
        assert_eq!(play_start_seek_target(2.0, 10.0, 25.0), Some(10.0));
        // Kırpma aralığının bitişine çok yakın veya sonrasında -> trim_start'a atla
        assert_eq!(play_start_seek_target(24.96, 10.0, 25.0), Some(10.0));
        assert_eq!(play_start_seek_target(25.0, 10.0, 25.0), Some(10.0));
        assert_eq!(play_start_seek_target(30.0, 10.0, 25.0), Some(10.0));
        // Aralık içinde -> mevcut konumdan devam et
        assert_eq!(play_start_seek_target(10.0, 10.0, 25.0), None);
        assert_eq!(play_start_seek_target(9.98, 10.0, 25.0), None);
        assert_eq!(play_start_seek_target(17.5, 10.0, 25.0), None);
        assert_eq!(play_start_seek_target(24.90, 10.0, 25.0), None);
        // Geçersiz / boş aralıklar -> güvenli None
        assert_eq!(play_start_seek_target(f64::NAN, 10.0, 25.0), None);
        assert_eq!(play_start_seek_target(5.0, 10.0, 10.0), None);
        assert_eq!(play_start_seek_target(5.0, 20.0, 10.0), None);
    }

    #[test]
    fn should_pause_at_trim_end_stops_without_looping() {
        assert!(should_pause_at_trim_end(25.0, false, 25.0));
        assert!(should_pause_at_trim_end(25.4, false, 25.0));
        assert!(!should_pause_at_trim_end(24.99, false, 25.0));
        // Zaten duraklatılmışsa tekrar tetikleme (kullanıcı elle sonrasına kaydırabilir)
        assert!(!should_pause_at_trim_end(30.0, true, 25.0));
        // Geçersiz değerler
        assert!(!should_pause_at_trim_end(f64::NAN, false, 25.0));
        assert!(!should_pause_at_trim_end(5.0, false, 0.0));
        assert!(!should_pause_at_trim_end(5.0, false, f64::INFINITY));
    }
}
