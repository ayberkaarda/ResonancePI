# Resonance

[English](README.md) | [Türkçe](README.tr.md)

Her uygulamanın ses düzeyini ve sessize alma durumunu her ses çıkış
cihazına göre ayrı ayrı hatırlayan ve varsayılan cihaz her değiştiğinde
bunu otomatik olarak geri yükleyen hafif bir Windows arka plan aracı.
Mikrofonlar da listelenir ve aynı panelden varsayılan giriş yapılabilir.

WASAPI, çalışan bir uygulamanın oturum ses düzeyini oluşturulduğu fiziksel
çıkışa bağlı tutar; siz kulaklıktan hoparlöre geçtiğinizde Windows’un
kendisi bunu geri yüklemek için hiçbir şey yapmaz. Resonance canlı ses
oturumlarını izler, cihaz başına yaptığınız ses/sessize alma
değişikliklerini kaydeder ve bir oturum belirdiği ya da varsayılan cihaz
değiştiği anda doğru değerleri yeniden uygular — bunu küçük, her zaman üstte
duran bir overlay, bir tepsi ikonu ve genel klavye kısayollarıyla sunar:
overlay’i açan kısayol varsayılan olarak `Ctrl+Alt+V`’dir; bunun yanında
doğrudan belirli bir çıkış cihazına ya da sıradaki cihaza geçen isteğe bağlı
kısayollar da tanımlanabilir ve her geçiş ekranda küçük bir bildirimle
onaylanır. Hepsi overlay’in ayarlar panelindeki Kısayollar bölümünden
ayarlanır.

## Gereksinimler

- Windows 10 veya üzeri, 64-bit.
- Kurulum gerektirmez; tek bir çalıştırılabilir dosya (`resonance-app.exe`).

## Kullanım

`resonance-app.exe --overlay` komutunu çalıştırın. Varsayılan olarak
ekranın sağ-alt köşesinde küçük bir ikon durur (Resonance başlatılamazsa
nedenini bir ileti kutusu söyler):

<img src="docs/screenshots/widget-rest.png" alt="Dinlenme halindeki köşe widget’ı, küçük bir daire ikon" width="72">

Üzerine gelmeniz (tıklamaya gerek yok) bağlı cihazları gösterir, birine
tıklayarak doğrudan o cihaza geçebilirsiniz:

<img src="docs/screenshots/widget-hover.png" alt="Widget’ın üzerine gelince bağlı ses cihazlarının listesine büyümesi" width="320">

İkonun kendisine tıklamak (ya da genel kısayolu kullanmak, ya da tepsi
ikonunu kullanmak) tam overlay’i açar; burada bir cihaz sekmesi seçip
uygulama başına girdileri ayarlayabilir veya unutturabilirsiniz — tam
overlay açıkken köşe ikonu kendiliğinden bir kenara çekilir, kapanınca
geri gelir:

<img src="docs/screenshots/panel.png" alt="Cihaz sekmelerini ve uygulama başına ses kaydırıcısını gösteren tam overlay paneli" width="320">

Panelin başlık çubuğundaki **Çıkış / Giriş** anahtarı aynı görünümü kayıt
cihazlarına çevirir: her mikrofon için bir sekme, ondan kayıt yapan
uygulamalar ve ses düzeyleri ile sessize alma durumları, ve mikrofonu
varsayılan giriş yapan "Varsayılan yap". Windows uygulama başına ayrı bir
mikrofon ses düzeyi tutmaz: bir uygulamanın giriş düzeyi mikrofonun kendi
ses düzeyidir, biri oynayınca hepsi oynar. Giriş görünümü bunu açıkça söyler;
bu ses düzeyleri yalnızca elle değiştirilir, asla kaydedilmez, geri yüklenmez ya
da kilitlenmez. Köşe widget’ı, tepsi ve cihaz kısayolları çıkışlarda
kalır.

İkonu basılı tutup ekranda istediğiniz yere sürükleyebilirsiniz; bu konum
yeniden başlatmalar arasında hatırlanır. Sağ tıklayıp "Simgeyi gizle"
seçerek gizleyebilir, tepsi menüsündeki "Köşe simgesini göster" öğesinden ya
da panelin ayarlarından geri getirebilirsiniz. "Windows ile başlat" (tepsi
menüsünde ya da ayarlarda) oturum açılışında otomatik başlatır. Ayarlardaki
Tema satırı Görünüm sayfasını açar: altı renk teması (Mor, Gece, Grafit,
Sakura, Kor, Orman), isteğe bağlı bir vurgu rengi ve "Windows’un açık/koyu
modunu izle" ya da sabit Açık veya Koyu. Değişiklikler panele, köşe ikonuna
ve tepsi ikonuna anında uygulanır.

Yukarıdaki ekran görüntüleri güncel görsel tasarımdan öncesine aittir ve
yenilenecektir.

## Cihaz önceliği

Ayarlar › Cihaz önceliği varsayılan cihazı sizin yerinize değiştirir.
Çıkışlar için bir liste, girişler için bir liste tutun (görünümün başlık
çubuğundaki **Çıkış / Giriş** anahtarı), her birinde en çok istediğiniz
cihaz en üstte olsun, ve "Çıkışı otomatik değiştir" (ya da "Girişi otomatik
değiştir") seçeneğini açın. Listedeki bir cihaz takıldığında, kullanılabilir hale
geldiğinde ya da varsayılan cihaz gittiğinde, listedeki bağlı ilk cihaz
varsayılan olur ve küçük bir bildirim bunu söyler. İki liste de siz açana
kadar kapalıdır.

- Resonance’ın bildiği herhangi bir cihazı, bağlı olsun ya da olmasın,
  ekleyebilirsiniz; satırları okları ile (ya da Ctrl+Yukarı / Ctrl+Aşağı)
  taşıyıp × ile çıkarabilirsiniz. Takılı olmayan bir cihaz yerini korur ve
  "Bağlı değil" olarak işaretlenir.
- Kendi seçtiğiniz bir cihaz — Resonance’ta, Windows ses ayarlarında ya da
  başka bir uygulamada — listedeki bir cihaz takılana ya da çıkarılana
  kadar varsayılan kalır; sonra liste yeniden uygulanır.
- Bir şey varsayılanı sürekli geri değiştiriyorsa, liste onunla
  çekişmek yerine bir dakika kenara çekilir ve bunu söyler.
- Resonance başladığında açık olan her liste bir kez uygulanır.
- Listeler ayarların parçasıdır, bu yüzden ayarlarla birlikte dışa
  aktarılır. Cihaz önceliği cihaz değiştirmeye dayandığı için
  yalnızca-profil modunda sunulmaz.

## Yedekleme ve geri yükleme

Ayarlar › Profiller kayıtlı ses düzeylerini güvende ve düzenli tutar:

- **Dışa aktar…** her kayıtlı ses düzeyini, kilidi ve tercih edilen çıkışı bir
  JSON dosyasına kaydeder (dosya biçimi önceki sürümlerin okuyup yazdığı
  biçimdir) (varsayılan ad `resonance-profiles-YYYY-MM-DD.json`);
  "Ayarları da ekle" kapalı değilse ayarlarınız da dosyaya girer.
- **İçe aktar…** böyle bir dosyayı (ya da `profiles.json` kopyasını) açar ve
  hiçbir şeyi değiştirmeden önce içeriğini gösterir: cihazlar, kayıtlar,
  kaçının yeni olduğu ve kaçının kayıtlı birinin yerini alacağı. Kayıtlı
  olanlara eklemek için **Birleştir**, yalnızca dosyadakileri tutmak için
  **Değiştir** seçin; ayarların da alınıp alınmayacağını belirleyin. Sonuç
  hemen kaydedilir.
- **Saklama süresi** (7 günden bir yıla ya da süresiz; varsayılan 90 gün),
  bir cihazda o süre boyunca çalmamış uygulamaların ses düzeylerini unutur.
  Resonance her başladığında çalışır; **Şimdi temizle** kaç kaydın
  silineceğini gösterdikten sonra hemen çalıştırır. Kilitli ses düzeyleri,
  tercih edilen çıkışı olan uygulamaların ses düzeyleri ve o an çalan hiçbir
  şey bu yolla silinmez. Şu an çalmayan kayıtlı bir ses düzeyi, uygulamasının
  en son ne zaman görüldüğünü gösterir.

## Dil

Overlay, köşe simgesi, tepsi menüsü, bildirimler ve dosya pencereleri
Türkçe, İngilizce, Almanca, Fransızca ve İspanyolca konuşur. Resonance,
Windows’un görüntüleme dilini izler; bunlardan biri değilse İngilizce
kullanır. Ayarlar › Dil, beşinden birini kendi adıyla seçmenizi sağlar.
Değişiklik yeniden başlatma gerekmeden her yere anında uygulanır ve dışa
aktarılan ayarlarla birlikte taşınır.

## Güncellemeler

Resonance, yeni bir sürüm çıktığında size haber verebilir. Ayarlar ›
Güncellemeler › **Güncellemeleri denetle** açılana kadar kapalıdır; açıkken
GitHub’a yaklaşık günde bir kez sorar: açıldıktan kısa süre sonra ve açık
kaldığı sürece her gün yeniden. **Şimdi
denetle**, anahtar açık olsun ya da olmasın hemen sorar. Daha yeni bir sürüm
varsa Ayarlar onu **Sürüm sayfasını aç** bağlantısıyla gösterir, ayarlar
dişlisinde küçük bir nokta belirir ve bir bildirim bunu bir kez duyurur.
Hiçbir şey kendiliğinden indirilmez veya kurulmaz: güncellemeyi sürüm
sayfasından ya da winget ile kendiniz yaparsınız.

GitHub’a tam olarak gönderilen: tek bir HTTPS isteği,
`GET https://api.github.com/repos/ayberkaarda/ResonancePI/releases/latest`;
başlıkları `User-Agent: Resonance/<sürüm>`,
`Accept: application/vnd.github+json` ve `X-GitHub-Api-Version: 2022-11-28`.
Çerez, kimlik bilgisi, tanımlayıcı, ayar, cihaz adı ya da uygulama adı
gönderilmez; yönlendirmeler izlenmez. GitHub, her bağlantıda olduğu gibi
isteğin geldiği adresi görür. İstek Windows’un kendi HTTP altyapısını
(WinHTTP) ve sistemin proxy ayarlarını kullanır, birkaç saniye içinde yanıt
gelmezse vazgeçer. “Ayarları otomatik olarak algıla” açıksa (Windows’un
varsayılanı), Windows önce ağınızda bir proxy arayabilir (WPAD) ve onun
yapılandırma dosyasını yükleyebilir; proxy kullanılıyorsa istek onun
üzerinden geçer ve proxy, isteğin `api.github.com` için olduğunu görür.

Arayüz olmadan arka ucu incelemek için iki ek komut satırı modu daha
vardır — `resonance-app --run` ve `resonance-app --dump-events` — ayrıntılar
için `resonance-app --help` komutuna bakın; bunlar geliştirme araçlarıdır,
normal kullanıcı akışının parçası değildir. `resonance-app.exe` bir Windows
GUI programıdır: Explorer’dan ya da Windows ile birlikte başlatıldığında
konsol penceresi açmaz; `--help`, `--run` ve `--dump-events` ise çıktılarını
kendilerini başlatan terminale yazar. cmd ve PowerShell bir GUI programının
bitmesini beklemez; bu yüzden etkileşimli modları
`start /wait resonance-app --run` (cmd) ya da
`Start-Process -NoNewWindow -Wait resonance-app -ArgumentList --run`
(PowerShell) ile başlatın. Çıktıyı bir dosyaya kaydetmek için cmd’de `>`,
Windows PowerShell’de ise `| Out-File out.txt` kullanın; PowerShell’in `>`
yönlendirmesi bir GUI programını beklemez.

## Bilinen sınırlamalar

- **Varsayılan cihaz değiştirme, belgelenmemiş bir Windows arayüzüne
  bağlıdır.** Windows, sistem varsayılan ses çıkışını değiştirmek için hiçbir
  zaman genel bir API sunmadı; bu alandaki her araç (bu araç dahil) Windows
  Ayarlar’ın kendisinin de kullandığı aynı özel `IPolicyConfig` arayüzüne
  dayanır. Resonance bunun çalışıp çalışmadığını başlangıçta kontrol eder ve
  çalışmıyorsa (gelecekteki bir Windows güncellemesi bunu değiştirir veya
  kaldırırsa) yalnızca-profil modunda çalışmaya devam eder: varsayılan
  cihazı *siz* Windows’un kendi arayüzünden değiştirdiğinizde sesleri yine
  otomatik olarak geri yükler, yalnızca cihazı kendi overlay’inden *sizin
  yerinize* değiştiremez.
- **Bir uygulamanın çıkışını seçmek başka bir belgelenmemiş arayüze
  bağlıdır** (`Windows.Media.Internal.AudioPolicyConfig`, Windows
  Ayarlar’ın uygulama ses sayfasının kullandığı arayüz). Resonance bunu
  başlangıçta kontrol eder; arayüz yoksa uygulama kurallarındaki "Çıkış"
  seçimi devre dışı gösterilir ve geri kalan her şey çalışmaya devam eder.
  Zaten çalan bir akışın, Windows onu taşımadan önce yeniden başlaması
  gerekebilir.
- **Mikrofon ses düzeyleri uygulama başına değildir.** Windows bir kayıt
  cihazında her uygulamanın ses düzeyini mikrofonun kendi ses düzeyine bağlar
  ([Microsoft belgeleri](https://learn.microsoft.com/en-us/windows/win32/api/endpointvolume/nn-endpointvolume-iaudioendpointvolume));
  Resonance bunları gösterir ve değiştirmenize izin verir, ama uygulama
  başına asla kaydetmez ya da geri yüklemez.
- **Önceki bir sürüme dönmek** hatırlanan mikrofonları unutturur (o sürüm
  onları tanımaz); tüm çıkış ses düzeyleri korunur.
- **Oturum başına değil, çalıştırılabilir dosya başına tek profil girdisi.**
  Aynı anda birden fazla ses oturumu açan bir uygulama (nadir ama olur) bunların
  hepsi için tek bir kayıtlı ses/sessize alma girdisini paylaşır — Resonance
  kayıtlı bir profil amacıyla aynı programın iki oturumunu birbirinden
  ayıramaz.
- **Korumalı, yükseltilmiş yetkili veya UWP-sanal alanlı process’lere ait
  oturumlar** isimle tanımlanamayabilir (Windows kimlik sorgusunu reddeder).
  Bu durumda Resonance o oturumu geçerli çalıştırma için yine de gösterir ve
  kontrol eder, ama onun için bir profil girdisi kaydetmez — bir process id,
  yeniden başlatmalar arasında kararlı bir kimlik değildir ve pid ile
  kaydetmek er ya da geç aynı id’yi yeniden kullanan ilgisiz bir process’e
  yanlış kayıtlı profili uygulardı.
- **Overlay’in ekrandaki boyutu Windows ekran ölçeklendirmesiyle
  (%100/%125/%150/…) büyümez** — daha yüksek ölçek faktörlerinde büyümek
  yerine sabit bir fiziksel boyutta kalır. Test edilen her ölçekte doğru
  render ediyor; bu bir ölçekleme kusuru değil, bilinçli olarak sabit
  boyutlu bir paneldir.
- **Köşe widget’ı varsayılan olarak sağ-alt köşede başlar**, siz onu zaten
  başka bir yere sürüklemediyseniz — sürüklediyseniz o konumu yeniden
  başlatmalar arasında hatırlar.
- **Tam overlay paneli açıkken köşe widget’ı kenara çekilir.** Bu sırada
  "Köşe simgesini göster" değiştirilirse (tepsiden ya da ayarlardan) hemen
  kaydedilir ve panel kapanınca uygulanır.
- **Widget’ın cihaz sıraları hepsi aynı ikonu kullanır** — bir kulaklığı bir
  hoparlörden ya da genel bir Windows ses cihazından güvenilir şekilde
  ayırt etmenin bir yolu yok, bu yüzden her sıra bir ikon tahmin etmek
  yerine cihazın gerçek adını gösterir.

## Lisans

Bağımlılıkların ayrı ayrı lisansları için `cargo deny check licenses`
komutuna ya da tüm üçüncü taraf bağımlılık ağacını listeleyen
`Cargo.lock`’a bakın.
