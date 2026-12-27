use std::sync::Arc;
use std::thread;

use ksni::menu::StandardItem;
use ksni::{Handle, Icon, MenuItem, ToolTip, Tray, TrayMethods};
use rustrec_core::RecorderState;

use crate::service::DaemonService;

pub const TRAY_ICON_SIZE: i32 = 24;

/// Programatik 24x24 ARGB32 sistem tepsisi ikonu üretir.
/// Kayıt aktifken kırmızı halka + nokta, pasifken gri/mavi halka çizer.
pub fn build_tray_icon(recording: bool) -> Icon {
    let size = TRAY_ICON_SIZE as usize;
    let mut data = Vec::with_capacity(size * size * 4);
    let center = (size as f32 - 1.0) / 2.0;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();

            let (a, r, g, b) = if dist <= 5.0 {
                if recording {
                    (255u8, 239u8, 68u8, 68u8) // Kırmızı kayıt noktası
                } else {
                    (255u8, 120u8, 144u8, 156u8) // Pasif nötr merkez
                }
            } else if (8.0..=10.5).contains(&dist) {
                if recording {
                    (255u8, 255u8, 120u8, 120u8) // Canlı kırmızı dış halka
                } else {
                    (255u8, 96u8, 125u8, 139u8) // Pasif dış halka
                }
            } else {
                (0u8, 0u8, 0u8, 0u8)
            };

            // StatusNotifierItem piksel sırası: ARGB (big-endian)
            data.extend_from_slice(&[a, r, g, b]);
        }
    }

    Icon {
        width: TRAY_ICON_SIZE,
        height: TRAY_ICON_SIZE,
        data,
    }
}

pub struct RustRecTray {
    service: Arc<DaemonService>,
}

impl Tray for RustRecTray {
    fn id(&self) -> String {
        rustrec_core::APP_NAME.to_string()
    }

    fn title(&self) -> String {
        rustrec_core::APP_DISPLAY_NAME.to_string()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        let (state, _, _) = self.service.status();
        let (manual_recording, _) = self.service.manual_status();
        let recording = matches!(state, RecorderState::Recording { .. }) || manual_recording;
        vec![build_tray_icon(recording)]
    }

    fn tool_tip(&self) -> ToolTip {
        let (state, replay_seconds, _) = self.service.status();
        let (manual_recording, _) = self.service.manual_status();
        let description = if manual_recording {
            "Uzun Kayıt Aktif".to_string()
        } else {
            match state {
                RecorderState::Recording { .. } => {
                    format!("Kayıt Aktif — son {replay_seconds} saniye hazır")
                }
                RecorderState::Starting => "Kayıt başlatılıyor…".to_string(),
                RecorderState::Error { message } => format!("Hata: {message}"),
                RecorderState::Stopped => "Hazır (kayıt durduruldu)".to_string(),
            }
        };
        ToolTip {
            title: rustrec_core::APP_DISPLAY_NAME.to_string(),
            description,
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let (state, replay_seconds, _) = self.service.status();
        let (manual_recording, _) = self.service.manual_status();
        let is_recording = matches!(state, RecorderState::Recording { .. });

        let status_label = if manual_recording {
            "Durum: Uzun Kayıt Aktif".to_string()
        } else {
            match state {
                RecorderState::Recording { .. } => {
                    format!("Durum: Kayıt Aktif ({replay_seconds} sn)")
                }
                RecorderState::Starting => "Durum: Başlatılıyor…".to_string(),
                RecorderState::Error { .. } => "Durum: Hata".to_string(),
                RecorderState::Stopped => "Durum: Durduruldu".to_string(),
            }
        };

        let toggle_label = if is_recording {
            "Kaydı Durdur".to_string()
        } else {
            "Kaydı Başlat".to_string()
        };

        let manual_label = if manual_recording {
            "Uzun Kaydı Bitir".to_string()
        } else {
            "Uzun Kaydı Başlat".to_string()
        };

        vec![
            StandardItem {
                label: status_label,
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Klip Kaydet".to_string(),
                enabled: is_recording,
                activate: Box::new(|tray: &mut Self| {
                    let svc = Arc::clone(&tray.service);
                    thread::spawn(move || {
                        if let Err(err) = svc.save_clip(None) {
                            tracing::error!(error = %err, "Tepsiden klip kaydedilemedi");
                        }
                    });
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: toggle_label,
                activate: Box::new(|tray: &mut Self| {
                    let svc = Arc::clone(&tray.service);
                    thread::spawn(move || {
                        if let Err(err) = svc.toggle_replay() {
                            tracing::error!(error = %err, "Tepsiden kayıt durumu değiştirilemedi");
                        }
                    });
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: manual_label,
                activate: Box::new(|tray: &mut Self| {
                    let svc = Arc::clone(&tray.service);
                    thread::spawn(move || {
                        if let Err(err) = svc.toggle_manual_record() {
                            tracing::error!(error = %err, "Tepsiden uzun kayıt durumu değiştirilemedi");
                        }
                    });
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Arayüzü Aç".to_string(),
                activate: Box::new(|tray: &mut Self| {
                    tray.service.open_gui();
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Çıkış".to_string(),
                activate: Box::new(|tray: &mut Self| {
                    let svc = Arc::clone(&tray.service);
                    thread::spawn(move || {
                        svc.request_shutdown();
                    });
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub async fn spawn_tray(service: Arc<DaemonService>) -> Option<Handle<RustRecTray>> {
    let tray = RustRecTray {
        service: Arc::clone(&service),
    };
    let rt_handle = tokio::runtime::Handle::current();
    match tray.assume_sni_available(true).spawn().await {
        Ok(handle) => {
            let update_handle = handle.clone();
            service.set_tray_notifier(Box::new(move || {
                let h = update_handle.clone();
                rt_handle.spawn(async move {
                    let _ = h.update(|_| {}).await;
                });
            }));
            tracing::info!("Sistem tepsisi başlatıldı");
            Some(handle)
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "Sistem tepsisi başlatılamadı (StatusNotifierWatcher bulunamadı)"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_tray_icon_has_expected_dimensions_and_differs_by_state() {
        let active = build_tray_icon(true);
        let idle = build_tray_icon(false);
        let expected_len = (TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4) as usize;
        assert_eq!(active.width, TRAY_ICON_SIZE);
        assert_eq!(active.height, TRAY_ICON_SIZE);
        assert_eq!(active.data.len(), expected_len);
        assert_eq!(idle.data.len(), expected_len);
        assert_ne!(active.data, idle.data);
    }
}
