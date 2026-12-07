# Resonance

[English](README.md) | [Türkçe](README.tr.md)

Her uygulamanın ses seviyesini ve sessize alma durumunu her ses çıkış
cihazına göre ayrı ayrı hatırlayan ve varsayılan cihaz her değiştiğinde
bunu otomatik olarak geri yükleyen hafif bir Windows arka plan aracı.
Mikrofonlar da listelenir ve aynı panelden varsayılan giriş yapılabilir.

WASAPI, çalışan bir uygulamanın oturum ses seviyesini oluşturulduğu fiziksel
çıkışa bağlı tutar; siz kulaklıktan hoparlöre geçtiğinizde Windows'un
kendisi bunu geri yüklemek için hiçbir şey yapmaz. Resonance canlı ses
oturumlarını izler, cihaz başına yaptığınız ses/sessize alma
değişikliklerini kaydeder ve bir oturum belirdiği ya da varsayılan cihaz
değiştiği anda doğru değerleri yeniden uygular — bunu küçük, her zaman üstte
duran bir overlay, bir tepsi ikonu ve genel klavye kısayollarıyla sunar:
overlay'i açan kısayol varsayılan olarak `Ctrl+Alt+V`'dir; bunun yanında
doğrudan belirli bir çıkış cihazına ya da sıradaki cihaza geçen isteğe bağlı
kısayollar da tanımlanabilir ve her geçiş ekranda küçük bir bildirimle
onaylanır. Hepsi overlay'in ayarlar panelindeki Kısayollar bölümünden
ayarlanır.

## Gereksinimler

- Windows 10 veya üzeri, 64-bit.
- Kurulum gerektirmez; tek bir çalıştırılabilir dosya (`resonance-app.exe`).

## Kullanım

`resonance-app.exe --overlay` komutunu çalıştırın. Varsayılan olarak
ekranın sağ-alt köşesinde küçük bir ikon durur:

<img src="docs/screenshots/widget-rest.png" alt="Dinlenme halindeki köşe widget'ı, küçük bir daire ikon" width="72">

Üzerine gelmeniz (tıklamaya gerek yok) bağlı cihazları gösterir, birine
tıklayarak doğrudan o cihaza geçebilirsiniz:

<img src="docs/screenshots/widget-hover.png" alt="Widget'ın üzerine gelince bağlı ses cihazlarının listesine büyümesi" width="320">

İkonun kendisine tıklamak (ya da genel kısayolu kullanmak, ya da tepsi
ikonunu kullanmak) tam overlay'i açar; burada bir cihaz sekmesi seçip
uygulama başına girdileri ayarlayabilir veya unutturabilirsiniz — tam
overlay açıkken köşe ikonu kendiliğinden bir kenara çekilir, kapanınca
geri gelir:

<img src="docs/screenshots/panel.png" alt="Cihaz sekmelerini ve uygulama başına ses kaydırıcısını gösteren tam overlay paneli" width="320">

Panelin başlık çubuğundaki **Output / Input** anahtarı aynı görünümü kayıt
cihazlarına çevirir: her mikrofon için bir sekme, ondan kayıt yapan
uygulamalar ve seviyeleri ile sessize alma durumları, ve mikrofonu
varsayılan giriş yapan "Make default". Windows uygulama başına ayrı bir
mikrofon seviyesi tutmaz: bir uygulamanın giriş seviyesi mikrofonun kendi
seviyesidir, biri oynayınca hepsi oynar. Input görünümü bunu açıkça söyler;
bu seviyeler yalnızca elle değiştirilir, asla kaydedilmez, geri yüklenmez ya
da kilitlenmez. Köşe widget'ı, tepsi ve cihaz kısayolları çıkışlarda
kalır.

İkonu basılı tutup ekranda istediğiniz yere sürükleyebilirsiniz; bu konum
yeniden başlatmalar arasında hatırlanır. Sağ tıklayıp "Hide icon" seçerek
gizleyebilir, tepsi menüsündeki "Show corner icon" öğesinden ya da panelin
ayarlarından geri getirebilirsiniz. "Start with Windows" (tepsi menüsünde
ya da ayarlarda) oturum açılışında otomatik başlatır. Ayarlardaki Theme
satırı Appearance görünümünü açar: altı renk teması (Violet, Midnight,
Graphite, Sakura, Ember, Forest), isteğe bağlı bir vurgu rengi ve "Follow
Windows light/dark" ya da sabit Light veya Dark. Değişiklikler panele, köşe
ikonuna ve tepsi ikonuna anında uygulanır.

Yukarıdaki ekran görüntüleri güncel görsel tasarımdan öncesine aittir ve
yenilenecektir.

## Cihaz önceliği

Ayarlar › Device priority varsayılan cihazı sizin yerinize değiştirir.
Çıkışlar için bir liste, girişler için bir liste tutun (görünümün başlık
çubuğundaki **Output / Input** anahtarı), her birinde en çok istediğiniz
cihaz en üstte olsun, ve "Switch outputs automatically" (ya da inputs)
seçeneğini açın. Listedeki bir cihaz takıldığında, kullanılabilir hale
geldiğinde ya da varsayılan cihaz gittiğinde, listedeki bağlı ilk cihaz
varsayılan olur ve küçük bir bildirim bunu söyler. İki liste de siz açana
kadar kapalıdır.

- Resonance'ın bildiği herhangi bir cihazı, bağlı olsun ya da olmasın,
  ekleyebilirsiniz; satırları okları ile (ya da Ctrl+Yukarı / Ctrl+Aşağı)
  taşıyıp × ile çıkarabilirsiniz. Takılı olmayan bir cihaz yerini korur ve
  "Not connected" olarak işaretlenir.
- Kendi seçtiğiniz bir cihaz — Resonance'ta, Windows ses ayarlarında ya da
  başka bir uygulamada — listedeki bir cihaz takılana ya da çıkarılana
  kadar varsayılan kalır; sonra liste yeniden uygulanır.
- Bir şey varsayılanı sürekli geri değiştiriyorsa, liste onunla
  çekişmek yerine bir dakika kenara çekilir ve bunu söyler.
- Resonance başladığında açık olan her liste bir kez uygulanır.
- Listeler ayarların parçasıdır, bu yüzden ayarlarla birlikte dışa
  aktarılır. Cihaz önceliği cihaz değiştirmeye dayandığı için
  yalnızca-profil modunda sunulmaz.

## Yedekleme ve geri yükleme

Ayarlar › Profiles kayıtlı seviyeleri güvende ve düzenli tutar:

- **Export…** her kayıtlı seviyeyi, kilidi ve tercih edilen çıkışı bir
  JSON dosyasına kaydeder (dosya biçimi önceki sürümlerin okuyup yazdığı
  biçimdir) (varsayılan ad `resonance-profiles-YYYY-MM-DD.json`);
  "Include settings" kapalı değilse ayarlarınız da dosyaya girer.
- **Import…** böyle bir dosyayı (ya da `profiles.json` kopyasını) açar ve
  hiçbir şeyi değiştirmeden önce içeriğini gösterir: cihazlar, girdiler,
  kaçının yeni olduğu ve kaçının kayıtlı birinin yerini alacağı. Kayıtlı
  olanlara eklemek için **Merge**, yalnızca dosyadakileri tutmak için
  **Replace** seçin; ayarların da alınıp alınmayacağını belirleyin. Sonuç
  hemen kaydedilir.
- **Remove entries not seen for** belirli bir gün sayısı (7 günden bir yıla
  ya da hiçbir zaman; varsayılan 90) boyunca bir cihazda çalmamış
  uygulamaların seviyelerini unutur. Resonance her başladığında çalışır;
  **Clean up now** kaç girdinin silineceğini gösterdikten sonra hemen
  çalıştırır. Kilitli seviyeler, tercih edilen çıkışı olan uygulamaların
  seviyeleri ve o an çalan hiçbir şey bu yolla silinmez. Şu an çalmayan
  kayıtlı bir seviye, uygulamasının en son ne zaman görüldüğünü gösterir.

Arayüz olmadan arka ucu incelemek için iki ek komut satırı modu daha
vardır — `resonance-app --run` ve `resonance-app --dump-events` — ayrıntılar
için `resonance-app --help` komutuna bakın; bunlar geliştirme araçlarıdır,
normal kullanıcı akışının parçası değildir.

## Bilinen sınırlamalar

- **Varsayılan cihaz değiştirme, belgelenmemiş bir Windows arayüzüne
  bağlıdır.** Windows, sistem varsayılan ses çıkışını değiştirmek için hiçbir
  zaman genel bir API sunmadı; bu alandaki her araç (bu araç dahil) Windows
  Ayarlar'ın kendisinin de kullandığı aynı özel `IPolicyConfig` arayüzüne
  dayanır. Resonance bunun çalışıp çalışmadığını başlangıçta kontrol eder ve
  çalışmıyorsa (gelecekteki bir Windows güncellemesi bunu değiştirir veya
  kaldırırsa) yalnızca-profil modunda çalışmaya devam eder: varsayılan
  cihazı *siz* Windows'un kendi arayüzünden değiştirdiğinizde sesleri yine
  otomatik olarak geri yükler, yalnızca cihazı kendi overlay'inden *sizin
  yerinize* değiştiremez.
- **Bir uygulamanın çıkışını seçmek başka bir belgelenmemiş arayüze
  bağlıdır** (`Windows.Media.Internal.AudioPolicyConfig`, Windows
  Ayarlar'ın uygulama ses sayfasının kullandığı arayüz). Resonance bunu
  başlangıçta kontrol eder; arayüz yoksa uygulama kurallarındaki "Play on"
  seçimi devre dışı gösterilir ve geri kalan her şey çalışmaya devam eder.
  Zaten çalan bir akışın, Windows onu taşımadan önce yeniden başlaması
  gerekebilir.
- **Mikrofon seviyeleri uygulama başına değildir.** Windows bir kayıt
  cihazında her uygulamanın seviyesini mikrofonun kendi seviyesine bağlar
  ([Microsoft belgeleri](https://learn.microsoft.com/en-us/windows/win32/api/endpointvolume/nn-endpointvolume-iaudioendpointvolume));
  Resonance bunları gösterir ve değiştirmenize izin verir, ama uygulama
  başına asla kaydetmez ya da geri yüklemez.
- **Önceki bir sürüme dönmek** hatırlanan mikrofonları unutturur (o sürüm
  onları tanımaz); tüm çıkış seviyeleri korunur.
- **Oturum başına değil, çalıştırılabilir dosya başına tek profil girdisi.**
  Aynı anda birden fazla ses oturumu açan bir uygulama (nadir ama olur) bunların
  hepsi için tek bir kayıtlı ses/sessize alma girdisini paylaşır — Resonance
  kayıtlı bir profil amacıyla aynı programın iki oturumunu birbirinden
  ayıramaz.
- **Korumalı, yükseltilmiş yetkili veya UWP-sanal alanlı process'lere ait
  oturumlar** isimle tanımlanamayabilir (Windows kimlik sorgusunu reddeder).
  Bu durumda Resonance o oturumu geçerli çalıştırma için yine de gösterir ve
  kontrol eder, ama onun için bir profil girdisi kaydetmez — bir process id,
  yeniden başlatmalar arasında kararlı bir kimlik değildir ve pid ile
  kaydetmek er ya da geç aynı id'yi yeniden kullanan ilgisiz bir process'e
  yanlış kayıtlı profili uygulardı.
- **Overlay'in ekrandaki boyutu Windows ekran ölçeklendirmesiyle
  (%100/%125/%150/…) büyümez** — daha yüksek ölçek faktörlerinde büyümek
  yerine sabit bir fiziksel boyutta kalır. Test edilen her ölçekte doğru
  render ediyor; bu bir ölçekleme kusuru değil, bilinçli olarak sabit
  boyutlu bir paneldir.
- **Köşe widget'ı varsayılan olarak sağ-alt köşede başlar**, siz onu zaten
  başka bir yere sürüklemediyseniz — sürüklediyseniz o konumu yeniden
  başlatmalar arasında hatırlar.
- **Tam overlay paneli açıkken köşe widget'ı kenara çekilir.** Bu sırada
  "Show corner icon" değiştirilirse (tepsiden ya da ayarlardan) hemen
  kaydedilir ve panel kapanınca uygulanır.
- **Widget'ın cihaz sıraları hepsi aynı ikonu kullanır** — bir kulaklığı bir
  hoparlörden ya da genel bir Windows ses cihazından güvenilir şekilde
  ayırt etmenin bir yolu yok, bu yüzden her sıra bir ikon tahmin etmek
  yerine cihazın gerçek adını gösterir.

## Lisans

Bağımlılıkların ayrı ayrı lisansları için `cargo deny check licenses`
komutuna ya da tüm üçüncü taraf bağımlılık ağacını listeleyen
`Cargo.lock`'a bakın.
