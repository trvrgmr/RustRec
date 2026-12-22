# RustRec (`rustrec`) — Geliştirme Planı (`phases.md`)

Bu doküman, Linux (Wayland ve X11 uyumlu) için Medal / ShadowPlay / Lapse benzeri, tamamen yerel (offline), hesapsız ve telemetrisiz oyun klibi uygulamasının adım adım geliştirme planıdır.

---

## 1. Proje Özeti ve Temel İlkeler

- **Proje Adı:** `rustrec` (arayüz başlığı: `RustRec` — ileride değiştirilebilir)
- **Hedef:** Arka planda `gpu-screen-recorder` replay buffer modunu yöneten, düşük kaynak tüketimli, modern arayüzlü bir instant replay masaüstü uygulaması.
- **Tamamen Çevrimdışı & Gizli:** Hiçbir harici sunucuya bağlantı, hesap sistemi, analitik veya telemetri bulunmaz.
- **Yapılandırma Yolu:** `~/.config/rustrec/config.toml`
- **Varsayılan Klip Dizini ve Adlandırma:**
  - `~/Videos/<ProgramAdı>/<ProgramAdı>-GG-AA-YY.mp4` *(ayarlanabilir)*
  - Linux dosya sisteminde `/` karakteri klasör ayırıcısı olduğu için dosya adında kullanılamaz; bu yüzden `GG/AA/YY` yerine varsayılan ayırıcı `-` (`programadı-GG-AA-YY.mp4`) kullanılır (`config.toml` üzerinden ör. `.` olarak değiştirilebilir).
  - Aynı gün aynı programdan birden fazla klip alınırsa çakışmayı önlemek için `_2`, `_3`, ... son eki eklenir.
- **Ses Mimarisi:** PipeWire üzerinden oyun/masaüstü sesi ve mikrofon ayrı ses kanallarında kaydedilir.

---

## 2. Sistem Ortamı Analizi (Doğrulanan Mevcut Kurulum)

| Kategori | Tespit Edilen | Durum / Not |
| :--- | :--- | :--- |
| **OS & Çekirdek** | CachyOS Linux (Arch tabanlı), Kernel `6.18.68-1-cachyos-lts` | ✅ Uyumlu |
| **Oturum** | Wayland (`Hyprland`), `x11 1.8.14` dev kütüphanesi kurulu | ✅ Wayland + X11 hedefi destekleniyor |
| **GPU** | Hibrit Intel 11. Nesil UHD Graphics + NVIDIA GeForce RTX 3050 Ti Mobile (`GA107M`) | ⚠️ Codec desteği (H.264/HEVC/AV1) sabit kodlanmayacak; `gpu-screen-recorder --info` çıktısından dinamik tespit edilecek |
| **Derleme Araçları** | `rustc 1.99.1`, `cargo 1.99.1`, `gcc`, `clang`, `pkg-config`, `cmake`, `ninja` | ✅ Hazır |
| **Kayıt Motoru** | `gpu-screen-recorder 6.2.3` + `gsr-kms-server` + `gsr-cli` | ✅ KMS/DRM ve portal yakalama, `SIGUSR1`, `-ipc` ve `-sc` kancası, çoklu `-a` ses kanalı destekli |
| **Video İşleme** | `ffmpeg` / `ffprobe` `n9.1` | ✅ FFmpeg ≥ 8.1 sayesinde `.mp4` *hybrid fragmented* modda çökme korumalı kayıt |
| **Ses Sistemi** | PipeWire `1.6.12` (`pw-cli`, `wpctl`, `pactl`) | ✅ Hazır |
| **Desktop Portalları** | `hyprland.portal`, `gtk.portal`, `kde.portal` | ✅ GlobalShortcuts / portal desteği için uygun |
| **UI & Medya Küt.** | `gtk4 4.24.2`, `libadwaita-1 1.10.0`, `mpv` (`libmpv 2.6.0`), `gstreamer-1.0 1.28.10` | ✅ Hazır |

### Tespit Edilen Eksikler ve Çözüm Stratejisi

| Eksik | Etki | Çözüm |
| :--- | :--- | :--- |
| `xdotool` kurulu değil | X11 aktif pencere algılama | Harici CLI yerine doğrudan Rust `x11rb` crate'i ile sıfır ek sistem bağımlılığıyla X11 pencere/PID algılama yapılacak. |
| `gtk4paintablesink` (`gtk4-media-gstreamer`) kurulu değil | GTK4 içinde yerleşik GStreamer video widget'ı yok | Sistemde hazır kurulu olan **`libmpv` (`mpv 2.6.0`) + `gtk4::GLArea`** kullanılacak (donanım hızlandırmalı decode, kare hassasiyetinde seek, A-B kırpma önizlemesi ve çoklu ses kanalı yönetimi). |
| `swaymsg`, `kdotool`, `qdbus` kurulu değil | Diğer Wayland masaüstleri | Öncelik Hyprland (`hyprctl`) ve X11 (`x11rb`); diğer masaüstleri için ortamda varsa `swaymsg`/`kdotool` çağrısı ve güvenli fallback (`Desktop`) sağlanacak. |

---

## 3. Teknoloji Seçimi ve Modüler Mimari

### Arayüz Tercihi: **Rust + GTK4 + Libadwaita (`gtk4-rs`)**

- **Neden Slint değil?** Yerleşik video oynatıcı widget'ı yok; ses/video senkronizasyonu ve GL doku köprüsü manuel bakım maliyeti getiriyor.
- **Neden Tauri değil?** WebKitGTK, Wayland + hibrit NVIDIA sistemlerde donanım video oynatma/DMA-BUF sorunlarına açık ve oyun sırasında gereksiz RAM (~150–300 MB) tüketiyor.
- **Neden GTK4 + Libadwaita?** Sistemde hazır kurulu (`gtk4 4.24.2`, `libadwaita-1 1.10.0`), yerel Wayland ve X11 desteği var, çok düşük bellek izine sahip ve `libmpv` + `gtk4::GLArea` ile doğal donanım destekli video önizleme sağlıyor.

### Cargo Workspace Yapısı

```text
rustrec/
├── Cargo.toml
├── phases.md
├── crates/
│   ├── core/          # Config (config.toml), ortak veri modelleri, adlandırma, IPC mesaj şeması
│   ├── recorder/      # gpu-screen-recorder yönetimi, PipeWire çoklu ses, cihaz/codec keşfi
│   ├── game-detect/   # Aktif pencere algılama + offline Steam App ID & oyun adı çözümleme
│   ├── media/         # ffprobe metadata, ffmpeg thumbnail, kırpma ve Discord (<10 MB) export
│   ├── daemon/        # Arka plan servisi, Unix socket IPC, tray (ksni), global kısayollar
│   ├── cli/           # Hafif CLI istemcisi (start/stop/save/status/daemon/internal-post-save)
│   └── gui/           # GTK4 + Libadwaita galeri, ayarlar, libmpv oynatıcı & kırpma arayüzü
├── assets/            # Uygulama ikonu, .desktop dosyası, systemd --user servis şablonu
└── README.md
```

| Crate | Sorumluluk |
| :--- | :--- |
| `crates/core` (`rustrec-core`) | `config.toml` şeması, atomik okuma/yazma, adlandırma (`<ProgramAdı>-GG-AA-YY.mp4`), ortak tipler (`ClipMetadata`, `GameInfo`, `RecorderState`), IPC istek/yanıt tipleri. |
| `crates/recorder` (`rustrec-recorder`) | `gpu-screen-recorder` süreç yönetimi, argüman üretici, çoklu PipeWire ses kanalı (`-a`), cihaz/monitör/codec keşfi, `SIGUSR1` + `-sc`/`-ipc` ile kaydedilen dosya yolunu yakalama. |
| `crates/game-detect` (`rustrec-game-detect`) | Aktif pencere algılama (`hyprctl`, X11 `x11rb`, Sway/KWin/fallback) + `/proc/<pid>/environ` `SteamAppId` ve yerel `appmanifest_<id>.acf` üzerinden tamamen çevrimdışı oyun adı çözümleme. |
| `crates/media` (`rustrec-media`) | `ffprobe` metadata okuma, `ffmpeg` otomatik thumbnail üretimi, kırpma (trim) ve "Discord için küçült (< 10 MB)" bitrate hesaplama + 2-pass dışa aktarma motoru. |
| `crates/daemon` (`rustrec-daemon`) | Arka plan servisi, Unix domain socket IPC (`$XDG_RUNTIME_DIR/rustrec/daemon.sock`), sistem tepsisi (`ksni` StatusNotifierItem — Wayland & X11 uyumlu), masaüstü bildirimleri, Global Kısayollar (Wayland `ashpd` `xdg-desktop-portal` GlobalShortcuts + X11 `x11rb` `GrabKey`). |
| `crates/cli` (`rustrec-cli`) | Hafif CLI istemcisi (`start`, `stop`, `save`, `status`, `daemon`, `internal-post-save`) — Hyprland `bind`, Sway, KDE, i3 gibi masaüstü kısayol yöneticilerine doğrudan bağlanabilir. |
| `crates/gui` (`rustrec-gui`) | GTK4 + Libadwaita masaüstü arayüzü (oyun filtreli galeri, `libmpv` oynatıcı, kırpma zaman çizelgesi, Discord dışa aktarma, ayarlar). |

---

## 4. Geliştirme Fazları

### Faz 0 — Proje İsimlendirme, Workspace İskeleti ve Yapılandırma (`crates/core`)

- **Hedef:** Modüler Cargo workspace yapısını kurmak ve tüm ayarların saklandığı `config.toml` altyapısını oluşturmak.
- **Yapılacaklar:**
  - [x] Uygulama ve klasör adını netleştir (`rustrec`).
  - [x] Cargo workspace kök `Cargo.toml` ve alt crate iskeletlerini oluştur.
  - [x] `config.toml` şemasını tanımla (replay süresi, çözünürlük, FPS, codec, kalite modu, buffer depolama `ram`/`disk`, kayıt klasörü, oyun ve mikrofon ses kaynakları, yakalama hedefi, kısayol, tarih ayırıcısı).
  - [x] `~/.config/rustrec/config.toml` için varsayılan üretim ve atomik okuma/yazma (temp dosyaya yaz + rename) mantığını uygula.
  - [x] Ortak veri tiplerini (`ClipMetadata`, `GameInfo`, `RecorderState`, `IpcRequest`, `IpcResponse`) ve klip adlandırma yardımcılarını (`<ProgramAdı>-GG-AA-YY.mp4`, çakışmada `_2`, `_3`) tanımla.
  - [x] Yapılandırma, adlandırma ve IPC serileştirme için birim testlerini yaz.
- **Üretilecek Dosyalar / Modüller:**
  - `Cargo.toml`, `.gitignore`, `crates/core/src/{lib.rs,error.rs,types.rs,naming.rs,config.rs,ipc.rs}`
- **Doğrulama / Tamamlanma Kriteri (DoD):**
  - `cargo test --workspace --offline` ve `cargo clippy --workspace --all-targets --offline -- -D warnings` hatasız/uyarısız geçer; varsayılan `config.toml` oluşturulup tekrar okunduğunda tüm alanlar kayıpsız döner.

---

### Faz 1 — Çekirdek Kayıt Motoru (`crates/recorder`)

- **Hedef:** `gpu-screen-recorder`'ı güvenilir biçimde replay buffer modunda başlatmak, durdurmak, çoklu ses kanalıyla kaydetmek ve kaydedilen dosyanın kesin yolunu yakalamak.
- **Yapılacaklar:**
  - [x] `gpu-screen-recorder --info` (önbellekli), `--list-monitors`, `--list-audio-devices` ve `--list-application-audio` çıktı ayrıştırıcılarını yaz.
  - [x] Replay buffer argüman üreticisini yaz: süre (`-r 60|120|300`), çözünürlük (`-s`), FPS (`-f 30|60`), codec (`-k h264|hevc|av1`), buffer depolama (`-replay-storage ram|disk`), yakalama hedefi (`screen`, `<monitor>`, `portal`).
  - [x] Çoklu PipeWire ses kanalı desteği ekle (oyun/masaüstü ve mikrofon için ayrı `-a` bayrakları).
  - [x] Replay buffer sürecini başlatma, izleme ve temiz kapatma (`SIGINT`) mantığını uygula.
  - [x] `SIGUSR1` ile anlık klip kaydetme ve `-sc` post-save kancası (veya `-ipc` Unix socket protokolü) ile kaydedilen dosyanın kesin yolunu yakalama mekanizmasını kur.
  - [x] Argüman üretici ve keşif ayrıştırıcıları için birim testleri yaz.
- **Üretilecek Dosyalar / Modüller:**
  - `crates/recorder/src/{lib.rs,args.rs,discover.rs,process.rs}`
- **Doğrulama / Tamamlanma Kriteri (DoD):**
  - Gerçek bir replay buffer oturumu başlatılıp `SIGUSR1` ile klip diske yazılır; `ffprobe` çıktısında videonun oynatılabilir olduğu ve **2 ayrı ses kanalına** (oyun/masaüstü + mikrofon) sahip olduğu doğrulanır.

---

### Faz 2 — Oyun Algılama, Klasörleme ve Medya Motoru (`crates/game-detect` & `crates/media`)

- **Hedef:** Kaydedilen klibin o anki programa/oyuna göre klasörlenmesi, çevrimdışı Steam oyun adının çözülmesi, metadata çıkarımı ve otomatik thumbnail üretimi.
- **Yapılacaklar:**
  - [x] Aktif pencere algılama adaptörlerini yaz: Hyprland (`hyprctl activewindow -j`), X11 (`x11rb`), Sway/KDE (varsa) ve güvenli fallback (`Desktop`).
  - [x] `/proc/<pid>/environ` içinden `SteamAppId` okuma ve yerel Steam `libraryfolders.vdf` + `appmanifest_<id>.acf` dosyalarından çevrimdışı oyun adı çözümleme.
  - [x] Dosya/klasör adı temizleme ve klipleri `~/Videos/<ProgramAdı>/<ProgramAdı>-GG-AA-YY.mp4` altına atomik taşıma (çakışma korumalı: `_2`, `_3`).
  - [x] Klip başına yan metadata/indeks dosyası (program/oyun adı, Steam App ID, süre, çözünürlük, ses kanalları, thumbnail yolu) yapısını oluştur.
  - [x] `ffprobe` metadata ayrıştırıcısını ve `ffmpeg` otomatik thumbnail üreticisini uygula.
  - [x] Oyun algılama ayrıştırıcıları, klasörleme ve `ffprobe`/thumbnail akışı için testler yaz.
- **Üretilecek Dosyalar / Modüller:**
  - `crates/game-detect/src/{lib.rs,window.rs,hyprland.rs,x11.rs,steam.rs}`
  - `crates/media/src/{lib.rs,probe.rs,thumbnail.rs,library.rs}`
- **Doğrulama / Tamamlanma Kriteri (DoD):**
  - Birim testleri geçer; örnek veya gerçek bir klip aktif pencereye göre `~/Videos/<ProgramAdı>/` altına taşınır, `ffprobe` metadata'sı okunur ve otomatik `.jpg`/`.png` thumbnail üretilir.

---

### Faz 3 — Arka Plan Daemon, IPC, CLI, Sistem Tepsisi ve Global Kısayollar (`crates/daemon` & `crates/cli`)

- **Hedef:** Arka planda kesintisiz çalışan servis, CLI/IPC kontrolü, Wayland/X11 uyumlu sistem tepsisi ve global kısayol tetiklemesi.
- **Yapılacaklar:**
  - [x] Unix domain socket IPC sunucusunu kur (`$XDG_RUNTIME_DIR/rustrec/daemon.sock`).
  - [x] CLI komutlarını uygula: `daemon`, `start`, `stop`, `save`, `status`, `internal-post-save`.
  - [x] `ksni` (StatusNotifierItem) ile sistem tepsisi ekle: kayıt aktif/pasif durum ikonu, "Klip Kaydet", "Kaydı Başlat/Durdur", "Arayüzü Aç", "Çıkış".
  - [x] Klip kaydedildiğinde veya hata oluştuğunda masaüstü bildirimi gönder.
  - [x] Global kısayol desteği: Wayland için `xdg-desktop-portal` GlobalShortcuts (`ashpd`), X11 için `GrabKey` (`x11rb`) ve masaüstü kısayol yöneticileri için CLI fallback (`rustrec save`).
  - [x] `systemd --user` servis dosyası şablonunu oluştur.
- **Üretilecek Dosyalar / Modüller:**
  - `crates/daemon/src/{lib.rs,server.rs,tray.rs,hotkeys_wayland.rs,hotkeys_x11.rs,notify.rs}`
  - `crates/cli/src/main.rs`
  - `assets/rustrec.service`
- **Doğrulama / Tamamlanma Kriteri (DoD):**
  - Daemon arka planda çalışırken CLI (`save`), sistem tepsisi menüsü ve global kısayol ile uçtan uca klip kaydı tetiklenir; klip ilgili program klasörüne kaydedilir ve thumbnail + bildirim üretilir.

---

### Faz 4 — GTK4 + Libadwaita Arayüz ve Klip Kütüphanesi (`crates/gui`)

- **Hedef:** Programlara/oyunlara göre filtrelenebilir galeri ve kayıt ayarlarını yöneten modern, yerel masaüstü arayüzünü bağlamak.
- **Yapılacaklar:**
  - [x] `AdwApplicationWindow` + `AdwNavigationSplitView` ana yerleşimini kur.
  - [x] Sol kenar çubuğuna program/oyun listesi filtreleri ve canlı kayıt durumu kontrolünü ("Başlat / Durdur / Klip Kaydet") ekle.
  - [x] Sağ alana thumbnail tabanlı galeri kartları, arama ve sıralama (tarih, süre, boyut) ekle.
  - [x] `AdwPreferencesDialog` ayarlar ekranını oluştur: replay süresi, çözünürlük, FPS, sistemin desteklediği codec'ler, buffer tipi (`ram`/`disk`), kayıt klasörü, ayrı oyun + mikrofon ses kaynağı seçimi, tarih ayırıcısı, kısayol bilgisi.
  - [x] GUI ile daemon arasında canlı IPC bağlantısı kur (yeni klip kaydedildiğinde galeri otomatik yenilenir).
- **Üretilecek Dosyalar / Modüller:**
  - `crates/gui/src/{main.rs,app.rs,window.rs,gallery.rs,preferences.rs,ipc_client.rs}`
- **Doğrulama / Tamamlanma Kriteri (DoD):**
  - Arayüz üzerinden kayıt başlatılıp durdurulur, ayarlar `config.toml` dosyasına kaydedilir ve yeni klipler program filtresiyle galeride anında görünür.

---

### Faz 5 — Gömülü Video Oynatıcı, Kırpma (Trim) ve Discord (< 10 MB) Dışa Aktarma

- **Hedef:** Uygulama içinden klip önizleme, zaman aralığı kırpma ve Discord uyumlu (< 10 MB) dışa aktarma akışını tamamlamak.
- **Yapılacaklar:**
  - [x] `gtk4::GLArea` + `libmpv` gömülü oynatıcı bileşenini yaz (oynat/duraklat, zaman çubuğu, ses düzeyi, çoklu ses kanalı seçimi/miksleme, A-B döngü önizleme).
  - [x] Kırpma zaman çizelgesini (başlangıç/bitiş işaretçileri) ekle.
  - [x] `crates/media` içine `ffmpeg` kırpma motorunu ekle: hızlı kayıpsız (`-c copy`) ve hassas (yeniden kodlamalı) mod.
  - [x] "Discord için Küçült (< 10 MB)" dışa aktarma motorunu ekle:
    - Süreye göre dinamik video bitrate hesaplama (hedef güvenlik payı: **9.5 MB**).
    - Uzun kliplerde otomatik 720p / 30fps ölçekleme.
    - 2-pass H.264 + AAC stereo (ayrı oyun ve mikrofon ses kanallarını tek stereo kanala miksleme).
    - Web/Discord hızlı oynatma için `-movflags +faststart`.
  - [x] Arayüzde asenkron dışa aktarma ilerleme çubuğu ve iptal desteği ekle.
- **Üretilecek Dosyalar / Modüller:**
  - `crates/media/src/{trim.rs,discord.rs}`
  - `crates/gui/src/{player.rs,editor.rs,export_dialog.rs}`
- **Doğrulama / Tamamlanma Kriteri (DoD):**
  - Bir klip kırpılıp "Discord için Küçült" ile dışa aktarılır; `ffprobe` ve dosya boyutu kontrolüyle çıktının **< 10 MB**, H.264 + tek stereo AAC sesli `.mp4` olduğu doğrulanır.

---

### Faz 6 — Paketleme, Gizlilik Denetimi ve Cilalama

- **Hedef:** Uygulamayı günlük kullanıma hazır, tamamen offline ve dayanıklı hale getirmek.
- **Yapılacaklar:**
  - [x] `Cargo.lock` bağımlılıklarını ağ/telemetri kütüphanesi açısından denetle ve çevrimdışı davranışı doğrula.
  - [x] `.desktop` dosyası, uygulama ikonu ve `systemd --user` kurulum/kaldırma adımlarını tamamla.
  - [x] `README.md` yaz (kurulum, Hyprland/Wayland/X11 kısayol bağlama örnekleri, yapılandırma açıklamaları).
  - [x] Hibrit Intel/NVIDIA GPU ve kenar durum testlerini yap: disk dolu, `gpu-screen-recorder` beklenmedik kapanması, odak dışı/tam ekran olmayan pencere, eksik ses cihazı.
- **Üretilecek Dosyalar / Modüller:**
  - `assets/rustrec.desktop`, `assets/icon.svg`, `README.md`
- **Doğrulama / Tamamlanma Kriteri (DoD):**
  - Temiz kurulumda uygulama `.desktop` ve `systemd --user` üzerinden sorunsuz açılır, ağ bağlantısı olmadan tüm özellikler çalışır ve kenar durumlar çökmeden kullanıcıya anlaşılır hata bildirir.
