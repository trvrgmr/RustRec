# RustRec

Linux (Wayland/X11) ve Windows x64 için tamamen yerel (offline), hesapsız ve telemetrisiz anlık oyun klibi (instant replay) ve klip düzenleyici.

---

## Neden RustRec?

Piyasadaki oyun klibi araçlarının çoğu (Medal, SteelSeries Moments, ShadowPlay vb.) kullanıcıyı hesap açmaya veya buluta yüklemeye zorluyor, telemetri topluyor, ağır Electron/overlay katmanlarıyla arka planda gereksiz kaynak tüketiyor ya da Linux (özellikle Wayland ve Hyprland) tarafında eksik kalıyor.

**RustRec'in motivasyonu basit:** oyun oynarken arka planda sessizce son birkaç dakikayı tutmak, tek bir kısayolla kaydetmek, klipleri oyun adına göre otomatik klasörlemek ve Discord `< 10 MB` sınırına saniyeler içinde sığdırmak — hem de hiçbir sunucuya bağlanmadan, hesap istemeden ve Windows'ta DLL hatasıyla uğraştırmadan.

---

## Özellikler

- **Anlık Kayıt Tamponu (Instant Replay):**
  - **Linux:** `gpu-screen-recorder` replay buffer + PipeWire üzerinden oyun/masaüstü sesi ve mikrofon **ayrı ses kanallarında**.
  - **Windows:** FFmpeg DXGI (`ddagrab` / `gdigrab` yedeği, NVENC/AMF/QSV/x264) + WASAPI loopback/mikrofon 2 saniyelik MPEG-TS halka tamponu.
- **Otomatik Oyun Algılama ve Klasörleme:**
  - Aktif pencereyi ve çevrimdışı Steam kütüphanesini (`libraryfolders.vdf` / `appmanifest_*.acf`) okuyarak klipleri doğrudan `Videos/<ProgramAdı>/<ProgramAdı>-GG-AA-YY-SS-DD-SN.mp4` yoluna kaydeder (Linux'ta saat ayırıcısı `:`, Windows'ta dosya sistemi uyumlu ayırıcı).
  - Küçük resimler ve metadata klip klasörünü kirletmemek için önbellek dizininde tutulur.
- **Kütüphane ve Düzenleyici:**
  - 4 sütunlu tarih gruplu galeri, oyun adına göre arama/filtreleme, üzerine gelince (hover) önizleme şeridi ve toplu seçim.
  - Başlangıç/bitiş kırpma: hızlı kayıpsız (`-c copy`) veya hassas yeniden kodlama; oyun ve mikrofon ses düzeylerini ayrı ayrı ayarlama.
- **Tek Seferlik Discord (< 10 MB) Dışa Aktarım:**
  - Klibin süresine göre dinamik 2-pass sıkıştırma (gerekirse otomatik ölçekleme).
  - Kütüphanede yeni bir klip gibi yer kaplamayan geçici dosya üretir; sürükle-bırak veya panodan yapıştırma (`Ctrl+V`) ile doğrudan paylaşılır.
- **Global Kısayollar, Tepsi ve Bildirimler:**
  - Varsayılan kısayollar: `Alt+F10` (klip kaydet), `Alt+F9` (kaydı başlat/durdur).
  - Sistem tepsisi ikonu, özel bildirim sesi seçimi ve ayarlanabilir kayıt profili.
- **Gizlilik ve Sıfır Sürpriz:**
  - `Cargo.lock` içinde hiçbir HTTP, TLS veya telemetri crate'i yoktur.
  - Ayarlar yalnızca yerel `config.toml` dosyasında saklanır (`~/.config/rustrec/config.toml` veya `%APPDATA%\rustrec\config.toml`).
  - Windows sürümü `+crt-static` ve saf Rust `eframe`/`egui` (`glow`) ile derlenir; `VCRUNTIME140.dll`, `MSVCP140.dll` veya başka bir harici DLL gerektirmez.

---

## Kurulum

### Linux (GTK4 + Libadwaita + `libmpv`)

Gerekli araçlar: `gpu-screen-recorder`, `ffmpeg`, `ffprobe`, PipeWire, `gtk4`, `libadwaita-1`, `mpv`.

```bash
cargo build --release --workspace --exclude rustrec-gui-win
./assets/install.sh
rustrec-gui
```

Kaldırmak için (ayarlar ve klipler korunur):

```bash
./assets/uninstall.sh
```

### Windows x64 (Taşınabilir / Sıfır DLL)

Taşınabilir klasörde `rustrec-gui.exe`, `rustrec.exe`, statik `ffmpeg.exe` ve `ffprobe.exe` aynı dizinde bulunur. Kurulum gerekmez; doğrudan `rustrec-gui.exe` dosyasını çalıştırın.

> **SmartScreen notu:** Kod imzalama onayı tamamlanana kadar Windows ilk açılışta *"Bilinmeyen yayıncı"* uyarısı gösterebilir. **Ek bilgi → Yine de çalıştır** diyebilir veya ZIP dosyasını çıkarmadan önce PowerShell'de `Unblock-File .\rustrec-windows-x64.zip` çalıştırabilirsiniz.

Linux üzerinden `cargo-xwin` ile çapraz derlemek için:

```bash
rustup target add x86_64-pc-windows-msvc
cargo xwin build --release --target x86_64-pc-windows-msvc -p rustrec-cli -p rustrec-gui-win
```

---

## CLI ve Kısayollar

| Komut | Açıklama |
| :--- | :--- |
| `rustrec daemon` | Arka plan servisini başlatır |
| `rustrec start` / `stop` / `toggle` | Replay buffer kaydını kontrol eder |
| `rustrec save [--seconds N]` | Son `N` saniyeyi (veya tüm tamponu) kaydeder |
| `rustrec status [--json]` | Daemon ve kayıt durumunu gösterir |
| `rustrec list` | Klipleri programlara göre özetler |
| `rustrec reload` | `config.toml` dosyasını yeniden yükler |
| `rustrec shutdown` | Arka plan servisini temiz kapatır |
| `rustrec config-path` | Yapılandırma dosyasının yolunu yazdırır |

Hyprland / Sway gibi masaüstü yöneticilerinde kısayolu doğrudan `rustrec save` ve `rustrec toggle` komutlarına da bağlayabilirsiniz.

---

## Mimari

```text
crates/
├── core/          # config.toml, veri tipleri, adlandırma ve IPC şeması
├── recorder/      # Linux gpu-screen-recorder / Windows DXGI + WASAPI kayıt motoru
├── game-detect/   # Hyprland / Sway / X11 / Win32 pencere ve çevrimdışı Steam algılama
├── media/         # ffprobe, thumbnail, waveform, kütüphane, kırpma ve Discord export
├── daemon/        # IPC sunucusu, sistem tepsisi, bildirim ve global kısayollar
├── cli/           # rustrec CLI istemcisi
├── gui/           # Linux GTK4 + Libadwaita + libmpv arayüzü
└── gui-win/       # Windows saf Rust eframe/egui (glow) arayüzü
```

---

## Kod İmzalama ve Gizlilik

- Windows sürüm derlemeleri [GitHub Actions](.github/workflows/release-windows.yml) üzerinden doğrudan açık kaynak koddan üretilir.
- Ücretsiz kod imzalama başvurusu ve politikası: [CODE_SIGNING_POLICY.md](CODE_SIGNING_POLICY.md) (SignPath.io / SignPath Foundation).

## Lisans

[MIT](LICENSE-MIT) veya [Apache-2.0](LICENSE-APACHE) (`MIT OR Apache-2.0`)
