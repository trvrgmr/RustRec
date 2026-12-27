use std::cell::{Cell, RefCell};
use std::ffi::c_char;
use std::rc::Rc;
use std::time::Duration;

use gtk4::cairo;
use gtk4::glib;
use gtk4::glib::translate::ToGlibPtr;
use gtk4::prelude::*;
use libadwaita as adw;
use rustrec_core::{HudPosition, HudSize};

const GTK_LAYER_SHELL_LAYER_OVERLAY: i32 = 3;
const GTK_LAYER_SHELL_EDGE_LEFT: i32 = 0;
const GTK_LAYER_SHELL_EDGE_RIGHT: i32 = 1;
const GTK_LAYER_SHELL_EDGE_TOP: i32 = 2;
const GTK_LAYER_SHELL_EDGE_BOTTOM: i32 = 3;
const GTK_LAYER_SHELL_KEYBOARD_MODE_NONE: i32 = 0;
const HUD_MARGIN: i32 = 18;

extern "C" {
    fn gtk_layer_is_supported() -> i32;
    fn gtk_layer_init_for_window(window: *mut gtk4::ffi::GtkWindow);
    fn gtk_layer_set_namespace(window: *mut gtk4::ffi::GtkWindow, name_space: *const c_char);
    fn gtk_layer_set_layer(window: *mut gtk4::ffi::GtkWindow, layer: i32);
    fn gtk_layer_set_anchor(window: *mut gtk4::ffi::GtkWindow, edge: i32, anchor_to_edge: i32);
    fn gtk_layer_set_margin(window: *mut gtk4::ffi::GtkWindow, edge: i32, margin_size: i32);
    fn gtk_layer_set_exclusive_zone(window: *mut gtk4::ffi::GtkWindow, exclusive_zone: i32);
    fn gtk_layer_set_keyboard_mode(window: *mut gtk4::ffi::GtkWindow, mode: i32);
}

fn hud_size_class(size: HudSize) -> &'static str {
    match size {
        HudSize::Compact => "hud-compact",
        HudSize::Normal => "hud-normal",
        HudSize::Large => "hud-large",
    }
}

fn apply_hud_size_class(pill: &gtk4::Box, size: HudSize) {
    pill.remove_css_class("hud-compact");
    pill.remove_css_class("hud-normal");
    pill.remove_css_class("hud-large");
    pill.add_css_class(hud_size_class(size));
}

#[derive(Clone)]
pub struct HudController {
    supported: bool,
    window: Option<gtk4::Window>,
    pill: Option<gtk4::Box>,
    label: Option<gtk4::Label>,
    detail_label: Option<gtk4::Label>,
    enabled: Rc<Cell<bool>>,
    flash_active: Rc<Cell<bool>>,
    preview_active: Rc<Cell<bool>>,
    flash_gen: Rc<Cell<u64>>,
    position: Rc<RefCell<HudPosition>>,
    opacity: Rc<Cell<u8>>,
    duration_ms: Rc<Cell<u32>>,
    size: Rc<Cell<HudSize>>,
    show_details: Rc<Cell<bool>>,
}

impl HudController {
    pub fn new(
        app: &adw::Application,
        enabled: bool,
        position: HudPosition,
        opacity: u8,
        duration_ms: u32,
        size: HudSize,
        show_details: bool,
    ) -> Self {
        let clamped_opacity = opacity.clamp(25, 100);
        let clamped_duration = duration_ms.clamp(1000, 10_000);
        let supported = unsafe { gtk_layer_is_supported() != 0 };
        if !supported {
            return Self {
                supported: false,
                window: None,
                pill: None,
                label: None,
                detail_label: None,
                enabled: Rc::new(Cell::new(enabled)),
                flash_active: Rc::new(Cell::new(false)),
                preview_active: Rc::new(Cell::new(false)),
                flash_gen: Rc::new(Cell::new(0)),
                position: Rc::new(RefCell::new(position)),
                opacity: Rc::new(Cell::new(clamped_opacity)),
                duration_ms: Rc::new(Cell::new(clamped_duration)),
                size: Rc::new(Cell::new(size)),
                show_details: Rc::new(Cell::new(show_details)),
            };
        }

        let win = gtk4::Window::builder()
            .application(app)
            .decorated(false)
            .resizable(false)
            .focusable(false)
            .can_target(false)
            .css_classes(["hud-window"])
            .build();

        let dot = gtk4::Box::builder()
            .valign(gtk4::Align::Center)
            .css_classes(["hud-dot", "saved"])
            .build();
        let label = gtk4::Label::builder()
            .label("")
            .halign(gtk4::Align::Start)
            .css_classes(["hud-label"])
            .build();
        let detail_label = gtk4::Label::builder()
            .label("")
            .halign(gtk4::Align::Start)
            .visible(false)
            .css_classes(["hud-detail"])
            .build();
        let text_col = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(1)
            .valign(gtk4::Align::Center)
            .build();
        text_col.append(&label);
        text_col.append(&detail_label);

        let pill = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .css_classes(["hud-pill", hud_size_class(size)])
            .build();
        pill.append(&dot);
        pill.append(&text_col);
        win.set_child(Some(&pill));

        unsafe {
            let ptr: *mut gtk4::ffi::GtkWindow = win.upcast_ref::<gtk4::Window>().to_glib_none().0;
            gtk_layer_init_for_window(ptr);
            gtk_layer_set_namespace(ptr, c"rustrec-hud".as_ptr());
            gtk_layer_set_layer(ptr, GTK_LAYER_SHELL_LAYER_OVERLAY);
            gtk_layer_set_exclusive_zone(ptr, 0);
            gtk_layer_set_keyboard_mode(ptr, GTK_LAYER_SHELL_KEYBOARD_MODE_NONE);
            apply_anchors(ptr, position);
        }

        win.set_opacity(f64::from(clamped_opacity) / 100.0);

        // Tamamen tıklama geçirgen (oyun içi fare girdisini asla engellemez)
        win.connect_map(|w| {
            if let Some(surface) = w.surface() {
                let empty = cairo::Region::create();
                surface.set_input_region(&empty);
            }
        });

        Self {
            supported: true,
            window: Some(win),
            pill: Some(pill),
            label: Some(label),
            detail_label: Some(detail_label),
            enabled: Rc::new(Cell::new(enabled)),
            flash_active: Rc::new(Cell::new(false)),
            preview_active: Rc::new(Cell::new(false)),
            flash_gen: Rc::new(Cell::new(0)),
            position: Rc::new(RefCell::new(position)),
            opacity: Rc::new(Cell::new(clamped_opacity)),
            duration_ms: Rc::new(Cell::new(clamped_duration)),
            size: Rc::new(Cell::new(size)),
            show_details: Rc::new(Cell::new(show_details)),
        }
    }

    pub fn update_config(
        &self,
        enabled: bool,
        position: HudPosition,
        opacity: u8,
        duration_ms: u32,
        size: HudSize,
        show_details: bool,
    ) {
        let clamped_opacity = opacity.clamp(25, 100);
        let clamped_duration = duration_ms.clamp(1000, 10_000);
        self.enabled.set(enabled);
        *self.position.borrow_mut() = position;
        self.opacity.set(clamped_opacity);
        self.duration_ms.set(clamped_duration);
        self.size.set(size);
        self.show_details.set(show_details);

        self.apply_visual_props(position, clamped_opacity, size);
        if !show_details {
            if let Some(ref detail) = self.detail_label {
                detail.set_visible(false);
            }
        }
        self.refresh_visibility();
    }

    fn apply_visual_props(&self, position: HudPosition, opacity: u8, size: HudSize) {
        if let Some(ref win) = self.window {
            win.set_opacity(f64::from(opacity) / 100.0);
            unsafe {
                let ptr: *mut gtk4::ffi::GtkWindow =
                    win.upcast_ref::<gtk4::Window>().to_glib_none().0;
                apply_anchors(ptr, position);
            }
        }
        if let Some(ref pill) = self.pill {
            apply_hud_size_class(pill, size);
        }
    }

    pub fn flash_clip_saved(&self, text: &str) {
        self.flash_clip_saved_with_detail(text, None);
    }

    pub fn flash_clip_saved_with_detail(&self, text: &str, detail: Option<&str>) {
        if !self.supported || !self.enabled.get() {
            return;
        }
        let next_gen = self.flash_gen.get().wrapping_add(1);
        self.flash_gen.set(next_gen);
        self.flash_active.set(true);
        self.preview_active.set(false);

        self.apply_visual_props(*self.position.borrow(), self.opacity.get(), self.size.get());
        self.set_labels(text, detail, self.show_details.get());
        self.refresh_visibility();

        let this = self.clone();
        let hold = Duration::from_millis(u64::from(self.duration_ms.get()));
        glib::timeout_add_local_once(hold, move || {
            if this.flash_gen.get() != next_gen {
                return;
            }
            this.flash_active.set(false);
            this.refresh_visibility();
        });
    }

    /// Ayarlar kaydedilmemiş olsa bile seçili konum/opaklık/boyut/süre ile kısa test bildirimi gösterir.
    #[allow(dead_code)]
    pub fn preview(&self) {
        self.preview_custom(
            *self.position.borrow(),
            self.opacity.get(),
            self.duration_ms.get(),
            self.size.get(),
            self.show_details.get(),
        );
    }

    pub fn preview_custom(
        &self,
        position: HudPosition,
        opacity: u8,
        duration_ms: u32,
        size: HudSize,
        show_details: bool,
    ) {
        if !self.supported {
            return;
        }
        let clamped_opacity = opacity.clamp(25, 100);
        let clamped_duration = duration_ms.clamp(1000, 10_000);
        let next_gen = self.flash_gen.get().wrapping_add(1);
        self.flash_gen.set(next_gen);
        self.preview_active.set(true);

        self.apply_visual_props(position, clamped_opacity, size);
        self.set_labels("Klip Kaydedildi", Some("Örnek Oyun · 30 sn"), show_details);
        self.refresh_visibility();

        let this = self.clone();
        let hold = Duration::from_millis(u64::from(clamped_duration));
        glib::timeout_add_local_once(hold, move || {
            if this.flash_gen.get() != next_gen {
                return;
            }
            this.preview_active.set(false);
            this.apply_visual_props(*this.position.borrow(), this.opacity.get(), this.size.get());
            this.refresh_visibility();
        });
    }

    fn set_labels(&self, title: &str, detail: Option<&str>, show_details: bool) {
        if let Some(ref label) = self.label {
            label.set_label(title);
        }
        if let Some(ref detail_label) = self.detail_label {
            let trimmed = detail.map(str::trim).filter(|s| !s.is_empty());
            if show_details {
                if let Some(d) = trimmed {
                    detail_label.set_label(d);
                    detail_label.set_visible(true);
                } else {
                    detail_label.set_visible(false);
                }
            } else {
                detail_label.set_visible(false);
            }
        }
    }

    /// Ana pencere kapanırken gizli HUD layer-shell penceresini kapatır.
    pub fn close(&self) {
        self.flash_gen.set(self.flash_gen.get().wrapping_add(1));
        self.flash_active.set(false);
        self.preview_active.set(false);
        if let Some(ref win) = self.window {
            win.close();
        }
    }

    fn refresh_visibility(&self) {
        let Some(ref win) = self.window else {
            return;
        };
        let show = (self.enabled.get() && self.flash_active.get()) || self.preview_active.get();
        if win.is_visible() != show {
            win.set_visible(show);
        }
    }
}

unsafe fn apply_anchors(ptr: *mut gtk4::ffi::GtkWindow, position: HudPosition) {
    let (top, bottom, left, right) = match position {
        HudPosition::TopRight => (1, 0, 0, 1),
        HudPosition::TopLeft => (1, 0, 1, 0),
        HudPosition::BottomRight => (0, 1, 0, 1),
        HudPosition::BottomLeft => (0, 1, 1, 0),
    };
    gtk_layer_set_anchor(ptr, GTK_LAYER_SHELL_EDGE_TOP, top);
    gtk_layer_set_anchor(ptr, GTK_LAYER_SHELL_EDGE_BOTTOM, bottom);
    gtk_layer_set_anchor(ptr, GTK_LAYER_SHELL_EDGE_LEFT, left);
    gtk_layer_set_anchor(ptr, GTK_LAYER_SHELL_EDGE_RIGHT, right);
    for edge in [
        GTK_LAYER_SHELL_EDGE_TOP,
        GTK_LAYER_SHELL_EDGE_BOTTOM,
        GTK_LAYER_SHELL_EDGE_LEFT,
        GTK_LAYER_SHELL_EDGE_RIGHT,
    ] {
        gtk_layer_set_margin(ptr, edge, HUD_MARGIN);
    }
}
