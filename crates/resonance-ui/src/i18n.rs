//! User-facing copy in English, Turkish, German, French, and Spanish.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum Lang {
    #[default]
    En,
    Tr,
    De,
    Fr,
    Es,
}

impl Lang {
    pub(crate) const ALL: [Self; 5] = [Self::En, Self::Tr, Self::De, Self::Fr, Self::Es];

    pub(crate) fn from_bcp47(tag: &str) -> Option<Self> {
        let primary = tag.split('-').next()?;
        Self::ALL.into_iter().find(|lang| {
            let code = match lang {
                Self::En => "en",
                Self::Tr => "tr",
                Self::De => "de",
                Self::Fr => "fr",
                Self::Es => "es",
            };
            code.eq_ignore_ascii_case(primary)
        })
    }

    pub(crate) fn native_name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::Tr => "Türkçe",
            Self::De => "Deutsch",
            Self::Fr => "Français",
            Self::Es => "Español",
        }
    }
}

macro_rules! catalog {
    ($($key:ident => [$en:literal, $tr:literal, $de:literal, $fr:literal, $es:literal $(,)?];)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum Key {
            $($key,)+
        }

        pub(crate) fn tr(lang: Lang, key: Key) -> &'static str {
            match key {
                $(Key::$key => match lang {
                    Lang::En => $en,
                    Lang::Tr => $tr,
                    Lang::De => $de,
                    Lang::Fr => $fr,
                    Lang::Es => $es,
                },)+
            }
        }

        #[cfg(test)]
        const ALL_KEYS: &[Key] = &[$(Key::$key,)+];
    };
}

catalog! {
    // English, Turkish, German, French, Spanish.
    // Overlay and playback devices.
    ProductName => ["Resonance", "Resonance", "Resonance", "Resonance", "Resonance"];
    Close => ["Close", "Kapat", "Schließen", "Fermer", "Cerrar"];
    SettingsTitle => ["Settings", "Ayarlar", "Einstellungen", "Paramètres", "Ajustes"];
    BackToApps => [
        "Back to apps",
        "Uygulamalara dön",
        "Zurück zu Apps",
        "Retour aux applis",
        "Volver a las apps",
    ];
    BackToSettings => [
        "Back to settings",
        "Ayarlara dön",
        "Zurück zu Einstellungen",
        "Retour aux paramètres",
        "Volver a ajustes",
    ];
    Starting => ["Starting", "Başlatılıyor", "Startet", "Démarrage", "Iniciando"];
    WaitingForAudioCore => [
        "Waiting for the audio core…",
        "Ses altyapısı bekleniyor…",
        "Warten auf den Audiodienst…",
        "En attente du moteur audio…",
        "Esperando al motor de audio…",
    ];
    NoPlaybackDevices => [
        "No playback devices",
        "Ses çıkış aygıtı yok",
        "Keine Audiowiedergabegeräte",
        "Aucun périphérique de sortie",
        "Sin dispositivos de salida",
    ];
    ConnectPlaybackDevice => [
        "Connect speakers or headphones and they appear here.",
        "Hoparlör veya kulaklık bağlayın, burada görünsün.",
        "Schließen Sie Lautsprecher oder Kopfhörer an.",
        "Branchez des enceintes ou un casque pour les afficher ici.",
        "Conecta altavoces o auriculares para verlos aquí.",
    ];
    ProfileOnlyMode => [
        "Profile-only mode",
        "Yalnızca profil modu",
        "Nur Profile",
        "Mode profil uniquement",
        "Modo solo perfil",
    ];
    ProfileOnlyDeviceHelp => [
        "Windows did not allow switching devices from here. Levels still follow when you switch in Windows.",
        "Windows burada aygıt değiştirmeye izin vermedi. Windows'ta aygıt değiştirince ses düzeyleri de güncellenir.",
        "Windows erlaubt hier keinen Gerätewechsel. Beim Wechsel in Windows werden die Lautstärken weiter angepasst.",
        "Windows bloque le changement de périphérique ici. Les niveaux suivent les changements faits dans Windows.",
        "Windows impide cambiar de dispositivo aquí. Los niveles se ajustan al cambiarlo en Windows.",
    ];
    MoreDevices => [
        "More devices",
        "Diğer aygıtlar",
        "Weitere Geräte",
        "Autres périphériques",
        "Más dispositivos",
    ];
    DeviceDefaultName => [
        "{0} (default)",
        "{0} (varsayılan)",
        "{0} (Standard)",
        "{0} (par défaut)",
        "{0} (predeterminado)",
    ];
    DefaultOutput => [
        "Default output",
        "Varsayılan çıkış",
        "Standardausgabe",
        "Sortie par défaut",
        "Salida predeterminada",
    ];
    WindowsDefaultOutput => [
        "Default, set in Windows",
        "Varsayılan, Windows'ta ayarlı",
        "Standard laut Windows",
        "Par défaut dans Windows",
        "Predeterminado en Windows",
    ];
    MakeDefault => [
        "Make default",
        "Varsayılan yap",
        "Als Standard",
        "Définir par défaut",
        "Fijar por defecto",
    ];
    MakeDefaultHint => [
        "Make this the default playback device",
        "Bu aygıtı varsayılan ses çıkışı yap",
        "Als Standardwiedergabegerät festlegen",
        "Définir comme périphérique de sortie par défaut",
        "Usar como dispositivo de salida predeterminado",
    ];
    DeviceActive => ["Active", "Etkin", "Aktiv", "Actif", "Activo"];
    DeviceDisabled => ["Disabled", "Devre dışı", "Deaktiviert", "Désactivé", "Deshabilitado"];
    DeviceNotPresent => ["Not present", "Mevcut değil", "Nicht vorhanden", "Absent", "Ausente"];
    DeviceUnplugged => [
        "Unplugged",
        "Bağlı değil",
        "Nicht eingesteckt",
        "Débranché",
        "Desenchufado",
    ];
    DeviceNotConnected => [
        "Not connected",
        "Bağlı değil",
        "Nicht verbunden",
        "Non connecté",
        "No conectado",
    ];
    DeviceDetailNotConnected => [
        "{0} · Not connected",
        "{0} · Bağlı değil",
        "{0} · Nicht verbunden",
        "{0} · Non connecté",
        "{0} · No conectado",
    ];
    OutputDevice => [
        "Output device",
        "Çıkış aygıtı",
        "Ausgabegerät",
        "Périphérique de sortie",
        "Dispositivo de salida",
    ];
    OutputDevices => [
        "Output devices",
        "Çıkış aygıtları",
        "Ausgabegeräte",
        "Périphériques de sortie",
        "Dispositivos de salida",
    ];
    Default => ["Default", "Varsayılan", "Standard", "Par défaut", "Por defecto"];

    // Session controls, rules, and saved levels.
    ProcessWithPid => ["Process {0}", "İşlem {0}", "Prozess {0}", "Processus {0}", "Proceso {0}"];
    UnknownAppInitial => ["?", "?", "?", "?", "?"];
    SavedNotPlaying => [
        "Saved, not playing",
        "Kayıtlı, ses çalmıyor",
        "Gespeichert, inaktiv",
        "Enregistrés, sans son",
        "Guardadas, sin sonido",
    ];
    RulesForApp => [
        "Rules for {0}",
        "{0} kuralları",
        "Regeln für {0}",
        "Règles pour {0}",
        "Reglas de {0}",
    ];
    RoutedToDevice => ["on {0}", "Çıkış: {0}", "auf {0}", "sur {0}", "en {0}"];
    LockedLevelHint => [
        "Level locked: changes from other apps are undone",
        "Düzey kilitli: Diğer uygulamaların değişiklikleri geri alınır",
        "Lautstärke gesperrt: Änderungen anderer Apps werden rückgängig gemacht",
        "Niveau verrouillé : les modifications des autres applis sont annulées",
        "Nivel bloqueado: se deshacen los cambios de otras apps",
    ];
    RoutedToDeviceHint => [
        "Plays on this device whichever device is the default",
        "Varsayılan aygıt ne olursa olsun ses bu aygıttan çalar",
        "Spielt auf diesem Gerät, unabhängig von der Standardausgabe",
        "Utilise cette sortie quel que soit le périphérique par défaut",
        "Reproduce en este dispositivo sea cual sea el predeterminado",
    ];
    SavedForDevice => [
        "Saved for this device",
        "Bu aygıt için kayıtlı",
        "Für dieses Gerät gespeichert",
        "Enregistré pour ce périphérique",
        "Guardado en este dispositivo",
    ];
    PlayingNotSavedYet => [
        "Playing, not saved yet",
        "Ses çalıyor, henüz kayıtsız",
        "Spielt, noch nicht gespeichert",
        "En cours, pas encore enregistré",
        "En reproducción, sin guardar",
    ];
    NoStableAppName => [
        "No stable name, this run only",
        "Kalıcı ad yok, yalnızca bu oturumda",
        "Kein fester Name, nur diesmal",
        "Pas de nom fixe, pour cette session",
        "Sin nombre fijo, solo esta sesión",
    ];
    SessionNotPlaying => [
        "This session is not currently playing",
        "Bu oturum şu anda ses çalmıyor",
        "Diese Sitzung spielt gerade nichts ab",
        "Cette session ne produit aucun son",
        "Esta sesión no reproduce audio",
    ];
    AppVolume => [
        "{0} volume",
        "{0} ses düzeyi",
        "Lautstärke von {0}",
        "Volume de {0}",
        "Volumen de {0}",
    ];
    LockVolume => [
        "Lock volume",
        "Ses düzeyini kilitle",
        "Lautstärke sperren",
        "Verrouiller le volume",
        "Bloquear volumen",
    ];
    LockVolumeHint => [
        "Undo changes other apps make to this level",
        "Diğer uygulamaların bu düzeydeki değişikliklerini geri al",
        "Lautstärkeänderungen anderer Apps rückgängig machen",
        "Annuler les changements de niveau des autres applis",
        "Deshacer los cambios de otras apps en este nivel",
    ];
    PlayOn => ["Play on", "Çıkış", "Ausgabe", "Sortie", "Salida"];
    RoutingUnavailable => [
        "Not available on this version of Windows.",
        "Bu Windows sürümünde kullanılamıyor.",
        "In dieser Windows-Version nicht verfügbar.",
        "Indisponible sur cette version de Windows.",
        "No disponible en esta versión de Windows.",
    ];
    RoutingUnknown => [
        "Unavailable",
        "Kullanılamıyor",
        "Nicht verfügbar",
        "Indisponible",
        "No disponible",
    ];
    RulesHint => [
        "Rules: lock the level, choose the output",
        "Kurallar: Ses düzeyini kilitle, çıkışı seç",
        "Regeln: Lautstärke sperren, Ausgabe wählen",
        "Règles : verrouiller le niveau, choisir la sortie",
        "Reglas: bloquear nivel y elegir salida",
    ];
    Muted => ["Muted", "Sessiz", "Stumm", "Muet", "Silenciado"];
    Mute => ["Mute", "Sesi kapat", "Stumm", "Couper", "Silenciar"];
    Unmute => ["Unmute", "Sesi aç", "Ton an", "Rétablir le son", "Activar sonido"];
    ForgetSavedLevel => [
        "Forget saved level",
        "Kayıtlı düzeyi sil",
        "Pegel vergessen",
        "Oublier le niveau",
        "Olvidar nivel",
    ];
    ForgetSavedLevelHint => [
        "Forget the saved level for this device",
        "Bu aygıtın kayıtlı ses düzeyini sil",
        "Gespeicherten Pegel für dieses Gerät vergessen",
        "Oublier le niveau enregistré pour ce périphérique",
        "Olvidar el nivel guardado para este dispositivo",
    ];
    NothingPlayingOn => [
        "Nothing playing on {0}",
        "Ses çalmıyor: {0}",
        "Keine Wiedergabe auf {0}",
        "Aucun son sur {0}",
        "Sin reproducción en {0}",
    ];
    AppsAppearWhenPlaying => [
        "Apps show up here as soon as they make a sound.",
        "Uygulamalar ses çalmaya başlayınca burada görünür.",
        "Apps erscheinen hier, sobald sie Ton abspielen.",
        "Les applis s’affichent ici dès qu’elles émettent un son.",
        "Las apps aparecen aquí en cuanto emiten sonido.",
    ];
    SavedLevelsApplyOnStart => [
        "Saved levels that apply when these start",
        "Bu uygulamalar açılınca kayıtlı düzeyler uygulanır",
        "Gespeicherte Pegel für den Start dieser Apps",
        "Niveaux enregistrés appliqués au lancement",
        "Niveles guardados para cuando se inicien",
    ];
    LiveLevelsSavedOn => [
        "{0} of {1} saved on {2}",
        "{2}: {0}/{1} kayıtlı",
        "{0} von {1} auf {2} gespeichert",
        "{0} sur {1} enregistrés pour {2}",
        "{0} de {1} guardados en {2}",
    ];
    SavedLevelsOn => [
        "{0} saved on {1}",
        "{1}: {0} kayıtlı",
        "{0} auf {1} gespeichert",
        "{0} enregistrés pour {1}",
        "{0} guardados en {1}",
    ];
    NothingSavedOn => [
        "Nothing saved on {0}",
        "{0}: Kayıt yok",
        "Nichts auf {0} gespeichert",
        "Rien d’enregistré pour {0}",
        "Nada guardado en {0}",
    ];

    // Settings and appearance.
    KeyboardSection => ["Keyboard", "Klavye", "Tastatur", "Clavier", "Teclado"];
    StartupSection => ["Startup", "Başlangıç", "Autostart", "Démarrage", "Inicio"];
    StartWithWindows => [
        "Start with Windows",
        "Windows ile başlat",
        "Mit Windows starten",
        "Démarrer avec Windows",
        "Iniciar con Windows",
    ];
    ShowCornerIcon => [
        "Show corner icon",
        "Köşe simgesini göster",
        "Ecksymbol anzeigen",
        "Afficher l’icône du coin",
        "Mostrar icono de esquina",
    ];
    AppearanceTitle => ["Appearance", "Görünüm", "Darstellung", "Apparence", "Apariencia"];
    OpaqueMode => ["Opaque mode", "Opak mod", "Deckender Modus", "Mode opaque", "Modo opaco"];
    DragTitleBar => [
        "Drag the title bar to move the panel.",
        "Paneli taşımak için başlık çubuğunu sürükleyin.",
        "Zum Verschieben die Titelleiste ziehen.",
        "Faites glisser la barre de titre pour déplacer le panneau.",
        "Arrastra la barra de título para mover el panel.",
    ];
    Theme => ["Theme", "Tema", "Design", "Thème", "Tema"];
    ThemeWithName => ["Theme, {0}", "Tema, {0}", "Design, {0}", "Thème, {0}", "Tema, {0}"];
    NamedTheme => ["{0} theme", "{0} teması", "Design {0}", "Thème {0}", "Tema {0}"];
    Accent => ["Accent", "Vurgu", "Akzent", "Accent", "Acento"];
    NamedAccent => ["{0} accent", "{0} vurgu rengi", "Akzent {0}", "Accent {0}", "Acento {0}"];
    ThemeDefault => [
        "Theme default",
        "Tema varsayılanı",
        "Designstandard",
        "Par défaut du thème",
        "Predeterminado del tema",
    ];
    AppearanceAppliesNow => [
        "Applies at once; nothing restarts.",
        "Hemen uygulanır, yeniden başlatma gerekmez.",
        "Gilt sofort, ohne Neustart.",
        "S’applique aussitôt, sans redémarrage.",
        "Se aplica al instante, sin reiniciar.",
    ];
    FollowWindowsTheme => [
        "Follow Windows light/dark",
        "Windows görünümünü izle",
        "Windows-Hell/Dunkel übernehmen",
        "Suivre le mode clair/sombre de Windows",
        "Seguir modo claro/oscuro de Windows",
    ];
    FollowWindowsThemeHint => [
        "Picks the theme's light or dark table.",
        "Temanın açık veya koyu sürümünü seçer.",
        "Wählt die helle oder dunkle Variante des Designs.",
        "Choisit la variante claire ou sombre du thème.",
        "Elige la variante clara u oscura del tema.",
    ];
    ThemeVariant => ["Use", "Mod", "Modus", "Mode", "Modo"];
    ThemeLight => ["Light", "Açık", "Hell", "Clair", "Claro"];
    ThemeDark => ["Dark", "Koyu", "Dunkel", "Sombre", "Oscuro"];
    Opacity => ["Opacity", "Opaklık", "Deckkraft", "Opacité", "Opacidad"];
    ColorViolet => ["Violet", "Mor", "Violett", "Violet", "Violeta"];
    ThemeMidnight => ["Midnight", "Gece yarısı", "Mitternacht", "Minuit", "Medianoche"];
    ThemeGraphite => ["Graphite", "Grafit", "Graphit", "Graphite", "Grafito"];
    ThemeSakura => ["Sakura", "Sakura", "Sakura", "Sakura", "Sakura"];
    ThemeEmber => ["Ember", "Kor", "Glut", "Braise", "Brasa"];
    ThemeForest => ["Forest", "Orman", "Wald", "Forêt", "Bosque"];
    AccentCyan => ["Cyan", "Camgöbeği", "Cyan", "Cyan", "Cian"];
    AccentMint => ["Mint", "Nane", "Minze", "Menthe", "Menta"];
    AccentOrange => ["Orange", "Turuncu", "Orange", "Orange", "Naranja"];
    AccentRose => ["Rose", "Gül pembesi", "Rosa", "Rose", "Rosa"];
    AccentGold => ["Gold", "Altın", "Gold", "Or", "Oro"];
    AccentSky => ["Sky", "Gök mavisi", "Himmelblau", "Bleu ciel", "Celeste"];

    // Shortcut settings and recording.
    ShortcutsTitle => ["Shortcuts", "Kısayollar", "Tastenkürzel", "Raccourcis", "Atajos"];
    ShortcutSummaryNeedsAttention => [
        "Needs attention",
        "Kontrol gerekli",
        "Bitte prüfen",
        "À vérifier",
        "Requiere atención",
    ];
    ShortcutSummaryCount => [
        "{0} set",
        "{0} ayarlı",
        "{0} belegt",
        "{0} définis",
        "{0} configurados",
    ];
    ShortcutsWithSummary => [
        "Shortcuts, {0}",
        "Kısayollar, {0}",
        "Tastenkürzel, {0}",
        "Raccourcis, {0}",
        "Atajos, {0}",
    ];
    PanelSection => ["Panel", "Panel", "Panel", "Panneau", "Panel"];
    ShowOrHidePanel => [
        "Show or hide",
        "Göster veya gizle",
        "Ein-/ausblenden",
        "Afficher/masquer",
        "Mostrar u ocultar",
    ];
    NextDevice => [
        "Next device",
        "Sonraki aygıt",
        "Nächstes Gerät",
        "Périphérique suivant",
        "Dispositivo siguiente",
    ];
    ProfileOnlyShortcutHelp => [
        "Profile-only: device shortcuts can only explain.",
        "Profil modu: Aygıt kısayolları yalnızca bilgi verir.",
        "Profilmodus: Gerätekürzel zeigen nur Hinweise.",
        "Mode profil : les raccourcis affichent seulement une info.",
        "Modo perfil: los atajos de dispositivo solo informan.",
    ];
    ShortcutsWorkEverywhere => [
        "Shortcuts work everywhere in Windows.",
        "Kısayollar Windows'un her yerinde çalışır.",
        "Tastenkürzel gelten überall in Windows.",
        "Les raccourcis sont actifs partout dans Windows.",
        "Los atajos funcionan en todo Windows.",
    ];
    ClearShortcutFor => [
        "Clear shortcut for {0}",
        "Kısayolu kaldır: {0}",
        "Kürzel löschen: {0}",
        "Effacer le raccourci : {0}",
        "Borrar atajo de {0}",
    ];
    CancelRecordingFor => [
        "Cancel recording for {0}",
        "Kısayol kaydını iptal et: {0}",
        "Aufnahme abbrechen: {0}",
        "Annuler la saisie : {0}",
        "Cancelar registro de {0}",
    ];
    ChangeShortcutFor => [
        "Change shortcut for {0}",
        "Kısayolu değiştir: {0}",
        "Kürzel ändern: {0}",
        "Modifier le raccourci : {0}",
        "Cambiar atajo de {0}",
    ];
    SetShortcutFor => [
        "Set shortcut for {0}",
        "Kısayol ayarla: {0}",
        "Kürzel festlegen: {0}",
        "Définir le raccourci : {0}",
        "Asignar atajo a {0}",
    ];
    Cancel => ["Cancel", "İptal", "Abbrechen", "Annuler", "Cancelar"];
    Change => ["Change", "Değiştir", "Ändern", "Modifier", "Cambiar"];
    SetShortcut => ["Set", "Ayarla", "Setzen", "Définir", "Asignar"];
    ShortcutNotSet => ["Not set", "Ayarlanmadı", "Nicht gesetzt", "Non défini", "Sin asignar"];
    RecordingPrompt => [
        "Press a combination…",
        "Bir tuş birleşimine basın…",
        "Tastenkombination drücken…",
        "Appuyez sur une combinaison…",
        "Pulsa una combinación…",
    ];
    ShortcutKeyNotSupported => [
        "That key cannot be used. Try a letter, a digit or a function key.",
        "Bu tuş kullanılamaz. Bir harf, rakam veya işlev tuşu deneyin.",
        "Diese Taste geht nicht. Versuchen Sie einen Buchstaben, eine Ziffer oder eine Funktionstaste.",
        "Touche non utilisable. Essayez une lettre, un chiffre ou une touche de fonction.",
        "Esa tecla no se puede usar. Prueba con una letra, un dígito o una tecla de función.",
    ];
    ShortcutModifierRequired => [
        "Hold Ctrl, Alt or Shift as well.",
        "Ctrl, Alt veya Shift tuşunu da basılı tutun.",
        "Auch Ctrl, Alt oder Shift gedrückt halten.",
        "Maintenez aussi Ctrl, Alt ou Shift enfoncée.",
        "Mantén pulsada también Ctrl, Alt o Shift.",
    ];
    ShortcutInUseByApp => [
        "In use by another app. Try another combination.",
        "Başka bir uygulama kullanıyor. Başka bir tuş birleşimi deneyin.",
        "Andere App nutzt das Kürzel. Andere Kombination wählen.",
        "Une autre appli l’utilise. Essayez une autre combinaison.",
        "Otra app lo usa. Prueba otra combinación.",
    ];
    ShortcutNothingReceived => [
        "Nothing came through. Another app may own that combination.",
        "Tuş algılanmadı. Bu birleşimi başka bir uygulama kullanıyor olabilir.",
        "Keine Eingabe erkannt. Die Kombination ist womöglich anderweitig belegt.",
        "Aucune touche reçue. Une autre appli utilise peut-être cette combinaison.",
        "No se detectaron teclas. Puede que otra app use esa combinación.",
    ];
    ShortcutUpdateFailed => [
        "Could not update the shortcuts. Try again.",
        "Kısayollar güncellenemedi. Tekrar deneyin.",
        "Kürzel konnten nicht geändert werden. Erneut versuchen.",
        "Impossible de modifier les raccourcis. Réessayez.",
        "No se pudieron actualizar los atajos. Inténtalo de nuevo.",
    ];
    ShortcutAlreadyUsedFor => [
        "Already used for {0}.",
        "Zaten kullanılıyor: {0}.",
        "Bereits belegt: {0}.",
        "Déjà utilisé pour {0}.",
        "Ya se usa para {0}.",
    ];
    ShortcutPanelTarget => ["the panel", "panel", "Panel", "le panneau", "el panel"];
    ShortcutOtherDeviceTarget => [
        "another device",
        "başka bir aygıt",
        "anderes Gerät",
        "un autre périphérique",
        "otro dispositivo",
    ];
    ShortcutUnknownKey => ["Key 0x{0}", "Tuş 0x{0}", "Taste 0x{0}", "Touche 0x{0}", "Tecla 0x{0}"];
    KeySpace => ["Space", "Space", "Space", "Space", "Space"];
    KeyTab => ["Tab", "Tab", "Tab", "Tab", "Tab"];
    KeyEnter => ["Enter", "Enter", "Enter", "Enter", "Enter"];
    KeyBackspace => ["Backspace", "Backspace", "Backspace", "Backspace", "Backspace"];
    KeyInsert => ["Insert", "Insert", "Insert", "Insert", "Insert"];
    KeyDelete => ["Delete", "Delete", "Delete", "Delete", "Delete"];
    KeyHome => ["Home", "Home", "Home", "Home", "Home"];
    KeyEnd => ["End", "End", "End", "End", "End"];
    KeyPageUp => ["Page Up", "Page Up", "Page Up", "Page Up", "Page Up"];
    KeyPageDown => ["Page Down", "Page Down", "Page Down", "Page Down", "Page Down"];
    KeyArrowLeft => ["Left", "Left", "Left", "Left", "Left"];
    KeyArrowRight => ["Right", "Right", "Right", "Right", "Right"];
    KeyArrowUp => ["Up", "Up", "Up", "Up", "Up"];
    KeyArrowDown => ["Down", "Down", "Down", "Down", "Down"];
    KeyCtrl => ["Ctrl", "Ctrl", "Ctrl", "Ctrl", "Ctrl"];
    KeyAlt => ["Alt", "Alt", "Alt", "Alt", "Alt"];
    KeyShift => ["Shift", "Shift", "Shift", "Shift", "Shift"];
    KeyWin => ["Win", "Win", "Win", "Win", "Win"];

    // Tray menu, corner widget, and device-switch toasts.
    TrayOpenResonance => [
        "Open Resonance",
        "Resonance'ı aç",
        "Resonance öffnen",
        "Ouvrir Resonance",
        "Abrir Resonance",
    ];
    TrayOpenResonanceWithShortcut => [
        "Open Resonance ({0})",
        "Resonance'ı aç ({0})",
        "Resonance öffnen ({0})",
        "Ouvrir Resonance ({0})",
        "Abrir Resonance ({0})",
    ];
    TrayQuitResonance => [
        "Quit Resonance",
        "Resonance'tan çık",
        "Resonance beenden",
        "Quitter Resonance",
        "Salir de Resonance",
    ];
    WidgetNoDevices => [
        "No devices",
        "Aygıt yok",
        "Keine Geräte",
        "Aucun appareil",
        "Sin dispositivos",
    ];
    WidgetProfileOnly => [
        "Profile-only",
        "Yalnızca profil",
        "Nur Profil",
        "Profil seul",
        "Solo perfil",
    ];
    WidgetClickToSwitch => [
        "Click to switch",
        "Değiştirmek için tıkla",
        "Zum Wechseln klicken",
        "Cliquer pour changer",
        "Haz clic para cambiar",
    ];
    WidgetSwitchInWindows => [
        "Change the device in Windows Settings. Levels still follow it.",
        "Aygıtı Windows Ayarları'ndan değiştirin. Ses düzeyleri de güncellenir.",
        "Gerät in den Windows-Einstellungen wechseln. Die Lautstärken passen sich an.",
        "Changez de périphérique dans les paramètres Windows. Les niveaux s’ajustent.",
        "Cambia de dispositivo en Configuración de Windows. Los niveles se ajustan.",
    ];
    WidgetOpenPanel => [
        "Open panel",
        "Paneli aç",
        "Panel öffnen",
        "Ouvrir le panneau",
        "Abrir panel",
    ];
    WidgetHideIcon => [
        "Hide icon",
        "Simgeyi gizle",
        "Symbol ausblenden",
        "Masquer l’icône",
        "Ocultar icono",
    ];
    ToastPartlySwitched => [
        "Only partly switched to",
        "Kısmen geçildi",
        "Teilweise gewechselt zu",
        "Basculé en partie vers",
        "Cambio parcial a",
    ];
    ToastCouldNotSwitch => [
        "Could not switch",
        "Değiştirilemedi",
        "Wechsel fehlgeschlagen",
        "Changement impossible",
        "No se pudo cambiar",
    ];
    ToastOutputUnchanged => [
        "Output device unchanged",
        "Çıkış aygıtı değişmedi",
        "Ausgabegerät unverändert",
        "Sortie inchangée",
        "Salida sin cambios",
    ];
    ToastSwitchingUnavailable => [
        "Switching is unavailable",
        "Aygıt değiştirilemiyor",
        "Wechsel nicht verfügbar",
        "Changement indisponible",
        "Cambio no disponible",
    ];
    ToastNoDeviceConnected => [
        "No device connected",
        "Bağlı aygıt yok",
        "Kein Gerät verbunden",
        "Aucun appareil connecté",
        "Ningún dispositivo conectado",
    ];
}

/// Substitutes numbered placeholders and preserves any whose arguments are missing.
pub(crate) fn fmt(lang: Lang, key: Key, args: &[&str]) -> String {
    let template = tr(lang, key);
    let mut output = String::with_capacity(template.len());
    let mut parts = template.split('{');
    output.push_str(parts.next().unwrap_or_default());
    for part in parts {
        match placeholder(part) {
            Some((index, tail)) if index < args.len() => {
                output.push_str(args[index]);
                output.push_str(tail);
            }
            _ => {
                output.push('{');
                output.push_str(part);
            }
        }
    }
    output
}

fn placeholder(part: &str) -> Option<(usize, &str)> {
    let (digits, tail) = part.split_once('}')?;
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((digits.parse().ok()?, tail))
}

#[cfg(windows)]
pub(crate) fn system_lang() -> Lang {
    use windows::core::{link, PWSTR};

    // The generated binding requires the Win32_Globalization feature.
    link!("kernel32.dll" "system" fn GetUserDefaultLocaleName(name: PWSTR, capacity: i32) -> i32);

    // LOCALE_NAME_MAX_LENGTH includes the terminating NUL.
    let mut name = [0u16; 85];
    // SAFETY: The buffer is writable for the given number of UTF-16 units.
    let written = unsafe { GetUserDefaultLocaleName(PWSTR(name.as_mut_ptr()), name.len() as i32) };
    if written <= 1 {
        return Lang::En;
    }
    name.get(..written as usize - 1)
        .and_then(|name| String::from_utf16(name).ok())
        .and_then(|tag| Lang::from_bcp47(&tag))
        .unwrap_or_default()
}

#[cfg(not(windows))]
pub(crate) fn system_lang() -> Lang {
    Lang::En
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn placeholders(text: &str) -> BTreeSet<usize> {
        text.split('{')
            .skip(1)
            .filter_map(|part| placeholder(part).map(|(index, _)| index))
            .collect()
    }

    #[test]
    fn translations_are_nonempty() {
        for &key in ALL_KEYS {
            for lang in Lang::ALL {
                assert!(!tr(lang, key).trim().is_empty(), "{lang:?} {key:?}");
            }
        }
    }

    #[test]
    fn placeholders_match_english() {
        for &key in ALL_KEYS {
            let expected = placeholders(tr(Lang::En, key));
            for lang in Lang::ALL {
                assert_eq!(placeholders(tr(lang, key)), expected, "{lang:?} {key:?}");
            }
        }
    }

    #[test]
    fn translations_fit_the_length_limit() {
        for &key in ALL_KEYS {
            let english = tr(Lang::En, key).chars().count();
            for lang in Lang::ALL {
                let translated = tr(lang, key).chars().count();
                // Multiply by five to compare with 1.6 times English plus six.
                assert!(
                    translated * 5 <= english * 8 + 30,
                    "{lang:?} {key:?}: {translated} characters, English {english}",
                );
            }
        }
    }

    #[test]
    fn parses_primary_language_subtag() {
        for (tag, expected) in [
            ("tr-TR", Some(Lang::Tr)),
            ("de-AT", Some(Lang::De)),
            ("fr", Some(Lang::Fr)),
            ("es-419", Some(Lang::Es)),
            ("pt-BR", None),
            ("EN-gb", Some(Lang::En)),
            ("TR", Some(Lang::Tr)),
            ("", None),
        ] {
            assert_eq!(Lang::from_bcp47(tag), expected, "{tag}");
        }
    }

    #[test]
    fn format_reorders_arguments_and_preserves_argument_text() {
        assert_eq!(
            fmt(Lang::Tr, Key::LiveLevelsSavedOn, &["2", "3", "DAC {0}"]),
            "DAC {0}: 2/3 kayıtlı",
        );
        assert_eq!(fmt(Lang::En, Key::SavedLevelsOn, &["2"]), "2 saved on {1}");
    }
}
