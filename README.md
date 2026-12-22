# RustRec

Linux (Wayland ve X11 uyumlu) için tamamen yerel (offline), hesapsız ve telemetrisiz oyun klibi (instant replay) masaüstü uygulaması.

Arka planda `gpu-screen-recorder` replay buffer modunu yönetir, PipeWire üzerinden oyun/masaüstü sesi ve mikrofonu **ayrı ses kanallarında** kaydeder, aktif oyun/program adına göre klasörler ve GTK4 + Libadwaita + gömülü `libmpv` arayüzüyle önizleme, kırpma ve Discord (< 10 MB) dışa aktarma sağlar.

---

## Özellikler

- **Replay Buffer Daemon:** 60/120/300 sn (veya `2..=86400` sn) tampon, 30/60/120 FPS, dinamik GPU codec keşfi (H.264 / HEVC / AV1), RAM veya disk tamponu.
- **Çoklu Ses Kanalı:** PipeWire üzerinden oyun/masaüstü sesi ve mikrofon ayrı `-a` kanallarında.
- **Global Kısayollar & Sistem Tepsisi:**
  - `ksni` (StatusNotifierItem) tepsi ikonu (kayıt aktif/pasif durumu, Klip Kaydet, Başlat/Durdur, Arayüzü Aç, Çıkış).
  - Wayland (`xdg-desktop-portal` GlobalShortcuts) ve X11 (`x11rb` `GrabKey`).
  - Masaüstü ortamı kısayol yöneticilerine doğrudan bağlanabilen CLI (`rustrec save`).
- **Oyun / Program Algılama & Klasörleme:**
  - Hyprland (`hyprctl`), Sway (`swaymsg`) ve X11 (`x11rb`) aktif pencere algılama.
  - `/proc/<pid>/environ` ve yerel Steam `libraryfolders.vdf` / `appmanifest_<id>.acf` üzerinden tamamen çevrimdışı oyun adı çözümleme.
  - Klipler doğrudan `~/Videos/<ProgramAdı>/<ProgramAdı>-GG-AA-YY.mp4` yoluna kaydedilir (aynı gün çakışmalarında `_2`, `_3` eklenir).
  - Metadata ve küçük resimler klip klasörlerini temiz tutmak için `~/.cache/rustrec/` içinde tutulur.
- **Gömülü Oynatıcı & Düzenleyici:**
  - `libmpv` + `gtk4::GLArea` ile donanım destekli önizleme, çoklu ses kanalı miks/tekil seçimi ve A-B döngü.
  - Başlangıç/bitiş kırpma zaman çizelgesi: hızlı kayıpsız (`-c copy`) veya hassas yeniden kodlama (ayrı ses / stereo miks).
  - **Discord (< 10 MB):** Süreye göre dinamik bitrate hesaplama (`9.5 MB` hedef), uzun kliplerde otomatik 720p/480p 30fps ölçekleme, 2-pass H.264 + tek stereo AAC ve `+faststart`.

## Gizlilik Garantisi

- Hiçbir harici sunucuya bağlantı, hesap sistemi, güncelleme kontrolü veya telemetri yoktur.
- `Cargo.lock` içinde hiçbir HTTP, TLS veya analitik crate'i bulunmaz.
- Tüm ayarlar yalnızca `~/.config/rustrec/config.toml` içinde tutulur.

---

## Sistem Gereksinimleri

- `gpu-screen-recorder` (replay buffer & `--ipc` destekli, önerilen ≥ 6.x)
- `ffmpeg` ve `ffprobe` (≥ 8.1 önerilir; çökme korumalı hybrid fragmented `.mp4`)
- PipeWire
- GTK4 (`gtk4`), Libadwaita (`libadwaita-1`), `libmpv` (`mpv`), `EGL`, `GL` geliştirme kütüphaneleri

## Derleme ve Kurulum

```bash
cd rustrec
cargo build --release --workspace --offline
./assets/install.sh
```

`install.sh` root/sudo gerektirmez; ikilileri `~/.local/bin/`, başlatıcıyı `~/.local/share/applications/`, ikonu `~/.local/share/icons/hicolor/scalable/apps/` ve servis şablonunu `~/.config/systemd/user/` altına kurar.

Arka plan servisini oturumla başlatmak için:

```bash
systemctl --user daemon-reload
systemctl --user enable --now rustrec.service
```

Kaldırmak için (ayarlar ve klipler korunur):

```bash
./assets/uninstall.sh
```

---

## Kullanım

### Arayüz

```bash
rustrec-gui
```

Daemon kapalıyken arayüzdeki **Başlat** butonuna bastığınızda `rustrec daemon` otomatik başlatılır.

### CLI Komutları

| Komut | Açıklama |
| :--- | :--- |
| `rustrec daemon [--autostart]` | Arka plan servisini başlatır |
| `rustrec start` / `stop` / `toggle` | Replay buffer kaydını kontrol eder |
| `rustrec save [--seconds N]` | Son `N` saniyeyi (veya tüm tamponu) klip olarak kaydeder |
| `rustrec status [--json]` | Daemon ve kayıt durumunu gösterir |
| `rustrec list` | Klipleri programlara göre özetler |
| `rustrec reload` | `~/.config/rustrec/config.toml` ayarlarını yeniler |
| `rustrec shutdown` | Arka plan servisini temiz kapatır |
| `rustrec config-path` | Yapılandırma dosyasının yolunu yazdırır |

### Kısayol Bağlama Örnekleri

**Hyprland (`~/.config/hypr/hyprland.conf`):**

```ini
bind = ALT, F10, exec, rustrec save
bind = ALT, F9, exec, rustrec toggle
```

**Sway (`~/.config/sway/config`):**

```text
bindsym Mod1+F10 exec rustrec save
bindsym Mod1+F9 exec rustrec toggle
```

**KDE / X11:** Masaüstü özel kısayol ayarlarından komut olarak `rustrec save` ekleyin (X11'de daemon `GrabKey` ile doğrudan da dinler).

---

## Yapılandırma (`~/.config/rustrec/config.toml`)

- `[general]`: `clips_dir` (varsayılan `~/Videos`), `thumbnail_cache_dir`, `temp_dir`, `notifications_enabled`, `autostart_replay`
- `[recorder]`: `replay_seconds`, `fps`, `resolution`, `codec`, `container`, `quality`, `replay_storage` (`ram` / `disk`), `capture_target`, `record_cursor`, `restart_replay_on_save`
- `[audio]`: `desktop` ve `microphone` kanalları, `audio_codec`, `audio_bitrate_kbps`
- `[hotkeys]`: `save_clip` (`Alt+F10`), `toggle_replay` (`Alt+F9`)
- `[naming]`: `date_separator` (`"-"` veya `"."`; Linux'ta `/` dosya adında kullanılamaz)
- `[export]`: `discord_target_mb` (`9.5`), `discord_audio_kbps` (`96`)

---

## Modüler Mimari

```text
crates/
├── core/          # config.toml, ortak veri tipleri, adlandırma ve NDJSON IPC şeması
├── recorder/      # gpu-screen-recorder süreç yönetimi, keşif, GSR IPC & SIGUSR1
├── game-detect/   # Hyprland / Sway / X11 pencere algılama & çevrimdışı Steam çözümü
├── media/         # ffprobe, thumbnail, kütüphane tarama, kırpma & 2-pass Discord export
├── daemon/        # Unix socket IPC sunucusu, ksni tepsi, bildirim & global kısayollar
├── cli/           # rustrec CLI istemcisi
└── gui/           # GTK4 + Libadwaita arayüz, gömülü libmpv oynatıcı & kırpma çizelgesi
```
