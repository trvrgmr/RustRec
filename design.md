# RustRec Tasarım Sistemi (`design.md`)

Bu doküman, RustRec'in **Linux (GTK4 / Libadwaita)** ve **Windows (`egui`)** arayüzlerinde kullanılan ana kütüphane tabanlı koyu tema renklerini, bileşen kurallarını ve Türkçe yerelleştirme sözlüğünü tanımlar.

---

## 1. Renk Paleti (Nötr Koyu Antrasit — Kütüphane Teması)

Ana pencere ve tüm diyaloglar **mavi/lacivert tonlu değil**, Libadwaita koyu temasıyla uyumlu nötr koyu antrasit tonlarını kullanır. `#0d0f12` gibi saf siyaha yakın yüzeyler yalnızca **video oynatıcı ve küçük resim çerçeveleri** içindir; ayar pencereleri veya kart arka planları için kullanılmaz.

| Rol | Linux (GTK4 / Libadwaita) | Windows (`egui`) | Kullanım |
| --- | --- | --- | --- |
| Derin Tuval / Görünüm | `var(--view-bg-color)` | `#1d1d20` | Galeri arka planı, kaydırılabilir alanlar |
| Pencere Yüzeyi | `var(--window-bg-color)` | `#222226` | Ana pencere, üst bar |
| Diyalog / Panel Yüzeyi | `var(--window-bg-color)` | `#26262b` | Ayarlar penceresi, yan paneller |
| Yükseltilmiş Kart | `alpha(currentColor, 0.045)` | `#2e2e33` | Ayar kartları, grup kapsayıcıları |
| Kart Üzerinde (Hover) | `alpha(currentColor, 0.08)` | `#36363c` | İkincil butonlar, kart hover durumu |
| Gömülü Kontrol / Giriş | `var(--view-bg-color)` | `#1a1a1d` | Keycap rozetleri, segment rayı, bilgi rozeti |
| Medya Küçük Resim Çerçevesi | `#14171c` | `#14171c` | Klip kartı thumbnail arka planı |
| Video Oynatıcı Sahnesi | `#0d0f12` | `#0d0f12` | Yalnızca düzenleyici video sahnesi |
| İnce Kenarlık | `alpha(currentColor, 0.08)` | `#38383e` | Kart sınırları, satır ayırıcı çizgiler |
| Güçlü Kenarlık | `alpha(currentColor, 0.16)` | `#4a4a52` | Tuş rozetleri, ikincil buton kenarlıkları |
| Birincil Metin | `var(--window-fg-color)` | `#f5f5f7` | Başlıklar, ayar adları |
| İkincil Metin | `alpha(currentColor, 0.65)` | `#a0a0ab` | Açıklamalar, alt başlıklar |
| Birincil Vurgu Üstü Metin | `var(--accent-fg-color)` | `#ffffff` | Kaydet butonu, aktif segment yazısı |
| Teal Vurgu Üstü Metin | `#071214` | `#071214` | Teal seçili yüzey üstü ikon/metin |

### Vurgu ve Anlamsal Renkler

| Rol | Linux | Windows | Kullanım |
| --- | --- | --- | --- |
| Birincil Etkileşim Vurgusu | `var(--accent-bg-color)` | `#3584e4` | Ana butonlar (`Kaydet ve Uygula`), anahtarlar (switch), aktif segment seçimleri, sekme vurgusu, sekme özet şeridi |
| Seçim ve Zaman Çizelgesi Vurgusu | `#2dd4bf` | `#2dd4bf` | Hover önizleme çubuğu, kırpma tutamaçları, seçili klip çerçevesi, kısa HUD noktası (diyalog CTA butonlarında kullanılmaz) |
| Kayıt Kırmızısı | `#e04f4f` | `#e04f4f` | Aktif kayıt noktası, silme/sıfırlama uyarıları |
| Çevrimdışı Kehribar | `#d19a45` | `#d19a45` | Servis kapalı durum göstergesi |
| Favori Altın | `#f5b942` | `#f5b942` | Favori yıldızı |
| Discord Mavisi | `#5865f2` | `#5865f2` | Discord (< 10 MB) dışa aktarım eylemleri |

---

## 2. Tipografi, Boşluk ve Köşe Yuvarlaklıkları

- **Yazı Boyutları:**
  - Pencere başlığı: `20px`, kalın (`700`)
  - Bölüm etiketi (kart dışı eyebrow): `11.5px`, kalın (`700`), `letter-spacing: 0.4px`, soluk
  - Kart/satır başlığı: `13px`, yarı kalın (`600`–`700`)
  - Açıklama / alt başlık: `11.5px`–`12px`, ikincil metin rengi
  - Sayısal değerler (süre, FPS, boyut): `tabular-nums`
  - Kısayol rozetleri (keycap) ve dosya yolları: `monospace`
- **Köşe Yuvarlaklıkları:**
  - Ayar kartları: `12px`
  - Sekme özet şeridi (banner): `10px`
  - Klip kartları ve standart butonlar: `8px`
  - Keycap ve bilgi rozetleri: `6px`
  - Hap butonlar, sekme pill'leri ve segment kontrolleri: `999px` (tam yuvarlak)
- **İç Boşluklar:**
  - Diyalog başlığı: `18px 22px 10px 22px`
  - Sekme gövdesi: `16px 22px 22px 22px`
  - Ayar satırı: `12px 18px`
  - Sekme özet kartı: `12px 16px`

---

## 3. Bileşen Kuralları

- **Sol kenar çubuğu yoktur.** Navigasyon üst çubuk ve yatay sekme pill'leri üzerinden yapılır.
- **Ayarlar penceresi düzeni:**
  1. Üst başlık: `Ayarlar` + kısa açıklama; sağda `Vazgeç` ve birincil vurgulu `Kaydet ve Uygula` pill butonu.
  2. Yatay 5 kategori sekme çubuğu (`Kayıt`, `Ses`, `Kısayollar`, `Bildirim ve Dışa Aktarım`, `Depolama ve Gelişmiş`).
  3. **Sekme özet kartı (banner):** Her sekmenin en üstünde ayrı bir kart olarak yer alır. Sol kenarda `3px` birincil vurgu çizgisi ve hafif renklendirilmiş arka plan bulunur; **hover efekti ve tıklanabilir kontrol içermez**. Böylece bir ayar olmadığı ilk bakışta anlaşılır.
  4. **Bölüm etiketi:** Kartların **dışında**, küçük ve soluk düz etiket olarak durur.
  5. **Ayar kartları:** İçlerinde yalnızca etkileşimli ayar satırları bulunur; satırlar `1px` ince ayırıcıyla bölünür. Kart içinde pasif başlık/açıklama satırı konmaz.

---

## 4. Türkçe Yerelleştirme Sözlüğü

Kullanıcı arayüzünde çeviri kokan veya günlük kullanıma yabancı terimler yerine sade ve doğal Türkçe karşılıklar kullanılır.

| Kullanılmayacak Terim | Kullanılacak Terim |
| --- | --- |
| `tampon`, `tekrar tamponu`, `halka tampon` | `Klip Süresi`, `Anlık Klip Kaydı`, `Geçici Kayıt Alanı`, `kaydı sıfırla` |
| `konteyner formatı`, `kapsayıcı formatı` | `Dosya Biçimi` |
| `yakalama`, `yakalama kaynağı`, `yakalama ekranı` | `Kaydedilecek Ekran` |
| `2-pass` | `iki aşamalı sıkıştırma` |
| `Video Kodlayıcı` | `Görüntü Kodlayıcı` |
| `Kalite Profili` | `Kayıt Kalitesi` |
| `Yapılandırma Dosyası` | `Ayar Dosyası` |
| `RAM` (tek başına) | `Bellek (RAM)` |
| `Disk (Halka Tampon)` | `Disk (Otomatik)` |

---

## 5. Kalıcı Tasarım Kısıtları

- Tamamen **çevrimdışı ve telemetrisiz** çalışır (`Cargo.lock` içinde HTTP/TLS/analitik bağımlılığı olmaz).
- **Dolgu / işlevsiz ayar satırı eklenmez** (`Gizlilik Garantisi` gibi sadece bilgi veren satırlar ayarlar kartında yer almaz).
- Hariç tutulan özellikler korunur: sol kenar çubuğu yok, zaman çizelgesi yaklaştırma yok, yer imi yok, A-B döngü yok, otomatik disk kotası yok, kalıcı `REC` göstergesi yok.
