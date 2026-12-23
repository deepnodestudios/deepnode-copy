# Seçim penceresi: WebView2 yerine Slint

Durum: onaylandı (Slint, 2026-12-24). Arayüzün Rust'a taşınmasının ilk adımı.

## Amaç
Yapıştırınca/sürükleyince açılan küçük pencere hemen açılsın ve az bellek kullansın. Diğer ekranlar
(kopyalama penceresi, geçmiş, ayarlar) bu adımda web arayüzünde kalır.

## Seçenekler
| Yol | Ekrana gelme | Bellek | Karar |
|---|---|---|---|
| WebView2 (v0.3.7) | 0,99 sn | 89 MB | bugünkü durum |
| **Slint, yazılım çizimi** | 0,21 sn | 5 MB | seçildi: hazır bileşenler, AccessKit ile ekran okuyucu |
| Win32 + Direct2D | 0,21 sn | 8 MB | aynı hız, ama sonraki ekranların her parçası elle yazılır |
| Slint/egui, ekran kartıyla | 0,45-0,71 sn | 122-145 MB | WebView2'den çok bellek |
| egui | | | Arapça için çift yönlü yazı yok |
| iced | | | ekran okuyucu desteği yok |
| WinUI 3 (windows-reactor) | | 44 MB | ön sürüm, ayrı Windows bileşeni ister |

Slint lisansı: Royalty-free 2.0. Koşulu, indirme sayfasında "Made with Slint" rozeti (README).

## Tasarım
- `--popup` ile başlayan süreç, tek örnek kilidine, veritabanına ve Tauri'ye dokunmadan pencereyi kendisi gösterir.
  Her yapıştırma kendi sürecidir; Esc yalnız onu kapatır, süren kopyalamaya ulaşamaz.
- **Explorer:** kopyayı aynı süreç yaptırır. Ana uygulama kapansa da yarım kalmaz.
- **DeepNode Copy:** iş yeni bir liste dosyasıyla `--chosen` olarak aynı exe'ye verilir. Var olan kilit, pipe ve
  `deferred_args` yolu işi çalışan örneğe iletir ya da yeni örnek açar. Seçim penceresi soluk durumda bekler,
  ana pencere görününce kapanır.
- Web arayüzü hazır olmadan gelen işler Rust'ta bekler (`JobInbox`), arayüz hazır olunca alır.
- Süreçler birbirini adlandırılmış Windows nesneleriyle görür:
  - `DeepNodeCopy_TransferActive`: aktarım sürüyor ya da sırada iş var ("Sıraya eklenir" yazısı).
  - `DeepNodeCopy_PopupWork`: açık seçim penceresi veya Explorer kopyası var. Bu sürede güncelleme kurulmaz,
    "bitince kapat/uyut" bekler.
- Dil, "son seçimi hatırla" ve son seçim `%APPDATA%\DeepNodeCopy\popup.json` dosyasında. Dosya yokken Windows dili.
- Metinler derlemede `src/i18n.ts` içinden alınır; ikinci bir çeviri listesi yoktur.
- Pencere çizilemezse Windows'un kendi soru kutusu aynı seçimi sorar; iş kaybolmaz.

## Davranış farkları
- Art arda yapıştırmalar aynı pencerede sırayla değil, ayrı pencerelerde sorulur.
- Ana pencere boşta açıkken seçim penceresinde Esc'e basmak artık uygulamayı kapatmaz.
- Kopyalama penceresi hâlâ WebView2: uygulama kapalıyken DeepNode seçilince o pencere yaklaşık 1 sn sonra gelir.
- Seçim penceresinin kendi çökmesi Sentry'ye gitmez, yalnız `engine.log` dosyasına yazılır.

## İş devri
Süreçler arası devir onaylıdır: çalışan uygulama işi güvenceye alınca `1` yanıtını verir (`deepnode_copy_ipc_v2`).
Onay gelmezse gönderen süreç, kapanan uygulamanın yerini alıp işi kendisi yapar. Önceden onay yoktu ve uygulama
kapanırken son birkaç milisaniyede gelen iş kaybolabiliyordu.

## Ölçüm (aynı betik, ortanca)
| | Önce (v0.3.7) | Sonra |
|---|---|---|
| Seçili satır ekranda, bilgisayar boşta (8 tekrar) | 614 ms (555-712) | 258 ms (245-282) |
| Seçili satır ekranda, bilgisayar meşgul (2 x 4 tekrar, dönüşümlü) | 929 / 899 ms | 469 / 493 ms |
| Bellek (bütün süreçler) | 89-92 MB, 7 süreç | 6,5 MB, 1 süreç |
| exe | 21,3 MB | 34,5 MB |

Süreler bilgisayarın o anki yüküne göre çok değişiyor; yalnız aynı anda alınan ölçümler karşılaştırılabilir.
