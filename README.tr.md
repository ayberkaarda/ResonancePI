<div align="center">

# Resonance

**Her uygulamanın ses düzeyini ve sessize alma durumunu her ses cihazı için ayrı ayrı hatırlayan, varsayılan cihaz değiştiği anda bunları geri yükleyen küçük bir Windows tepsi aracı.**

[English](README.md) | Türkçe

[![CI](https://github.com/ayberkaarda/ResonancePI/actions/workflows/ci.yml/badge.svg)](https://github.com/ayberkaarda/ResonancePI/actions/workflows/ci.yml)
[![fmt, clippy, test](https://img.shields.io/github/check-runs/ayberkaarda/ResonancePI/main?nameFilter=fmt%2C%20clippy%2C%20test&label=fmt%2C%20clippy%2C%20test)](https://github.com/ayberkaarda/ResonancePI/actions/workflows/ci.yml)
[![clippy, test (all features)](https://img.shields.io/github/check-runs/ayberkaarda/ResonancePI/main?nameFilter=clippy%2C%20test%20%28all%20features%29&label=clippy%2C%20test%20%28all%20features%29)](https://github.com/ayberkaarda/ResonancePI/actions/workflows/ci.yml)
[![cargo deny](https://img.shields.io/github/check-runs/ayberkaarda/ResonancePI/main?nameFilter=cargo%20deny&label=cargo%20deny)](https://github.com/ayberkaarda/ResonancePI/actions/workflows/ci.yml)
[![Lisans: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#lisans)

<img src="docs/images/hero-panel-tr.png" alt="Yan yana iki Resonance paneli. Solda, koyu: Kulaklık çıkışında Spotify, Discord ve Firefox ses düzeyi kaydırıcılarıyla, şu an çalmayan Zoom için kayıtlı bir ses düzeyi. Sağda, açık: aynı panelde Spotify’ın kuralları açık, Ses düzeyini kilitle açık ve Çıkış listesinde Varsayılan, Hoparlörler, Kulaklık ve USB Kulaklık Seti" width="900">

</div>

**Göz atmaya değer:**

- **Ses düzeyleri uygulama ve cihaz başına tutulur.** Bir ses düzeyi ya da sessize alma değişikliği o uygulama için o çıkışa kaydedilir; varsayılan çıkış değiştiğinde ya da uygulama yeni bir ses oturumu açtığında kayıtlı ses düzeyi yeniden uygulanır. Resonance kendi ses yazımlarını süreç genelinde tek bir event-context GUID’iyle işaretler, böylece kendi yankısını sizin değişikliğiniz sanıp kaydetmez; her geçiş bir nesil numarası taşır, böylece çoktan geçip gittiğiniz bir cihaz için sıraya girmiş bir geri yükleme uygulanmaz, atılır. Bkz. [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).
- **Belgelenmemiş iki Windows arayüzü, çapraz denetimle.** Windows’ta varsayılan cihazı ya da bir uygulamanın çıkışını değiştirmek için genel bir API yok. `IPolicyConfig` vtable’ı dört bağımsız gerçeklemeden yeniden kuruldu (üçü yuva yuva aynı; bir yöntemi atlayan dördüncüsü izlenmedi) ve gerçek donanımda gerçek bir geçişle doğrulandı ([ADR-0002](docs/ADR-0002-ipolicyconfig.md)). `AudioPolicyConfig` fabrikası EarTrumpet’in iki arayüz kimliğini izler; yönlendirme yuvaları SoundSwitch’in vtable’ı doğrudan dizinlemesiyle doğrulanır ([ADR-0006](docs/ADR-0006-per-app-routing.md)). İkisi de açılışta denenir; olmayan arayüz uygulamayı düşürmez, yalnızca kendi özelliğini kapatır. Bir süreci yönlendirmeden önce çekirdek süreci açar, oluşturulma zamanını ve okunabiliyorsa görüntüsünü denetler; böylece yeniden kullanılan bir süreç kimliği asla yönlendirilmez.
- **Mikrofon ses düzeyleri bilerek kaydedilmez.** Paylaşımlı moddaki bir kayıt akışında Windows her uygulamanın düzeyini mikrofonun kendi düzeyine bağlar; yani “Discord’un mikrofon düzeyi” mikrofonun düzeyidir ve uygulama başına geri yüklemek kayıt yapan diğer her uygulamayı da oynatırdı. Mikrofonlar listelenir, varsayılan giriş yapılabilir ve elle ayarlanabilir, ama hiçbir zaman kaydedilmez, geri yüklenmez ya da kilitlenmez ([ADR-0007](docs/ADR-0007-recording-devices.md)).
- **Sizinle çekişmeyen cihaz önceliği.** Kendi yaptığınız bir geçiş, listedeki bir cihaz takılana ya da çıkarılana, ya da seçtiğiniz cihaz gidene kadar geçerli kalır; bir cihaz değişikliğinden sonraki 5 saniye içinde gelen yeni varsayılan, sizin seçiminiz değil Windows’un yerine oturması sayılır; 10 saniyede 3 geçişten sonra kural bir dakika kenara çekilir ([ADR-0008](docs/ADR-0008-device-priority.md)).
- **Ölçülmüş bir bellek bütçesi.** Tepsi, kısayollar, köşe simgesi ve bildirimler GPU bağlamı olmayan düz Win32 iş parçacıklarıdır; egui panelinin OpenGL bağlamı yalnızca panel açıkken vardır: panel hiç açılmadıysa çalışma kümesi yaklaşık 14 MB. Panel bir kez açıldıktan sonra OpenGL sürücüsünün bellekte tuttuğu pay ölçüldü ve bütçe buna göre güncellendi ([ADR-0004](docs/ADR-0004-overlay-memory-budget.md), ayrıca [ADR-0003](docs/ADR-0003-ui-framework.md) ve [ADR-0005](docs/ADR-0005-corner-widget.md)).
- **Derlenmiş tek bir tablodan beş dil.** i18n kütüphanesi de kaynak dosyası da yok: her metin beş dilde birer sabitten oluşan tek bir kayıttır; sayılar ve adlar numaralı yer tutucularla, sayılan şeyler tekil/çoğul çiftleriyle yerleşir. Bir test her görünümü ve durumu her dilde çizer ve arayüzün kendi sözcüklerinden biri kesilirse başarısız olur; bir başkası tablonun dışında arayüze yazılmış büyük harfle başlayan bir metin bulursa başarısız olur ([docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#localization)).
- **Ne gönderdiğini tam olarak söyleyen bir güncelleme denetimi.** Varsayılan olarak kapalı. Açıkken GitHub’ın en son sürüm adresine üç sabit başlıkla tek bir HTTPS `GET` isteği gönderir; istek WinHTTP ile, çerezler, kimlik doğrulama ve yönlendirmeler kapalıyken yapılır ve hiçbir şey indirilmez ([ADR-0009](docs/ADR-0009-update-check.md)).

## Özellikler

- **Cihaz başına uygulama ses düzeyleri.** Ses düzeyi ve sessize alma, onları değiştirdiğiniz anda, ister Resonance’tan ister başka bir yerden olsun, uygulama ve çıkış cihazı başına kaydedilir; varsayılan çıkış değiştiğinde ya da uygulama yeni bir ses oturumu açtığında geri yüklenir. Şu an çalmayan uygulamaların kayıtlı ses düzeyleri, en son ne zaman görüldükleriyle birlikte listelenir ve silinebilir.
- **Ses düzeyini kilitle.** Bir uygulamanın bir cihazdaki kayıtlı ses düzeyini kilitler: başka bir uygulamanın ya da Windows ses karıştırıcısının yaptığı değişiklik geri alınır. Kilitle sürekli çekişen bir oturum saniyede en fazla dört kez geri alınır, sonra 30 saniye kendi haline bırakılır.
- **Uygulama başına çıkış.** Kuralların “Çıkış” seçimi, varsayılan cihaz hangisi olursa olsun bir uygulamayı seçilen çıkışta çaldırır; bunu EarTrumpet ve SoundSwitch’in de kullandığı belgelenmemiş `AudioPolicyConfig` arayüzüyle yapar. Windows bunu sunmuyorsa seçim devre dışı gösterilir ve geri kalan her şey çalışmaya devam eder. Çalan bir uygulamanın taşınması gerçek Windows’ta henüz canlı olarak doğrulanmadı ([ADR-0006](docs/ADR-0006-per-app-routing.md)).
- **Varsayılan cihazı değiştirme.** Paneldeki “Varsayılan yap”, köşe simgesinde bir tıklama ya da bir kısayol, bir çıkışı varsayılan cihaz yapar (öntanımlı olarak Windows’un üç rolünün hepsi için: konsol, multimedya ve iletişim). Windows özel arayüze izin vermezse Resonance yalnızca profil modunda çalışır: cihazı Windows’ta değiştirdiğinizde ses düzeyleri yine uygulanır.
- **Mikrofonlar.** Panelin Çıkış / Giriş anahtarı kayıt cihazlarını ve her birinden kayıt yapan uygulamaları ses düzeyi ve sessize alma durumuyla listeler; varsayılan giriş için “Varsayılan yap” sunar.
- **Cihaz önceliği.** Biri çıkışlar, biri girişler için, en çok istenen cihaz en üstte olan isteğe bağlı iki liste: listedeki bir cihaz takıldığında ya da varsayılan cihaz gittiğinde listedeki bağlı ilk cihaz varsayılan olur ve küçük bir bildirim bunu söyler.
- **Kısayollar.** Paneli göstermek (varsayılan `Ctrl+Alt+V`), sonraki çıkışa geçmek ve her çıkış cihazı için birer tane olmak üzere Windows’un her yerinde çalışan kısayollar. Resonance’ta zaten kullanılan ya da başka bir uygulamanın tuttuğu bir birleşim bildirilir, hiçbir zaman iki kez atanmaz.
- **Köşe simgesi.** Ekranın bir köşesinde 48 piksellik bir simge. Üzerine gelince bağlı çıkışları listeler, birine tıklayınca o cihaza geçer; simgeye tıklamak paneli açar; istenen yere sürüklenebilir, sağ tık menüsünden gizlenebilir. Kendi iş parçacığında GDI ile çizilir, GPU bağlamı yoktur.
- **Bildirimler.** Odağı hiç almayan küçük bir bildirim; bir geçişi (ya da geçişin olmadığını veya yarım kaldığını), cihaz önceliğinin yaptığı bir geçişi ya da duraklamayı ve yeni bulunan bir sürümü haber verir.
- **Temalar ve vurgu rengi.** Her birinin açık ve koyu tablosu olan altı tema (Mor, Gece, Grafit, Sakura, Kor, Orman), yedi vurgu renginden isteğe bağlı biri, ve “Windows’un açık/koyu modunu izle” ya da sabit Açık veya Koyu. Panelin opaklığı ve opak mod Ayarlar’dadır. Değişiklikler panele, köşe simgesine, bildirimlere ve tepsi simgesine anında uygulanır.
- **Profiller: dışa aktarma, içe aktarma, temizlik.** Kayıtlı ses düzeylerini, kilitleri ve çıkış seçimlerini (isteğe bağlı olarak ayarları da) bir JSON dosyasına dışa aktarın; bir dosyayı neyi ekleyip neyin yerini alacağını gösteren bir önizlemeyle Birleştir ya da Değiştir olarak içe aktarın; 7 günden bir yıla kadar (varsayılan 90 gün, ya da süresiz) görülmemiş uygulamaların ses düzeylerini her açılışta ya da istediğinizde silin. Kilitli ses düzeyleri, çıkış seçimi olan uygulamaların ses düzeyleri ve o an çalan hiçbir şey bu yolla silinmez.
- **Beş dil.** İngilizce, Türkçe, Almanca, Fransızca ve İspanyolca; Windows’un görüntüleme dilini izler ya da Ayarlar’dan sabitlenir, yeniden başlatma gerekmeden her yere anında uygulanır.
- **Güncelleme denetimi.** İsteğe bağlı, yaklaşık günde bir kez, ya da “Şimdi denetle” ile istendiğinde. Daha yeni bir sürüm Ayarlar’da sayfasının bağlantısıyla gösterilir, ayarlar dişlisinde bir nokta belirir ve her sürüm için bir kez bildirim çıkar.
- **Tepsi.** Etkin temayla çizilen bir tepsi simgesi; menüsünde “Resonance’ı aç” (panelin kısayoluyla), “Köşe simgesini göster”, “Windows ile başlat” ve “Resonance’tan çık”.
- **Windows ile başlatma ve tek kopya.** “Windows ile başlat” kullanıcıya özel tek bir `Run` kaydı yazar; biri çalışırken başlatılan ikinci kopya sessizce kapanır.

## Mimari

```mermaid
flowchart LR
    WASAPI["Windows ses sistemi<br/>WASAPI oturumları ve cihazları"]
    Private["IPolicyConfig ve AudioPolicyConfig<br/>(belgelenmemiş, açılışta denenir)"]

    subgraph coreCrate["resonance-core"]
        Core["Ses çekirdeği iş parçacığı (MTA)<br/>tüm ses COM işaretçileri burada"]
    end

    subgraph stateCrate["resonance-state"]
        Reducer["Reducer iş parçacığı<br/>StateManager, ProfileStore,<br/>ses kilidi, cihaz önceliği"]
        Persist["Kalıcılık iş parçacığı<br/>profiles.json: tmp, fsync, rename, .bak"]
    end

    subgraph uiCrate["resonance-ui"]
        Bridge["Snapshot köprüsü iş parçacığı"]
        Panel["Arayüz iş parçacığı: egui paneli<br/>OpenGL yalnızca açıkken"]
        Native["Tepsi, kısayol, köşe simgesi, bildirim<br/>Win32 iş parçacıkları, GPU yok"]
        Update["Güncelleme denetimi<br/>WinHTTP, isteğe bağlı"]
    end

    App["resonance-app<br/>iş parçacıklarını başlatır ve bağlar,<br/>tek kopya, otomatik başlatma, günlük"]

    WASAPI -- "COM geri çağrıları: AudioEvent" --> Reducer
    Core <--> WASAPI
    Core --> Private
    Core -- "AudioEvent" --> Reducer
    Reducer -- "CoreCommand" --> Core
    Reducer -- "yazımlar, 300 ms gecikmeyle" --> Persist
    Reducer -- "Snapshot" --> Bridge
    Bridge --> Panel
    Bridge --> Native
    Panel -- "UiCommand" --> Reducer
    Native -- "UiCommand" --> Reducer
    Update -- "UiCommand" --> Reducer
    App -.-> Core
    App -.-> Reducer
    App -.-> Bridge
```

Windows geri çağrılarını kendi iş parçacıklarında yapar; bu geri çağrılar yalnızca bir `AudioEvent` sıraya koyar ve döner. Ses tarafındaki her COM arayüz işaretçisi ses çekirdeği iş parçacığında durur; reducer ona bir `CoreCommand` gönderdiğinde ses düzeylerini uygular, cihaz değiştirir ve uygulamaları yönlendirir. Profil deposunun tek sahibi reducer’dır: değişiklikleri kaydeder, neyin geri yükleneceğine karar verir, ses kilidini ve cihaz önceliği kurallarını işletir, yazımları kalıcılık iş parçacığına verir ve her adımdan sonra salt okunur bir `Snapshot` yayımlar. Arayüz yalnızca snapshot okur ve `UiCommand` gönderir; egui paneli yalnızca açıkken vardır, tepsi, kısayol, köşe simgesi ve bildirim kendi Win32 mesaj döngülerinde çalışır. `resonance-state`, `windows` crate’i olmadan derlenir; bu yüzden durum makinesi düz olay akışlarıyla test edilir. İş parçacıkları, sahiplik, geri yükleme ve kural algoritmaları, depolama ve bunların gerekçeleri [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) dosyasındadır.

## Ekran görüntüleri

Görüntülerin hepsi, hiçbir pencere açılmadan, uygulamanın kendi çizim koduyla (egui paneli kendi üçgenlerinden CPU’da, köşe simgesi ve bildirim GDI ile) örnek cihaz ve uygulamalarla ekran dışında çizildi; örnekte uygulama simgesi olmadığından simgeler baş harf kutuları olarak görünür. `crates/resonance-ui` içindeki `readme_previews`, `readme_widget_previews` ve `readme_toast_previews` testleri üretir.

### Panel, çıkışlar

| Açık | Koyu |
|---|---|
| ![Kulaklık çıkışında panel: kilitli ses düzeyiyle Spotify, Discord, henüz kaydedilmemiş Firefox ve kayıtlı ama çalmayan Zoom, açık](docs/images/panel-outputs-tr-light.png) | ![Kulaklık çıkışında panel, koyu](docs/images/panel-outputs-tr-dark.png) |

### Panel, girişler

| Açık | Koyu |
|---|---|
| ![Varsayılan mikrofonun giriş görünümü: aynı düzeyde kayıt yapan Discord ve Firefox ve mikrofonun tek bir ses düzeyi olduğunu söyleyen not, açık](docs/images/panel-inputs-tr-light.png) | ![Varsayılan mikrofonun giriş görünümü, koyu](docs/images/panel-inputs-tr-dark.png) |

### Uygulama kuralları: ses kilidi ve çıkış

| Açık | Koyu |
|---|---|
| ![Spotify’ın kural kartı: Ses düzeyini kilitle açık, Çıkış listesi açık, açık](docs/images/app-rules-tr-light.png) | ![Spotify’ın kural kartı, koyu](docs/images/app-rules-tr-dark.png) |

### Ayarlar

| Açık | Koyu |
|---|---|
| ![Ayarlar: kısayollar, profiller, cihaz önceliği, dil, başlangıç seçenekleri ve tema, açık](docs/images/settings-tr-light.png) | ![Ayarlar, koyu](docs/images/settings-tr-dark.png) |

### Kısayollar

| Açık | Koyu |
|---|---|
| ![Kısayollar: paneli göster/gizle, sonraki cihaz, Hoparlörler ve Kulaklık için cihaz kısayolları, açık](docs/images/shortcuts-tr-light.png) | ![Kısayollar, koyu](docs/images/shortcuts-tr-dark.png) |

### Görünüm ve temalar

| Açık | Koyu |
|---|---|
| ![Görünüm: altı tema, vurgu renkleri ve açık/koyu seçimi, açık](docs/images/appearance-tr-light.png) | ![Görünüm, koyu](docs/images/appearance-tr-dark.png) |

Altı tema, soldan sağa ve yukarıdan aşağıya: Mor, Gece, Grafit, Sakura, Kor ve Orman.

| Açık | Koyu |
|---|---|
| ![Altı temanın her birinde panel, açık](docs/images/themes-light.png) | ![Altı temanın her birinde panel, koyu](docs/images/themes-dark.png) |

### Profiller

| Açık | Koyu |
|---|---|
| ![Profiller: ayarlarla dışa aktarma, içe aktarma, bir dışa aktarmanın sonucu ve iki kaydın silineceği saklama süresi, açık](docs/images/profiles-tr-light.png) | ![Profiller, koyu](docs/images/profiles-tr-dark.png) |

### Cihaz önceliği

| Açık | Koyu |
|---|---|
| ![Çıkışlar için açık cihaz önceliği: sırayla Kulaklık, USB Kulaklık Seti ve Hoparlörler, eklenebilecek bağlı olmayan bir TV, açık](docs/images/device-priority-tr-light.png) | ![Çıkışlar için cihaz önceliği, koyu](docs/images/device-priority-tr-dark.png) |

### Dil

| Açık | Koyu |
|---|---|
| ![Dil görünümü: Windows ile aynı, English, Türkçe, Deutsch, Français ve Español, açık](docs/images/language-tr-light.png) | ![Dil görünümü, koyu](docs/images/language-tr-dark.png) |

### Güncelleme denetimi

| Açık | Koyu |
|---|---|
| ![Güncellemeler bölümüne kaydırılmış ayarlar: Güncellemeleri denetle açık, yeni bir sürüm var, Şimdi denetle, Sürüm sayfasını aç ve denetimin ne gönderdiği, açık](docs/images/updates-tr-light.png) | ![Güncellemeler bölümüne kaydırılmış ayarlar, koyu](docs/images/updates-tr-dark.png) |

### Köşe simgesi

| | Açık | Koyu |
|---|---|---|
| Dururken | ![Dururken köşe simgesi, yuvarlak bir rozet, açık](docs/images/widget-rest-light.png) | ![Dururken köşe simgesi, koyu](docs/images/widget-rest-dark.png) |
| Üzerine gelince | ![Çıkış listesine büyümüş köşe simgesi: Kulaklık varsayılan olarak işaretli, imleç USB Kulaklık Seti üzerinde, açık](docs/images/widget-hover-tr-light.png) | ![Çıkış listesine büyümüş köşe simgesi, koyu](docs/images/widget-hover-tr-dark.png) |

### Bildirim

| Açık | Koyu |
|---|---|
| ![USB Kulaklık Seti’ne geçişi onaylayan bildirim, açık](docs/images/toast-tr-light.png) | ![USB Kulaklık Seti’ne geçişi onaylayan bildirim, koyu](docs/images/toast-tr-dark.png) |

Tepsi menüsü Windows’un kendi menüsüdür ve bu ekran dışı çizimin parçası değildir.

## Gereksinimler

- Windows 10 ya da Windows 11, 64 bit (x86-64).
- Kaynaktan derlemek için: MSVC araç zinciriyle, kararlı kanalda Rust 1.95 ya da üstü (`rust-toolchain.toml` kararlı kanalı seçer).

## Kurulum

**Bir sürümden.** [Releases](https://github.com/ayberkaarda/ResonancePI/releases) sayfasındaki her etiketli sürüm `resonance-<sürüm>-x86_64-windows.zip` dosyasını ve onun `.sha256` dosyasını taşır. ZIP’in içinde `resonance-app.exe`, `LICENSE-MIT`, `LICENSE-APACHE` ve `README.md` vardır. Kurulum programı yok: ZIP’i istediğiniz yere açın ve programı [Kullanım](#kullanım) bölümündeki gibi `--overlay` ile başlatın; yalnızca çift tıklamak ona bir mod vermez ve program hiçbir şey göstermeden kapanır. İndirdiğiniz dosyayı PowerShell’de denetlemek için `(Get-FileHash resonance-<sürüm>-x86_64-windows.zip).Hash` çıktısını `.sha256` dosyasının ilk sözcüğüyle karşılaştırın.

Sürüm derlemeleri varsayılan cihazı değiştirmeyi ve uygulama başına çıkışı (`switching` ve `app-routing` özellikleri) içerir; ayrıntılar [docs/RELEASING.md](docs/RELEASING.md) dosyasında.

**WinGet.** `AyberkArda.Resonance` paketi için bildirim şablonları [packaging/winget](packaging/winget) klasöründedir. Bir sürüm WinGet topluluk deposuna gönderilip kabul edildiğinde `winget install AyberkArda.Resonance` onu kurar ve `resonance` komut kısaltmasını ekler; uygulama bu kısaltmayla `resonance --overlay` olarak başlatılır.

## Kullanım

```powershell
resonance-app.exe --overlay
```

`--overlay` uygulamayı başlatır: ses arka ucu, tepsi simgesi, kısayollar ve köşe simgesi. Panel `Ctrl+Alt+V` ile, köşe simgesine tıklayarak ya da tepsi menüsündeki “Resonance’ı aç” ile açılır; Escape ya da kapatma düğmesiyle kapanır.

- Bir cihaz sekmesi seçin, sonra bir uygulamanın kaydırıcısını oynatın ya da sesini kapatın; o ses düzeyi artık o cihaz için kayıtlıdır. Uygulama adının ardındaki nokta kayıtlı bir ses düzeyini, asma kilit kilitli olanı gösterir; alttaki satır cihazda kaç ses düzeyinin kayıtlı olduğunu sayar.
- Sessize alma düğmesinin yanındaki kurallar düğmesi uygulamanın kartını açar: “Ses düzeyini kilitle” ve “Çıkış”.
- Başlık çubuğundaki Çıkış / Giriş anahtarı mikrofonları gösterir.
- Dişli Ayarlar’ı açar: Kısayollar, Profiller, Cihaz önceliği, Dil, başlangıç, Görünüm (tema, opaklık, opak mod) ve Güncellemeler.
- “Windows ile başlat” (Ayarlar’da ya da tepsi menüsünde) oturum açılışında `resonance-app.exe --overlay` komutunu çalıştırır.

Kayıtlı ses düzeyleri ve ayarlar `%APPDATA%\Resonance\profiles.json` dosyasında tutulur. Arka ucu arayüz olmadan denetlemek için iki mod daha vardır: `--dump-events` yalnızca ses çekirdeğini başlatıp cihaz ve oturum olaylarını yazdırır, `--run` ise tüm arka ucu arayüz olmadan çalıştırır. `resonance-app --help` bunları açıklar; `RESONANCE_LOG` günlük süzgecini ayarlar (varsayılan `info`).

`resonance-app.exe` bir Windows GUI programıdır ve komut satırında her zaman bir mod ister. `--overlay` ile (“Windows ile başlat” onu böyle çalıştırır) konsol penceresi açmaz; başlatılamazsa nedenini bir ileti kutusu söyler. Mod verilmezse, örneğin Gezgin’de çift tıklandığında, hiçbir şey göstermeden bir hata koduyla hemen kapanır; Gezgin’den başlatmak için hedefi `--overlay` ile biten bir kısayol kullanın. `--help`, `--run` ve `--dump-events` çıktılarını kendilerini başlatan terminale yazar. cmd ve PowerShell bir GUI programını beklemez; bu yüzden etkileşimli modu `start /wait resonance-app --run` (cmd) ya da `Start-Process -NoNewWindow -Wait resonance-app -ArgumentList --run` (PowerShell) ile başlatın. Günlük standart hataya yazılır; `resonance-app --overlay 2> resonance.log` onu bir dosyada tutar. Windows PowerShell 5.1’in `>` yönlendirmesi GUI programını beklemez; orada standart hatayı çıktıyla birlikte yönlendirin: `resonance-app --overlay 2>&1 | ForEach-Object { "$_" } | Out-File resonance.log` (`ForEach-Object` her günlük satırını düz metin olarak tutar).

## Teknoloji

| Bölüm | Yol | Teknoloji |
|---|---|---|
| ses çekirdeği | [`crates/resonance-core`](crates/resonance-core) | Rust 2021; WASAPI, MMDevice ve özel `IPolicyConfig` ile WinRT `AudioPolicyConfig` arayüzleri için `windows` 0.62.2 (sabitlenmiş); tüm crate’lerin paylaştığı mesaj türleri |
| durum | [`crates/resonance-state`](crates/resonance-state) | Reducer, profil deposu, kurallar, cihaz önceliği, profil aktarımı, JSON deposu; `serde`, `serde_json`, `crossbeam-channel`; `windows` bağımlılığı yok |
| arayüz | [`crates/resonance-ui`](crates/resonance-ui) | Panel için glow (OpenGL) çiziciyle egui ve eframe 0.36.2; köşe simgesi ve bildirimler için GDI ile çizilen Win32 katmanlı pencereler; `tray-icon` 0.25; güncelleme denetimi için WinHTTP; Segoe UI Variable, yoksa gömülü Inter yazı tipi |
| uygulama | [`crates/resonance-app`](crates/resonance-app) | İş parçacıklarını bağlar; tek kopya kilidi, otomatik başlatma kaydı, panik kancası, `tracing` günlüğü |
| CI ve sürüm | [`.github/workflows`](.github/workflows) | `windows-latest` üzerinde GitHub Actions: biçim, Clippy ve testler varsayılan ve tüm özelliklerle, `cargo deny`; bir etiket sürüm derlemesini, ZIP’i ve sağlama toplamını başlatır |
| paketleme | [`packaging/winget`](packaging/winget) | WinGet bildirim şablonları (taşınabilir ZIP) |

## Kaynaktan derleme ve test

```powershell
# CI'ın çalıştırdığı: "fmt, clippy, test" işi
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# "clippy, test (all features)" işi: switching ve app-routing kodu da
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features

# "cargo deny" işi: lisanslar, güvenlik bildirimleri, yasaklar ve kaynaklar
cargo deny check

# Yayımlanan ZIP'teki özelliklerle sürüm derlemesi
cargo build --release -p resonance-app --locked --features resonance-core/switching,resonance-core/app-routing
```

Düz bir `cargo build`, belgelenmemiş arayüzleri kullanan `switching` ve `app-routing` özelliklerini dışarıda bırakır; o derleme uygulama başına çıkış olmadan, yalnızca profil modunda çalışır. Testler kısayol tablosunun, dosya pencerelerinin ve ağın yerine sahte karşılıklar kullanır.

Yukarıdaki ekran görüntüleri yok sayılan önizleme testleriyle yeniden üretilir (PowerShell’de değişkeni `$env:RESONANCE_PREVIEW_DIR = "<klasör>"` ile ayarlayın):

```sh
RESONANCE_PREVIEW_DIR=<klasör> cargo test -p resonance-ui readme_ -- --ignored
```

`crates/resonance-ui` içindeki diğer yok sayılan `*_previews` testleri her görünümü her dilde ve durumda gözden geçirmek için çizer. Gerçek cihaz, gerçek masaüstü ya da başka ekran ölçekleri gerektiren denetimler sonuçlarıyla birlikte [docs/TEST-MATRIX.md](docs/TEST-MATRIX.md) dosyasında listelenir.

## Gizlilik

- Telemetri, hesap ya da analiz yok.
- Tek ağ isteği güncelleme denetimidir; o da yalnızca onu açtığınızda ya da “Şimdi denetle”ye bastığınızda: `User-Agent: Resonance/<sürüm>`, `Accept: application/vnd.github+json` ve `X-GitHub-Api-Version: 2022-11-28` başlıklarıyla tek bir `GET https://api.github.com/repos/ayberkaarda/ResonancePI/releases/latest`. Çerez, kimlik bilgisi, tanımlayıcı, ayar, cihaz adı ya da uygulama adı gönderilmez; yönlendirmeler izlenmez. GitHub, her bağlantıda olduğu gibi isteğin geldiği adresi görür.
- İstek WinHTTP’yi ve sistemin proxy ayarlarını kullanır, birkaç saniye içinde yanıt gelmezse vazgeçer. “Ayarları otomatik olarak algıla” açıksa (Windows’un varsayılanı), Windows önce ağınızda bir proxy arayabilir (WPAD) ve onun yapılandırma dosyasını yükleyebilir; proxy kullanılıyorsa proxy, isteğin `api.github.com` için olduğunu görür.
- Kayıtlı ses düzeyleri ve ayarlar `%APPDATA%\Resonance\profiles.json` dosyasında kalır (yanında önceki sürümün `.bak` kopyası, kaydederken de bir `.tmp` dosyası bulunur). Günlük yalnızca standart hataya yazılır ve ancak yönlendirirseniz saklanır. Bu dosya, seçtiğiniz bir dosyaya kaydettiğiniz profil dışa aktarması (yanında geçici bir adla yazılıp sonra yerine taşınır) ve “Windows ile başlat”ın eklediği `Run` kaydı dışında hiçbir şey yazılmaz.

## Bilinen sınırlamalar

- **Cihaz değiştirme belgelenmemiş bir arayüze bağlıdır.** Windows’ta varsayılan ses cihazını değiştirmek için genel bir API yok; Resonance, EarTrumpet ve SoundSwitch gibi diğer ses cihazı değiştiricilerin de kullandığı özel `IPolicyConfig` arayüzünü kullanır. Açılışta denetlenir; bir Windows güncellemesi onu kaldırırsa Resonance yalnızca profil modunda çalışır ve cihazı Windows’ta değiştirdiğinizde ses düzeylerini yine geri yükler.
- **Uygulama başına çıkış başka bir belgelenmemiş arayüze bağlıdır** (`Windows.Media.Internal.AudioPolicyConfig`). O yoksa “Çıkış” seçimi devre dışı gösterilir, geri kalan her şey çalışır. Zaten çalan bir akışın, Windows onu taşımadan önce yeniden başlaması gerekebilir. Yönlendirme, iki arayüz kimliğinin hiçbiriyle gerçek Windows’ta henüz canlı olarak doğrulanmadı ([ADR-0006](docs/ADR-0006-per-app-routing.md), [docs/TEST-MATRIX.md](docs/TEST-MATRIX.md)).
- **Mikrofon ses düzeyleri uygulama başına değildir.** Windows her uygulamanın kayıt düzeyini mikrofonun kendi düzeyine bağlar ([Microsoft belgeleri](https://learn.microsoft.com/en-us/windows/win32/api/endpointvolume/nn-endpointvolume-iaudioendpointvolume)); Resonance bunları gösterir ve değiştirir, ama hiçbir zaman kaydetmez ya da geri yüklemez.
- **Önceki bir sürüme dönmek** hatırlanan mikrofonları unutturur (o sürüm onları tanımaz); tüm çıkış ses düzeyleri korunur.
- **Oturum başına değil, çalıştırılabilir dosya başına tek kayıt.** Aynı anda birkaç ses oturumu açan bir uygulama tek bir kayıtlı ses düzeyini ve sessize alma durumunu paylaşır.
- **Korumalı, yükseltilmiş yetkili ya da kum havuzundaki süreçler** adıyla tanınamayabilir. Oturumları o çalıştırma boyunca gösterilir ve denetlenir, ama onlar için ses düzeyi kaydedilmez; bir süreç kimliği kalıcı bir kimlik değildir.
- **Panel Windows ekran ölçeklendirmesiyle büyümez.** %125, %150 ve üstünde de sabit boyutta kalır.
- **Köşe simgesinin cihaz satırları aynı simgeyi kullanır.** Kulaklığı hoparlörden güvenilir biçimde ayırt eden bir bilgi yok; bu yüzden her satır cihazın adını gösterir.
- **Her yol gerçek donanımda denenmedi.** Ses kilidi, uygulama başına çıkış, cihaz önceliği, mikrofonlar, profil aktarımı ve güncelleme denetimi birim testleriyle kapsanır; açık kalan donanım ve masaüstü denetimleri [docs/TEST-MATRIX.md](docs/TEST-MATRIX.md) dosyasında *pending* olarak işaretlidir. ADR-0004’teki bellek değerleri tek bir AMD ekran kartında ölçüldü, başka sürücülerde farklı olacaktır.
- **Kimlik bilgisi isteyen proxy’ler** güncelleme denetimiyle kullanılamaz; denetim hiçbir zaman kimlik bilgisi göndermez ve bu durumda GitHub’a ulaşılamadığını bildirir.

## Proje yapısı

```text
ResonancePI/
├── crates/
│   ├── resonance-core/      Ses çekirdeği iş parçacığı, cihaz ve oturum kancaları, özel arayüz bağları, mesaj türleri
│   ├── resonance-state/     Reducer, profil deposu, ses kilidi, cihaz önceliği, profil aktarımı, JSON deposu
│   ├── resonance-ui/        egui paneli, GDI köşe simgesi ve bildirimleri, tepsi, kısayollar, temalar, dil tablosu, güncelleme denetimi
│   └── resonance-app/       Çalıştırılabilir dosya: bağlantılar, tek kopya, otomatik başlatma, panik kancası, günlük
├── docs/                    Mimari, ADR’ler, test matrisi, sürüm adımları, README görüntüleri
├── packaging/winget/        WinGet bildirim şablonları
├── .github/workflows/       CI (ci.yml) ve sürüm (release.yml)
├── deny.toml                cargo-deny kuralları
└── rust-toolchain.toml      Kararlı araç zinciri
```

## Belgeler

| Belge | İçerik |
|---|---|
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | İş parçacıkları ve sahiplik, panelin yaşam döngüsü, köşe simgesi, kısayollar ve bildirimler, uygulama kuralları, kayıt cihazları, cihaz önceliği, profiller, temalar, dil desteği, kalıcılık, güncelleme denetimi, sağlamlaştırma |
| [ADR-0001](docs/ADR-0001-language.md) | Uygulama dili olarak Rust |
| [ADR-0002](docs/ADR-0002-ipolicyconfig.md) | Belgelenmemiş `IPolicyConfig` ile varsayılan cihazı değiştirme |
| [ADR-0003](docs/ADR-0003-ui-framework.md) | glow çiziciyle egui ve eframe |
| [ADR-0004](docs/ADR-0004-overlay-memory-budget.md) | Güncellenen bellek bütçesi ve OpenGL sürücüsünün bellekte tuttuğu pay |
| [ADR-0005](docs/ADR-0005-corner-widget.md) | egui olmadan çizilen kalıcı bir köşe simgesi |
| [ADR-0006](docs/ADR-0006-per-app-routing.md) | Belgelenmemiş `AudioPolicyConfig` ile uygulama başına çıkış |
| [ADR-0007](docs/ADR-0007-recording-devices.md) | Kayıt cihazları gösterilir ve değiştirilir, ama ses düzeyleri hiçbir zaman kaydedilmez |
| [ADR-0008](docs/ADR-0008-device-priority.md) | Cihaz önceliği: elle yapılan seçim kazanır ve kural açılışta uygulanır |
| [ADR-0009](docs/ADR-0009-update-check.md) | İsteğe bağlı güncelleme denetimi: tek istek, WinHTTP |
| [docs/TEST-MATRIX.md](docs/TEST-MATRIX.md) | Gerçek donanımda yapılan elle denetimler, yöntem ve sonuçlarıyla; bekleyenler |
| [docs/RELEASING.md](docs/RELEASING.md) | Sürüm yayımlama ve WinGet’e gönderme |

Belgeler İngilizcedir.

## Lisans

[MIT Lisansı](LICENSE-MIT) ya da [Apache Lisansı, Sürüm 2.0](LICENSE-APACHE) altında, tercihinize göre lisanslanmıştır. Gömülü Inter yazı tipi SIL Open Font License 1.1 altındadır ([lisansı](crates/resonance-ui/assets/Inter-LICENSE.txt)). `cargo deny check licenses` tüm üçüncü taraf bağımlılıkların lisanslarını listeler.
