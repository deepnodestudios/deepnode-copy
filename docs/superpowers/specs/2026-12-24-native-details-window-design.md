# Büyük ekran WebView2'siz

Durum: kullanıcı "Sıradaki adıma geç" dedi (2026-12-24). Üçüncü ve son ekran adımı; öncekiler
[seçim penceresi](2026-12-24-native-popup-design.md) ve [kopyalama penceresi](2026-12-24-native-copy-window-design.md).

## Amaç
Aktarım listesi, hız, doğrulama, ayarlar, geçmiş ve hakkında ekranları da Rust + Slint olsun; React arayüzü kalksın.
Görünüm ve davranış aynı kalsın, büyük ekran hemen açılsın, bellek düşük olsun.

## Yaklaşım
| | Artı | Eksi |
|---|---|---|
| **Slint penceresi, Tauri görünmez taban olarak kalır (seçilen)** | Paketleme, güncelleme ve sessiz çalışma değişmez; adım tek başına yayınlanabilir | Tauri programda durmaya devam eder |
| Tauri'yi de aynı adımda çıkar | En küçük program | Kurulum paketi de yeniden yapılır; iki riskli iş bir arada |
| Sayfa sayfa taşı (önce geçmiş, sonra liste...) | Daha küçük adımlar | Aynı pencerenin yarısı web, yarısı yerel olamaz |

## Tasarım
- `ui_thread.rs`: Slint'in tek iş parçacığı; iki pencere de orada. Çizilemezse `without_windows.rs`: kopyalama sürer,
  soru ve hatalar Windows'un kendi ileti kutusuyla sorulur (eskiden bu işi web ekranı yapıyordu).
- `details.rs` + `ui/details.slint` ve sayfaları: pencere. `desk.rs`: kullanıcının topladığı liste (kaynaklar,
  hariç tutulanlar, klasör grupları, seçim); Slint'ten bağımsız, testli. `history_page.rs`, `about.rs`: kendi sayfaları.
- Uzun listeler: yalnız görünen satırlar hazırlanır (`rows.rs`); 40.000 dosyada da saniyede on yenileme.
- Metinler: iki dilli olanlar düzen dosyasında `Say.t("türkçe", "english")`; yirmi dilli olanlar `texts.json`.
- Eski sürümün ayarları: tarayıcı deposunu okuyan küçük bir sayfa (`web/`) kalır; yalnız 0.3.7 ve öncesinden
  güncelleyende, bir kez, gizli açılır. Herkes güncelledikten sonra Tauri ile birlikte kaldırılabilir.

## Bilerek değişenler
- Rapor dışa aktarma: tarayıcı indirmesi yerine "Farklı kaydet" penceresi (İndirilenler'de açılır).
- "Hedef Konumunu Aç" dosyalarda hiçbir şey yapmıyordu; artık dosyayı klasöründe gösterir.
- Liste kurulurken "Atla" kapalı: satırı "atlandı" gösteriyor ama dosyayı yine kopyalıyordu. "Listeden Çıkar" duruyor.
- "xxHash3 Match" yalnız gerçekten doğrulanan dosyada ve kullanılan yöntemin adıyla yazar.
- En yüksek hız yanlış birimle yazılıyordu ("1.8 KB/s" gibi); düzeltildi. Türkçe ekranda kalan İngilizce başlıklar çevrildi.
- "Temizle" görev çubuğundaki kırmızıyı da siler.
- Dil seçilmemişse Türkçe değil Windows'un dili (öteki iki pencere gibi). Dil listesinde bayrak yok (Windows harf olarak çiziyordu).
- Elle dosya doğrulama penceresi taşınmadı: ona açan düğme zaten yoktu.
- Raporun kayıt türü pencerede yazar (HTML / CSV / XXH3).
- Pencere en az 940 x 480 olabilir; daha darında geçmiş satırları üst üste biniyordu.

## Ölçüm
Büyük ekran, liste hazır bekliyor; kurulu 0.3.7 ile yeni sürüm sırayla, beşer kez, aynı bilgisayar. Ortanca (en az - en çok).

| | 0.3.7 | Yeni |
|---|---|---|
| Pencere ekranda | 935 ms (912 - 1.020) | 239 ms (234 - 250) |
| İçi çizilmiş | 1.111 ms (1.072 - 2.226) | 364 ms (347 - 404) |
| Bellek | 105 MB | 13 MB |
| Süreç | 7 | 1 |
| Dururken işlemci (tek çekirdek) | %27 (19 - 91) | %0 |

40.000 dosyalık klasör 3,8 saniyede listelenir, bellek 51 MB (aktarırken 99 MB). Program dosyası büyüdü: 21 MB -> 38 MB; kurulum paketi 12,5 MB.
Çok sayıda küçük dosyada hız önceki adımla aynı ve yavaş: saniyede 90-100 dosya. Büyük dosya hızı bu adımda karşılaştırılmadı.

## Denendi
Gerçek programda: liste, seçim, klasör kutusu, çıkarma, atlama, yeniden deneme, duraklatma, iptal, sıradaki iş, küçük ekrana
geçiş, tam ekran, geçmişte arama, rapor kaydetme, tekrar kopyalama, kayıt silme, ayarların saklanması, 40.000 dosya, fareyle
dosya bırakma, 0.3.7 ayarlarının taşınması, pencere çizilemediğinde ileti kutuları, art arda 40 açılış. Önceki iki adımın
denemeleri de yinelendi. `cargo test --workspace --release`: 101 test geçti.

## Denenmedi
Windows 10, görev çubuğuna sabitlenmiş simge, gerçek Gezgin yapıştırması (aynı komut satırı elle verildi), klasörü fareyle
hedef kutusuna bırakma, yeni paketle kurulum ve güncelleme.
