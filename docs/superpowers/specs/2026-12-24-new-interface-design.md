# Yeni arayüz: dolan kutu

Durum: kullanıcı bütün özellikleri koruyan, daha kullanışlı yeni bir arayüz istedi ve tasarım kararlarını bıraktı
("Arayüz için sana yetki veriyorum. Beni şaşırt.", 2026-12-24). Önceki adım:
[büyük ekran WebView2'siz](2026-12-24-native-details-window-design.md).

## Amaç
Bir kopyalamayı hazırlamak, başlatmak, izlemek ve sonucunu görmek için ekran değiştirmek gerekmesin. Hiçbir özellik
kaybolmasın, işleyiş (motor, sıra, ayar dosyası, komut satırı) değişmesin.

## Fikir
İlerleme ince bir çubuk değil: iş, yüzeyi okuma yönünde saydam yeşille doldurur, görev çubuğundaki kutu gibi. Büyük ekranın
ana kutusu, listedeki her satır, "Aktarım" sekmesi ve küçük pencerenin tamamı aynı şekilde dolar. Ana kutuda hız eğrisi
dolgunun içindedir: yatay yer yolun neresinde olunduğunu, yükseklik oradaki hızı gösterir. Sarı bekliyor, kırmızı hata demektir.

## Yaklaşım
| | Artı | Eksi |
|---|---|---|
| **Tek iş ekranı + Geçmiş + Ayarlar (seçilen)** | Hazırlık, hız ve doğrulama aynı yerde; beş sekme üçe iner | Ekranın üst bölümü duruma göre değişir |
| Aynı beş sekmeyi yeniden boya | En az iş | Hız ve doğrulama sekmeleri yine neredeyse boş kalır |
| Adım adım sihirbaz (ne, nereye, nasıl) | Yeni başlayan için açık | Her kopyalamada fazladan tıklama |

## Her özelliğin yeni yeri
| Özellik | Eskiden | Şimdi |
|---|---|---|
| Dosya / klasör ekleme, sürükleyip bırakma, seçme (Ctrl, Shift), klasör grupları | Transfer Kuyruğu | Aktarım, liste |
| Hedef, Gözat, klasörü hedefe bırakma, Kopyala, Taşı | Transfer Kuyruğu | Aktarım, ana kutu |
| Duraklat, devam, iptal, atla | Transfer Kuyruğu | Aktarım, ana kutu (Atla seçili dosyaları, yoksa kopyalananı atlar) |
| Tekrar dene, listeden çıkar, temizle, tümünü seç | Araç çubuğu | Tekrar dene ana kutuda, kalanı listede |
| Sağ tık menüsü, özellikler | Sağ tık | Sağ tık ya da satırdaki üç nokta |
| Hız, ortalama, en yüksek, kalan süre, donanım kuyruğu, eğri | Hız Analitiği sekmesi | Ana kutunun içinde ("Okuma yolu" = donanım kuyruğu) |
| Doğrulama zamanı | Bütünlük Doğrulama sekmesi | Ana kutu ve Ayarlar |
| Doğrulama yöntemi | Bütünlük Doğrulama sekmesi | Ayarlar; seçili yöntem başlık çubuğunda yazar |
| Aynı adlı dosya, bitince, Direct I/O | Ayarlar | Ana kutu ve Ayarlar |
| Dil, son seçimi hatırla, sağ tık menüsü kaydı | Ayarlar | Ayarlar |
| Sürüm, e-posta, güncelleme | Hakkında penceresi | Ayarlar, Hakkında bölümü |
| İlerleme öteki sekmelerde | Alt çubuk | "Aktarım" sekmesi dolar ve yüzdeyi yazar |
| Sıradaki işler, önceki işlerin hataları | Üst şerit | Ana kutunun altındaki şerit |
| Geçmiş: arama, süzgeç, tekrar kopyala, yalnız hatalılar, raporlar, silme, sağlama kopyalama, klasörü açma | Geçmiş | Geçmiş, günlere ayrılmış |
| Küçük pencere: sabitle, küçült, kapat, ayrıntılar | Kompakt Mod | Küçük Pencere (çift olan "genişlet" düğmesi kalktı, "Ayrıntılar" duruyor) |
| Aynı adlı dosya sorusu, hepsine uygula, aktarımı iptal | Üstte pencere | Ana kutunun altında, listeyi örtmeden; küçük pencerede yerinde |
| Yapıştırma penceresi: Gezgin / DeepNode, 1-2, oklar, Enter, Esc, hatırla | Alt alta iki satır | Yan yana iki kutu; sağ ve sol ok da çalışır |

## Yeni olanlar
- Renkler: Windows gibi, koyu ya da açık (`settings.json` içinde `theme`; yoksa Windows'un seçimi).
- Yapıştırma penceresi gerçek ayarları yazar; eskiden Direct I/O kapalıyken de "Doğrudan I/O" diyordu.
- Aktarım sürerken ayarlar ana kutuda görünmez: her iş ayarlarını başlarken okur, o sırada değiştirmek onu etkilemez.
- Soru gelince büyük ekran kendiliğinden Aktarım sekmesine geçer.

## Yapı
`ui/look.slint` renkler, `ui/transfer.slint` ana kutu, `ui/queue.slint` liste, `ui/pages.slint` ayarlar, `ui/version.slint`
sürüm ve güncelleme, `ui/conflict.slint` soru (iki pencerede de aynı). Eğri: `details.rs` içindeki `Curve`.

## Ölçüm
Eski görünümle (kayıt fcdf962) sırayla, beşer açılış, ortanca: pencere ekranda 157 -> 112 ms, içi çizilmiş 180 -> 137 ms,
bellek 13 -> 12 MB, dururken işlemci %0. 40.000 dosya 3,7 saniyede listelenir (49 MB, aktarırken 99 MB).
Yazıların zeminle karşıtlığı koyu ve açık renklerde en az 4,5 : 1.

## Denendi
Gerçek programda, yeni düğme adlarıyla: liste, seçim, klasör kutusu, çıkarma, atlama, yeniden deneme, duraklatma, iptal, sıra,
küçük pencere, geçmişte arama, rapor, tekrar kopyalama, silme, bütün ayarların saklanması, renk değiştirme, soru, iki ekran,
görev çubuğu, kapanırken gelen işler, 40.000 dosya, 0.3.7 ayarlarının taşınması; 20 dilde küçük pencere ve seçim penceresi.
`cargo test --workspace --release`: 107 test geçti (sonrasında yalnız açık renkteki yeşil ve kırmızı bir ton koyultuldu).

## Denenmedi
Klasörü fareyle hedef kutusuna bırakma, Windows 10, görev çubuğuna sabitlenmiş simge, gerçek Gezgin yapıştırması (aynı komut
satırı elle verildi), pencere çizilemediğinde açılan ileti kutuları (kodu değişmedi, bir önceki adımda denendi).
