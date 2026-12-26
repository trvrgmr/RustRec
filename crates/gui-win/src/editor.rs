use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke};
use rustrec_core::{AppConfig, ClipMetadata};
use rustrec_media::{
    cleanup_stale_discord_exports, delete_clip_caches, discord_temp_dir, editable_audio_indices,
    export_for_discord, extract_filmstrip_frames, extract_waveform_peaks, filmstrip_cache_dir,
    prepare_one_off_discord_output, remove_one_off_discord_export, rename_clip, trim_video,
    update_clip_metadata, waveform_cache_dir, AudioChannelMix, AudioExportMode,
    DiscordExportRequest, TrimMode, TrimRequest, DEFAULT_DISCORD_TEMP_MAX_AGE,
    DEFAULT_FILMSTRIP_FRAMES, DEFAULT_WAVEFORM_BUCKETS,
};

use crate::clipboard::{copy_file_to_clipboard, open_external_player, reveal_in_file_manager};
use crate::player::EmbeddedPlayer;
use crate::theme::{
    clip_display_title, draw_star_icon, format_clip_datetime, format_duration, format_size,
    section_card_frame, ACCENT_DISCORD, ACCENT_RED, ACCENT_STAR, ACCENT_TEAL, BG_CARD,
    BG_CARD_HOVER, BG_DECK, BG_PANEL, BG_STAGE, BORDER_STRONG, BORDER_SUBTLE, TEXT_MUTED,
    TEXT_PRIMARY,
};
use crate::timeline::TrimTimeline;

enum ExportKind {
    LibraryTrim,
    OneOffDiscord,
}

enum ExportMsg {
    Progress(f32),
    Done {
        kind: ExportKind,
        label: String,
        path: PathBuf,
    },
    Failed(String),
    Cancelled,
}

pub enum EditorOutcome {
    None,
    Close,
    ClipUpdated,
    ClipExported(String),
    ClipDeleted(String),
    Toast(String),
}

pub struct EditorView {
    clip: ClipMetadata,
    config: AppConfig,
    player: EmbeddedPlayer,
    timeline: TrimTimeline,
    mixes: Vec<AudioChannelMix>,
    fullscreen: bool,
    title_input: String,
    desc_input: String,
    tags_input: String,
    confirm_delete: bool,
    export_progress: Option<(String, f32)>,
    export_cancel: Option<Arc<AtomicBool>>,
    export_rx: Option<mpsc::Receiver<ExportMsg>>,
    discord_ready_path: Option<PathBuf>,
    media_cancel: Arc<AtomicBool>,
    media_rx: Option<mpsc::Receiver<(Vec<f32>, Vec<PathBuf>)>>,
    media_started: bool,
    opened_at: Instant,
}

impl EditorView {
    pub fn new(clip: ClipMetadata, config: AppConfig) -> Self {
        let stale = discord_temp_dir(&config);
        thread::spawn(move || {
            cleanup_stale_discord_exports(&stale, DEFAULT_DISCORD_TEMP_MAX_AGE);
        });

        let mixes: Vec<AudioChannelMix> = editable_audio_indices(&clip.audio_streams)
            .into_iter()
            .map(|i| AudioChannelMix {
                stream_index: i,
                volume: 1.0,
                muted: false,
            })
            .collect();
        let player = EmbeddedPlayer::new(
            clip.file_path.clone(),
            clip.width,
            clip.height,
            clip.fps,
            clip.duration_secs,
            mixes.clone(),
            clip.audio_streams.len(),
        );
        let timeline = TrimTimeline::new(clip.duration_secs);
        let title_input = clip_display_title(&clip);
        let desc_input = clip.description.clone();
        let tags_input = clip.tags.join(", ");

        Self {
            clip,
            config,
            player,
            timeline,
            mixes,
            fullscreen: false,
            title_input,
            desc_input,
            tags_input,
            confirm_delete: false,
            export_progress: None,
            export_cancel: None,
            export_rx: None,
            discord_ready_path: None,
            media_cancel: Arc::new(AtomicBool::new(false)),
            media_rx: None,
            media_started: false,
            opened_at: Instant::now(),
        }
    }

    pub fn teardown(&mut self) {
        self.media_cancel.store(true, Ordering::Release);
        if let Some(cancel) = self.export_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        if let Some(path) = self.discord_ready_path.take() {
            remove_one_off_discord_export(&path);
        }
        self.timeline.clear_media();
    }

    fn poll_background(&mut self, ctx: &egui::Context) -> Option<EditorOutcome> {
        if !self.media_started && self.opened_at.elapsed() >= Duration::from_millis(450) {
            self.media_started = true;
            let (tx, rx) = mpsc::channel();
            let path = self.clip.file_path.clone();
            let id = self.clip.id.clone();
            let dur = self.clip.duration_secs;
            let wf_dir = waveform_cache_dir(&self.config);
            let fs_dir = filmstrip_cache_dir(&self.config);
            let cancel = Arc::clone(&self.media_cancel);
            thread::spawn(move || {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let peaks = extract_waveform_peaks(&path, &wf_dir, &id, DEFAULT_WAVEFORM_BUCKETS)
                    .unwrap_or_default();
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let frames =
                    extract_filmstrip_frames(&path, &fs_dir, &id, dur, DEFAULT_FILMSTRIP_FRAMES)
                        .unwrap_or_default();
                if !cancel.load(Ordering::Acquire) {
                    let _ = tx.send((peaks, frames));
                }
            });
            self.media_rx = Some(rx);
        }

        if let Some(rx) = &self.media_rx {
            match rx.try_recv() {
                Ok((peaks, frames)) => {
                    if !peaks.is_empty() {
                        self.timeline.set_waveform(peaks);
                    }
                    if !frames.is_empty() {
                        self.timeline.set_filmstrip(ctx, &frames);
                    }
                    self.media_rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.media_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        let mut done_msg = None;
        if let Some(rx) = &self.export_rx {
            loop {
                match rx.try_recv() {
                    Ok(ExportMsg::Progress(p)) => {
                        if let Some((_, cur)) = &mut self.export_progress {
                            *cur = p.clamp(0.0, 1.0);
                        }
                        ctx.request_repaint_after(Duration::from_millis(60));
                    }
                    Ok(other) => {
                        done_msg = Some(other);
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        ctx.request_repaint_after(Duration::from_millis(80));
                        break;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        done_msg = Some(ExportMsg::Failed(
                            "Dışa aktarma beklenmedik şekilde durdu".into(),
                        ));
                        break;
                    }
                }
            }
        }

        if let Some(msg) = done_msg {
            self.export_rx = None;
            self.export_progress = None;
            self.export_cancel = None;
            match msg {
                ExportMsg::Done { kind, label, path } => match kind {
                    ExportKind::LibraryTrim => {
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("klip");
                        return Some(EditorOutcome::ClipExported(format!("{label} hazır: {name}")));
                    }
                    ExportKind::OneOffDiscord => {
                        if let Some(prev) = self.discord_ready_path.replace(path) {
                            remove_one_off_discord_export(&prev);
                        }
                        return Some(EditorOutcome::Toast(
                            "Discord klibi hazır! Panoya kopyalayıp Ctrl+V ile yapıştırabilirsiniz."
                                .into(),
                        ));
                    }
                },
                ExportMsg::Cancelled => {
                    return Some(EditorOutcome::Toast("Dışa aktarma iptal edildi".into()))
                }
                ExportMsg::Failed(e) => return Some(EditorOutcome::Toast(format!("Hata: {e}"))),
                ExportMsg::Progress(_) => {}
            }
        }

        None
    }

    fn start_trim_export(&mut self, accurate: bool) {
        if self.export_rx.is_some() {
            return;
        }
        let stem = self
            .clip
            .file_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("klip");
        let ext = self
            .clip
            .file_path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("mp4");
        let out_dir = self
            .clip
            .file_path
            .parent()
            .unwrap_or_else(|| self.config.general.clips_dir.as_path());
        let mut out_path = out_dir.join(format!("{stem}_kirpilmis.{ext}"));
        let mut n = 2u32;
        while out_path.exists() {
            out_path = out_dir.join(format!("{stem}_kirpilmis_{n}.{ext}"));
            n += 1;
        }

        let req = TrimRequest {
            input_path: self.clip.file_path.clone(),
            output_path: out_path.clone(),
            start_secs: self.timeline.start,
            end_secs: self.timeline.end,
            mode: if accurate {
                TrimMode::AccurateReencode
            } else {
                TrimMode::FastCopy
            },
            audio_mode: if accurate {
                AudioExportMode::MixToStereo
            } else {
                AudioExportMode::KeepSeparateTracks
            },
            audio_stream_count: self.clip.audio_streams.len(),
            audio_mixes: self.mixes.clone(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_job = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let label = if accurate {
            "Hassas Dışa Aktarma".to_string()
        } else {
            "Hızlı Kırpma".to_string()
        };
        self.export_progress = Some((format!("{label} sürüyor…"), 0.0));
        self.export_cancel = Some(cancel);
        self.export_rx = Some(rx);

        thread::spawn(move || {
            let res = trim_video(&req, &cancel_job, |p| {
                let _ = tx.send(ExportMsg::Progress(p as f32));
            });
            match res {
                Ok(_path) => {
                    let _ = tx.send(ExportMsg::Done {
                        kind: ExportKind::LibraryTrim,
                        label,
                        path: out_path,
                    });
                }
                Err(rustrec_media::MediaError::Cancelled) => {
                    let _ = tx.send(ExportMsg::Cancelled);
                }
                Err(e) => {
                    let _ = tx.send(ExportMsg::Failed(e.to_string()));
                }
            }
        });
    }

    fn start_discord_export(&mut self) {
        if self.export_rx.is_some() {
            return;
        }
        let out_path = prepare_one_off_discord_output(&self.config, &self.clip.file_path);
        let req = DiscordExportRequest {
            input_path: self.clip.file_path.clone(),
            output_path: out_path.clone(),
            start_secs: Some(self.timeline.start),
            end_secs: Some(self.timeline.end),
            target_mb: self.config.export.discord_target_mb,
            audio_kbps: self.config.export.discord_audio_kbps,
            audio_mixes: self.mixes.clone(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_job = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        self.export_progress = Some(("Discord (<10 MB) sıkıştırılıyor…".to_string(), 0.0));
        self.export_cancel = Some(cancel);
        self.export_rx = Some(rx);

        thread::spawn(move || {
            let res = export_for_discord(&req, &cancel_job, |p| {
                let _ = tx.send(ExportMsg::Progress(p as f32));
            });
            match res {
                Ok(_) => {
                    let _ = tx.send(ExportMsg::Done {
                        kind: ExportKind::OneOffDiscord,
                        label: "Discord (<10 MB)".to_string(),
                        path: out_path,
                    });
                }
                Err(rustrec_media::MediaError::Cancelled) => {
                    let _ = tx.send(ExportMsg::Cancelled);
                }
                Err(e) => {
                    let _ = tx.send(ExportMsg::Failed(e.to_string()));
                }
            }
        });
    }

    pub fn show(&mut self, ctx: &egui::Context) -> EditorOutcome {
        let mut outcome = EditorOutcome::None;

        if let Some(bg_out) = self.poll_background(ctx) {
            outcome = bg_out;
        }

        // Klavye kısayolları (metin kutusu odaklı değilken)
        if !ctx.wants_keyboard_input() && !self.confirm_delete {
            let mut close = false;
            let mut toggle_fs = false;
            let mut toggle_play = false;
            let mut seek_delta = 0.0f64;
            let mut step_dir: Option<bool> = None;
            let mut set_in = false;
            let mut set_out = false;
            let mut toggle_mute = false;

            ctx.input(|i| {
                if i.key_pressed(egui::Key::Escape) {
                    if self.fullscreen {
                        toggle_fs = true;
                    } else {
                        close = true;
                    }
                }
                if i.key_pressed(egui::Key::Space) {
                    toggle_play = true;
                }
                if i.key_pressed(egui::Key::ArrowLeft) {
                    if i.modifiers.shift {
                        step_dir = Some(false);
                    } else {
                        seek_delta = -1.0;
                    }
                }
                if i.key_pressed(egui::Key::ArrowRight) {
                    if i.modifiers.shift {
                        step_dir = Some(true);
                    } else {
                        seek_delta = 1.0;
                    }
                }
                if i.key_pressed(egui::Key::I) {
                    set_in = true;
                }
                if i.key_pressed(egui::Key::O) {
                    set_out = true;
                }
                if i.key_pressed(egui::Key::M) {
                    toggle_mute = true;
                }
                if i.key_pressed(egui::Key::F) {
                    toggle_fs = true;
                }
            });

            if close {
                self.teardown();
                return EditorOutcome::Close;
            }
            if toggle_fs {
                self.fullscreen = !self.fullscreen;
            }
            if toggle_play {
                self.player.toggle_pause();
            }
            if seek_delta != 0.0 {
                self.player.seek_relative(seek_delta);
            }
            if let Some(fwd) = step_dir {
                self.player.step_frame(fwd);
            }
            if set_in {
                self.timeline.set_in_at_playhead();
            }
            if set_out {
                self.timeline.set_out_at_playhead();
            }
            if toggle_mute {
                let m = !self.player.is_muted();
                self.player.set_muted(m);
            }
        }

        // Sağ panel (tam ekranda gizli)
        if !self.fullscreen {
            egui::SidePanel::right("editor_right_panel")
                .exact_width(312.0)
                .frame(
                    egui::Frame::NONE
                        .fill(BG_PANEL)
                        .inner_margin(Margin::same(14))
                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("KLİP DÜZENLEYİCİ")
                                .size(11.5)
                                .strong()
                                .color(TEXT_MUTED),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .button(RichText::new("Kapat").size(12.0).color(TEXT_PRIMARY))
                                .on_hover_text("Kapat (Esc)")
                                .clicked()
                            {
                                self.teardown();
                                outcome = EditorOutcome::Close;
                            }
                        });
                    });
                    ui.add_space(10.0);

                    let busy = self.export_rx.is_some();

                    egui::ScrollArea::vertical()
                        .max_height((ui.available_height() - 48.0).max(160.0))
                        .show(ui, |ui| {
                            // DIŞA AKTAR kartı
                            section_card_frame().show(ui, |ui| {
                                ui.label(
                                    RichText::new("DIŞA AKTAR")
                                        .size(11.0)
                                        .strong()
                                        .color(ACCENT_TEAL),
                                );
                                ui.add_space(6.0);

                                let discord_btn = egui::Button::new(
                                    RichText::new("Discord İçin Küçült (<10 MB)")
                                        .color(Color32::WHITE)
                                        .strong(),
                                )
                                .fill(ACCENT_DISCORD)
                                .min_size(egui::vec2(ui.available_width(), 36.0));
                                if ui.add_enabled(!busy, discord_btn).clicked() {
                                    self.start_discord_export();
                                }

                                if let Some(dpath) = self.discord_ready_path.clone() {
                                    ui.add_space(6.0);
                                    let size_lbl = fs::metadata(&dpath)
                                        .map(|m| format_size(m.len()))
                                        .unwrap_or_else(|_| "<10 MB".to_string());
                                    egui::Frame::NONE
                                        .fill(Color32::from_rgb(0x1f, 0x26, 0x3b))
                                        .stroke(Stroke::new(1.0_f32, ACCENT_DISCORD))
                                        .corner_radius(CornerRadius::same(8))
                                        .inner_margin(Margin::same(8))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "Discord klibi hazır · {size_lbl}"
                                                ))
                                                .strong()
                                                .color(TEXT_PRIMARY),
                                            );
                                            ui.add_space(4.0);
                                            ui.horizontal(|ui| {
                                                if ui.button("Panoya Kopyala").clicked() {
                                                    match copy_file_to_clipboard(&dpath) {
                                                        Ok(()) => {
                                                            outcome = EditorOutcome::Toast(
                                                                "Panoya kopyalandı — Discord'da Ctrl+V yapın."
                                                                    .into(),
                                                            );
                                                        }
                                                        Err(e) => {
                                                            outcome = EditorOutcome::Toast(
                                                                format!("Hata: {e}"),
                                                            );
                                                        }
                                                    }
                                                }
                                                if ui.button("Klasör").clicked() {
                                                    reveal_in_file_manager(&dpath);
                                                }
                                            });
                                        });
                                }

                                ui.add_space(6.0);
                                ui.columns(2, |cols| {
                                    let fast_btn = egui::Button::new("Hızlı Kırp")
                                        .fill(BG_CARD_HOVER)
                                        .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                                        .min_size(egui::vec2(cols[0].available_width(), 32.0));
                                    if cols[0].add_enabled(!busy, fast_btn).clicked() {
                                        self.start_trim_export(false);
                                    }
                                    let acc_btn = egui::Button::new("Hassas Aktar")
                                        .fill(BG_CARD_HOVER)
                                        .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                                        .min_size(egui::vec2(cols[1].available_width(), 32.0));
                                    if cols[1].add_enabled(!busy, acc_btn).clicked() {
                                        self.start_trim_export(true);
                                    }
                                });

                                if let Some((title, frac)) = &self.export_progress {
                                    ui.add_space(8.0);
                                    ui.label(RichText::new(title).size(11.5).color(TEXT_MUTED));
                                    ui.add(egui::ProgressBar::new(*frac).show_percentage());
                                    if ui.button("İptal").clicked() {
                                        if let Some(c) = &self.export_cancel {
                                            c.store(true, Ordering::Release);
                                        }
                                    }
                                }
                            });

                            ui.add_space(10.0);

                            // KLİP DETAYLARI kartı
                            section_card_frame().show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("KLİP DETAYLARI")
                                            .size(11.0)
                                            .strong()
                                            .color(ACCENT_TEAL),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let (star_rect, star_resp) = ui.allocate_exact_size(
                                                egui::vec2(26.0, 24.0),
                                                egui::Sense::click(),
                                            );
                                            ui.painter().rect_filled(
                                                star_rect,
                                                CornerRadius::same(6),
                                                if self.clip.favorite {
                                                    Color32::from_rgba_unmultiplied(
                                                        0xf5, 0xb9, 0x42, 0x26,
                                                    )
                                                } else {
                                                    BG_CARD_HOVER
                                                },
                                            );
                                            draw_star_icon(
                                                ui.painter(),
                                                star_rect.center(),
                                                6.5,
                                                self.clip.favorite,
                                                if self.clip.favorite {
                                                    ACCENT_STAR
                                                } else {
                                                    TEXT_MUTED
                                                },
                                            );
                                            if star_resp.on_hover_text("Favori").clicked() {
                                                let mut updated = self.clip.clone();
                                                updated.favorite = !self.clip.favorite;
                                                if update_clip_metadata(&updated, &self.config)
                                                    .is_ok()
                                                {
                                                    self.clip = updated;
                                                    outcome = EditorOutcome::ClipUpdated;
                                                }
                                            }
                                        },
                                    );
                                });

                                ui.add_space(4.0);
                                ui.label(RichText::new("Başlık").size(11.5).color(TEXT_MUTED));
                                ui.horizontal(|ui| {
                                    let field_w = (ui.available_width() - 72.0).max(110.0);
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.title_input)
                                            .desired_width(field_w),
                                    );
                                    if ui
                                        .add_enabled(!busy, egui::Button::new("Kaydet"))
                                        .clicked()
                                    {
                                        let stem = self.title_input.trim().to_string();
                                        if !stem.is_empty()
                                            && stem != clip_display_title(&self.clip)
                                        {
                                            // Windows'ta ffmpeg.exe açık dosya kilidini tutabileceği için önce durdur.
                                            self.player.stop_for_file_op();
                                            match rename_clip(&self.clip, &stem, &self.config) {
                                                Ok(updated) => {
                                                    self.player
                                                        .set_path(updated.file_path.clone());
                                                    self.player.reload_current();
                                                    self.title_input =
                                                        clip_display_title(&updated);
                                                    self.clip = updated;
                                                    outcome = EditorOutcome::ClipUpdated;
                                                }
                                                Err(e) => {
                                                    self.player.reload_current();
                                                    outcome = EditorOutcome::Toast(format!(
                                                        "Yeniden adlandırılamadı: {e}"
                                                    ));
                                                }
                                            }
                                        }
                                    }
                                });

                                ui.add_space(6.0);
                                ui.label(RichText::new("Açıklama").size(11.5).color(TEXT_MUTED));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.desc_input)
                                        .hint_text(RichText::new("Kısa not…").color(TEXT_MUTED))
                                        .desired_width(f32::INFINITY),
                                );
                                ui.add_space(4.0);
                                ui.label(RichText::new("Etiketler").size(11.5).color(TEXT_MUTED));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.tags_input)
                                        .hint_text(
                                            RichText::new("clutch, mirage").color(TEXT_MUTED),
                                        )
                                        .desired_width(f32::INFINITY),
                                );
                                ui.add_space(6.0);
                                let save_meta = egui::Button::new("Bilgileri Kaydet")
                                    .fill(BG_CARD_HOVER)
                                    .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                                    .min_size(egui::vec2(ui.available_width(), 30.0));
                                if ui.add(save_meta).clicked() {
                                    let tags: Vec<String> = self
                                        .tags_input
                                        .split(',')
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(ToOwned::to_owned)
                                        .collect();
                                    let mut updated = self.clip.clone();
                                    updated.description = self.desc_input.trim().to_string();
                                    updated.tags = tags;
                                    match update_clip_metadata(&updated, &self.config) {
                                        Ok(()) => {
                                            self.clip = updated;
                                            outcome = EditorOutcome::ClipUpdated;
                                        }
                                        Err(e) => {
                                            outcome = EditorOutcome::Toast(format!("Hata: {e}"));
                                        }
                                    }
                                }
                            });

                            ui.add_space(10.0);

                            // DOSYA BİLGİLERİ kartı
                            section_card_frame().show(ui, |ui| {
                                ui.label(
                                    RichText::new("DOSYA BİLGİLERİ")
                                        .size(11.0)
                                        .strong()
                                        .color(ACCENT_TEAL),
                                );
                                ui.add_space(6.0);
                                egui::Grid::new("editor_file_info")
                                    .num_columns(2)
                                    .spacing([12.0, 5.0])
                                    .show(ui, |ui| {
                                        ui.label(RichText::new("Oyun").color(TEXT_MUTED).size(12.0));
                                        ui.label(
                                            RichText::new(&self.clip.game.name)
                                                .color(TEXT_PRIMARY)
                                                .size(12.0),
                                        );
                                        ui.end_row();

                                        ui.label(
                                            RichText::new("Tarih").color(TEXT_MUTED).size(12.0),
                                        );
                                        ui.label(
                                            RichText::new(format_clip_datetime(
                                                self.clip.created_at,
                                            ))
                                            .color(TEXT_PRIMARY)
                                            .size(12.0),
                                        );
                                        ui.end_row();

                                        ui.label(
                                            RichText::new("Görüntü").color(TEXT_MUTED).size(12.0),
                                        );
                                        ui.label(
                                            RichText::new(format!(
                                                "{}×{} · {:.0} fps",
                                                self.clip.width, self.clip.height, self.clip.fps
                                            ))
                                            .color(TEXT_PRIMARY)
                                            .size(12.0),
                                        );
                                        ui.end_row();

                                        ui.label(
                                            RichText::new("Boyut").color(TEXT_MUTED).size(12.0),
                                        );
                                        ui.label(
                                            RichText::new(format_size(self.clip.file_size_bytes))
                                                .color(TEXT_PRIMARY)
                                                .size(12.0),
                                        );
                                        ui.end_row();
                                    });
                                ui.add_space(8.0);
                                let copy_btn = egui::Button::new(
                                    RichText::new("Panoya Kopyala")
                                        .color(TEXT_PRIMARY)
                                        .strong(),
                                )
                                .fill(BG_CARD_HOVER)
                                .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                                .min_size(egui::vec2(ui.available_width(), 30.0));
                                if ui.add(copy_btn).clicked() {
                                    match copy_file_to_clipboard(&self.clip.file_path) {
                                        Ok(()) => {
                                            outcome = EditorOutcome::Toast(
                                                "Klip panoya kopyalandı — Ctrl+V ile yapıştırabilirsiniz."
                                                    .into(),
                                            );
                                        }
                                        Err(e) => {
                                            outcome = EditorOutcome::Toast(format!("Hata: {e}"));
                                        }
                                    }
                                }
                                ui.add_space(4.0);
                                ui.columns(2, |cols| {
                                    let rev = egui::Button::new("Klasörde Göster")
                                        .min_size(egui::vec2(cols[0].available_width(), 30.0));
                                    if cols[0].add(rev).clicked() {
                                        reveal_in_file_manager(&self.clip.file_path);
                                    }
                                    let ext = egui::Button::new("Harici Aç")
                                        .min_size(egui::vec2(cols[1].available_width(), 30.0));
                                    if cols[1].add(ext).clicked() {
                                        open_external_player(&self.clip.file_path);
                                    }
                                });
                            });
                        });

                    ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                        let del_btn =
                            egui::Button::new(RichText::new("Klibi Sil").color(ACCENT_RED).strong())
                                .fill(Color32::from_rgba_unmultiplied(0xef, 0x44, 0x44, 0x18))
                                .stroke(Stroke::new(1.0_f32, ACCENT_RED))
                                .min_size(egui::vec2(ui.available_width(), 34.0));
                        if ui.add(del_btn).clicked() {
                            self.confirm_delete = true;
                        }
                    });
                });
        }

        // Alt zaman çizelgesi güvertesi
        egui::TopBottomPanel::bottom("editor_deck")
            .frame(
                egui::Frame::NONE
                    .fill(BG_DECK)
                    .inner_margin(Margin::symmetric(16, 12))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                // Kontrol satırı
                ui.horizontal(|ui| {
                    let play_txt = if self.player.is_paused() {
                        "Oynat"
                    } else {
                        "Duraklat"
                    };
                    if ui
                        .add(
                            egui::Button::new(RichText::new(play_txt).strong())
                                .fill(BG_CARD_HOVER)
                                .stroke(Stroke::new(1.0_f32, BORDER_STRONG)),
                        )
                        .on_hover_text("Oynat / Duraklat (Space)")
                        .clicked()
                    {
                        self.player.toggle_pause();
                    }
                    let mute_txt = if self.player.is_muted() {
                        "Sessiz"
                    } else {
                        "Ses"
                    };
                    if ui
                        .add(
                            egui::Button::new(mute_txt)
                                .fill(if self.player.is_muted() {
                                    Color32::from_rgba_unmultiplied(0xef, 0x44, 0x44, 0x24)
                                } else {
                                    BG_CARD
                                })
                                .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
                        )
                        .on_hover_text("Sessiz (M)")
                        .clicked()
                    {
                        let next = !self.player.is_muted();
                        self.player.set_muted(next);
                    }
                    let mut vol = self.player.volume();
                    if ui
                        .add(egui::Slider::new(&mut vol, 0.0..=1.0).show_value(false))
                        .changed()
                    {
                        self.player.set_volume(vol);
                    }

                    // Oynatma hızı
                    let cur_speed = self.player.speed();
                    egui::ComboBox::from_id_salt("editor_speed")
                        .width(64.0)
                        .selected_text(format!("{cur_speed:.1}×"))
                        .show_ui(ui, |ui| {
                            for sp in [0.5, 1.0, 1.5, 2.0] {
                                if ui
                                    .selectable_label(
                                        (cur_speed - sp).abs() < 0.05,
                                        format!("{sp:.1}×"),
                                    )
                                    .clicked()
                                {
                                    self.player.set_speed(sp);
                                }
                            }
                        });

                    if ui
                        .button("[ Başlangıç")
                        .on_hover_text("Başlangıcı bu ana ayarla (I)")
                        .clicked()
                    {
                        self.timeline.set_in_at_playhead();
                    }
                    if ui
                        .button("Bitiş ]")
                        .on_hover_text("Bitişi bu ana ayarla (O)")
                        .clicked()
                    {
                        self.timeline.set_out_at_playhead();
                    }

                    let range_len = (self.timeline.end - self.timeline.start).max(0.0);
                    ui.label(
                        RichText::new(format!(
                            "{} – {} ({})",
                            format_duration(self.timeline.start),
                            format_duration(self.timeline.end),
                            format_duration(range_len)
                        ))
                        .size(12.0)
                        .strong()
                        .color(ACCENT_TEAL),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let fs_lbl = if self.fullscreen {
                            "Küçült"
                        } else {
                            "Tam Ekran"
                        };
                        if ui
                            .button(fs_lbl)
                            .on_hover_text("Tam Ekran (F)")
                            .clicked()
                        {
                            self.fullscreen = !self.fullscreen;
                        }
                        ui.label(
                            RichText::new(format!(
                                "{} / {}",
                                format_duration(self.timeline.position),
                                format_duration(self.timeline.duration)
                            ))
                            .monospace()
                            .color(TEXT_PRIMARY),
                        );
                    });
                });

                ui.add_space(6.0);
                let tl_action = self.timeline.show(ui);
                if let Some((t, exact)) = tl_action.seek {
                    self.player.seek(t, exact);
                }

                // Kanal bazlı ses mikseri (3-kanallı kliplerde yalnızca bağımsız Oyun/Mikrofon izleri gösterilir)
                if !self.mixes.is_empty() {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let mut changed = false;
                        for (pos, mix) in self.mixes.iter_mut().enumerate() {
                            let stream_title = self
                                .clip
                                .audio_streams
                                .get(mix.stream_index)
                                .and_then(|s| s.title.as_deref())
                                .filter(|s| !s.trim().is_empty())
                                .map(ToOwned::to_owned);
                            let label = stream_title
                                .unwrap_or_else(|| format!("Kanal {}", pos + 1));
                            let m_lbl = if mix.muted { "Kapalı" } else { "Açık" };
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(m_lbl).size(11.5).color(if mix.muted {
                                            TEXT_MUTED
                                        } else {
                                            TEXT_PRIMARY
                                        }),
                                    )
                                    .fill(if mix.muted {
                                        BG_CARD
                                    } else {
                                        BG_CARD_HOVER
                                    }),
                                )
                                .clicked()
                            {
                                mix.muted = !mix.muted;
                                changed = true;
                            }
                            ui.label(RichText::new(label).size(11.5).color(TEXT_MUTED));
                            let mut pct = (mix.volume * 100.0).round() as i32;
                            let slider_resp =
                                ui.add(egui::Slider::new(&mut pct, 0..=200).suffix("%"));
                            if slider_resp.changed() {
                                mix.volume = pct as f64 / 100.0;
                                if !slider_resp.dragged() {
                                    changed = true;
                                }
                            }
                            if slider_resp.drag_stopped() {
                                changed = true;
                            }
                            ui.add_space(12.0);
                        }
                        if changed {
                            self.player.set_audio_mixer(self.mixes.clone());
                        }
                    });
                }

                ui.label(
                    RichText::new(
                        "Kısayollar: Space Oynat/Duraklat · Sol/Sağ ±1 sn · Shift+Sol/Sağ Kare · I/O Kırp · M Sessiz · F Tam Ekran · Esc Geri",
                    )
                    .size(11.0)
                    .color(TEXT_MUTED),
                );
            });

        // Orta video sahnesi
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(BG_STAGE))
            .show(ctx, |ui| {
                self.timeline.position = self.player.position();
                let avail = ui.available_size();
                let ppp = ctx.pixels_per_point().max(1.0);
                let hint_w = (avail.x * ppp).max(0.0).round() as u32;
                let hint_h = (avail.y * ppp).max(0.0).round() as u32;
                if hint_w > 0 && hint_h > 0 {
                    self.player.set_viewport_hint(hint_w, hint_h);
                }
                let mut toggle_click = false;
                if let Some(tex) = self.player.tick(ctx) {
                    let tex_size = tex.size_vec2();
                    let scale = (avail.x / tex_size.x.max(1.0))
                        .min(avail.y / tex_size.y.max(1.0))
                        .max(0.01);
                    let draw_size = tex_size * scale;
                    let pad = (avail - draw_size) * 0.5;
                    ui.add_space(pad.y.max(0.0));
                    ui.horizontal(|ui| {
                        ui.add_space(pad.x.max(0.0));
                        let resp = ui.add(
                            egui::Image::from_texture(tex)
                                .fit_to_exact_size(draw_size)
                                .sense(egui::Sense::click()),
                        );
                        if resp.clicked() {
                            toggle_click = true;
                        }
                    });
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.label(RichText::new("Video yükleniyor…").color(TEXT_MUTED));
                    });
                }
                if toggle_click {
                    self.player.toggle_pause();
                }
            });

        // Silme onay penceresi
        if self.confirm_delete {
            egui::Window::new("Klip silinsin mi?")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "\"{}\" diskten kalıcı olarak silinecek.",
                            clip_display_title(&self.clip)
                        ))
                        .color(TEXT_PRIMARY),
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("Vazgeç").clicked() {
                            self.confirm_delete = false;
                        }
                        let del_btn = egui::Button::new(
                            RichText::new("Sil").color(Color32::WHITE).strong(),
                        )
                        .fill(ACCENT_RED);
                        if ui.add(del_btn).clicked() {
                            self.confirm_delete = false;
                            let id = self.clip.id.clone();
                            // Windows'ta açık dosya tanıtıcısını serbest bırakmadan remove_file os error 32 verir.
                            self.media_cancel.store(true, Ordering::Release);
                            self.player.stop_for_file_op();
                            let remove_res = fs::remove_file(&self.clip.file_path);
                            match remove_res {
                                Ok(()) => {
                                    delete_clip_caches(&self.config, &id);
                                    self.teardown();
                                    outcome = EditorOutcome::ClipDeleted(id);
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                    delete_clip_caches(&self.config, &id);
                                    self.teardown();
                                    outcome = EditorOutcome::ClipDeleted(id);
                                }
                                Err(e) => {
                                    self.player.reload_current();
                                    outcome = EditorOutcome::Toast(format!(
                                        "Klip silinemedi: {e}"
                                    ));
                                }
                            }
                        }
                    });
                });
        }

        outcome
    }
}
