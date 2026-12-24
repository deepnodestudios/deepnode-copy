# Kopyalama penceresi WebView2'siz

Durum: kullanıcı "kopyalama penceresini de taşı" dedi (2026-12-24). İkinci adım; birincisi
[seçim penceresi](2026-12-24-native-popup-design.md). Büyük ekran (ayrıntılar, geçmiş, ayarlar) web olarak kalır.

## Amaç
Yapıştır, seç, kopyala, kapan akışında WebView2 hiç başlamasın. Pencere hemen gelsin, bellek düşük kalsın.

## Yaklaşım
| | Artı | Eksi |
|---|---|---|
| **Tek süreç: Tauri penceresiz başlar, Slint ayrı iş parçacığında (seçilen)** | Kopyalama motoru, güncelleme, geçmiş olduğu gibi kalır; web ekranı istenince açılır | İki pencere altyapısı bir arada |
| İki süreç (motor + web ekranı) | Tam ayrım | Durum, kuyruk ve komutlar için yeni bir süreçler arası dil |
| Web penceresini gizli tut, üstüne Slint çiz | En az kod | Bellek ve bekleme aynı kalır, kazanç yok |

## Tasarım
- `jobs.rs`: kuyruk ve iptal, sıradaki iş, kapanma kararı Rust'ta. Web ekranı yalnız gösterir (`app_state` olayı).
- `copy_window.rs` + `ui/copy.slint`: pencere, aktarım durumunu saniyede on kez okur; çakışma sorusu aynı pencerede.
- `screens.rs`: ekranda küçük pencere mi büyük ekran mı var; büyük ekran ilk istendiğinde oluşturulur.
- `settings.rs` (`settings.json`): seçim penceresinin ayarlarına aktarım ayarları eklendi. Eski sürümün ayarları
  tarayıcı deposunda; ilk işten önce web ekranı bir kez gizlice açılıp okunur.
- `taskbar.rs`: ilerleme görev çubuğunda, simgenin kutusunda (kullanıcının isteği, aşağıda).

## Görev çubuğunda ilerleme
İstek: Windows 10'daki gibi simgenin kutusu soldan sağa saydam yeşille dolsun, simge örtülmesin, alttaki ince çizgi
olmasın. Sarı: duraklatıldı ya da cevap bekliyor. Kırmızı: hata. Boyut hesaplanırken sağa kayan yeşil ışık.
- Programların kullandığı hazır yol `ITaskbarList3::SetProgressValue`. Windows 10 kutunun tamamını doldurur, Windows 11
  yalnız simgenin altına ince çizgi çizer; bunu değiştiren bir ayar yok. Windows 10'da bu yol kullanılır.
- Windows 11'de kutunun ve simgenin yeri erişilebilirlik arayüzünden (UI Automation) sorulur, renk tam kutunun üstüne
  konan, tıklamayı geçiren saydam bir pencereye çizilir; simgenin yeri boş bırakılır. Kutuyu başka bir pencere
  kaplarsa (tam ekran video) renk de gizlenir. Kutu 3 sn içinde bulunamazsa ince çizgiye dönülür.
- Elenenler: Gezgin'in içine giren eklentiler (Windhawk; Gezgin'i çökertebiliyor), rengi pencere simgesine boyamak
  (kutu değil yalnız simge doluyor, Başlat menüsü kısayolu olan programda hiç görünmüyor).
- Program kendine kurulumdaki kısayolla aynı kimliği (`com.deepnode.copy`) verir; kutu bununla bulunur.

## Korunanlar
Bütün düğmeler, geri sayım (2,5 sn; fare pencerenin üstünde oynatılınca durur, öylece duran fare durdurmaz), hata varken kendiliğinden kapanmama, sıra ve sıradaki
hatalar, iptal edince sıradakine geçme ya da kapanma, "bitince" işlemleri, kapanırken gelen işin yeni sürece geçmesi.

## Davranış farkları
- "Ayrıntılar"a ilk basışta büyük ekran yaklaşık 0,6 sn sonra gelir; o ana dek küçük pencere durur.
- Küçük pencerenin boyutu sabittir (önce kenarından çekilebiliyordu).
- Güncellemeden sonraki ilk iş, eski ayarlar okunurken bir kez eskisi kadar bekler.

## Ölçüm (aynı bilgisayar, eski ve yeni sırayla, 5'er kez, ortanca)
| | Önce | Sonra |
|---|---|---|
| Cevaptan pencerenin ekranda görünmesine | 991 ms | 356 ms |
| Kopyalarken bellek | 105 MB, 7 süreç | 11 MB, 1 süreç |
| Soru sorarken işlemci | %1,2 | %0,8 |

İki ekranda (%125 ve %200) denendi. Windows 10'da denenmedi.
