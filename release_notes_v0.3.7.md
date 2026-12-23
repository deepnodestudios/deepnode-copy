## DeepNode Copy v0.3.7

### Öne Çıkanlar
- **Kopyalama sırası:** Bir aktarım sürerken yeni bir şey yapıştırırsanız iş sıraya eklenir ve öncekiler bitince kendiliğinden başlar. Bekleyen iş sayısı pencerede görünür.
- **Süren aktarım artık bozulmuyor:** İkinci seçim penceresini kapatmak (Esc) ya da Explorer'ı seçmek, devam eden kopyalamayı sonlandırmaz.
- **"Dosya zaten var" sorusu sizi bekler:** 30 saniye sonra dosyayı kendiliğinden atlamaz.

### Düzeltmeler
- Klasör taşındığında kaynakta boş klasörler kalmıyor.
- Boş klasör kopyalamak hata vermiyor.
- Aynı disk içindeki taşımalar, dosyalar yeniden kopyalanmadan doğrudan yapılıyor.
- Aktarım sürerken pencere kapatıldığında hedefte yarım kalmış geçici dosya bırakılmıyor.
- Uygulama kapanırken yapılan yapıştırma kaybolmuyor.
- Hazır bekleyen güncelleme, süren bir kopyalamayı kesmiyor.
- FAT32 ve exFAT disklere (USB bellek gibi) taşıma, internetten indirilen dosyalarda başarısız olmuyor.
- FAT32 disklerdeki 4 GB dosya sınırı hata mesajında açıkça belirtiliyor.
- Dolu disk gibi kalıcı hatalar boşuna yeniden denenmiyor.
- Bir dosyayı veya klasörü kendi bulunduğu yere yapıştırınca kopya oluşturma işi Windows Explorer'a bırakılıyor.
- Hedefte aynı adlı klasör varken klasörün iç içe (`Klasör\Klasör`) kopyalanabilmesi engellendi.
- Bekleyen güncelleme, yapıştırma anında kurulup o isteği düşürmüyor; uygulama kapanırken kuruluyor.
- Uygulamanın günlük (log) dosyalarının boyutu sınırlandı.

---

### İndirilebilir Dosyalar
- **DeepNodeCopy_Setup_x64_v0.3.7.exe** — Windows x64 NSIS kurulum paketi (önerilen)
- **DeepNodeCopy_Setup_x64_v0.3.7.msi** — Windows x64 MSI kurulum paketi
- **deepnode-gui_v0.3.7.exe** — Taşınabilir (portable) sürüm
