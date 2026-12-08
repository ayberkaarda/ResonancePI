//! The interface's words in English, Turkish, German, French and Spanish.
//!
//! One table, compiled in: every user-facing string is a [`Key`] with one
//! literal per language, so a lookup is a pair of `match`es and nothing is
//! allocated or loaded at run time. Numbers and names go into a sentence
//! through numbered placeholders (`{0}`, `{1}`) that [`fmt`] fills, so each
//! language puts them where its grammar wants them; a sentence is never
//! assembled from fragments.
//!
//! Counted nouns come in pairs of keys, one for a single thing and one for
//! more, chosen by [`count`]. That covers all five languages: Turkish uses
//! the singular after every number, and French uses it for zero too.
//!
//! The language in effect is decided by the user's setting
//! ([`resonance_core::messages::Language`]), and when that follows the
//! system, by the Windows display language ([`system_lang`]), with English
//! for any language the table does not have.

use resonance_core::messages::Language;

/// A language the table is written in.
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
    #[cfg(test)]
    pub(crate) const ALL: [Self; 5] = [Self::En, Self::Tr, Self::De, Self::Fr, Self::Es];

    /// The language a setting asks for, with `system` standing in for
    /// "follow Windows".
    pub(crate) fn resolve(setting: Language, system: Lang) -> Lang {
        match setting {
            Language::System => system,
            Language::English => Lang::En,
            Language::Turkish => Lang::Tr,
            Language::German => Lang::De,
            Language::French => Lang::Fr,
            Language::Spanish => Lang::Es,
        }
    }

    /// The language a Windows language identifier (`LANGID`) names, by its
    /// primary language: every regional variant counts. `None` for a
    /// language the table does not have.
    pub(crate) fn from_langid(langid: u16) -> Option<Lang> {
        // PRIMARYLANGID: the low ten bits.
        match langid & 0x3FF {
            0x09 => Some(Lang::En),
            0x1F => Some(Lang::Tr),
            0x07 => Some(Lang::De),
            0x0C => Some(Lang::Fr),
            0x0A => Some(Lang::Es),
            _ => None,
        }
    }

    /// The language's name in itself, as a language picker shows it.
    pub(crate) fn native_name(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::Tr => "Türkçe",
            Lang::De => "Deutsch",
            Lang::Fr => "Français",
            Lang::Es => "Español",
        }
    }
}

macro_rules! catalog {
    ($($key:ident => [$en:literal, $tr:literal, $de:literal, $fr:literal, $es:literal $(,)?];)+) => {
        /// A user-facing string.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum Key {
            $($key,)+
        }

        /// `key` in `lang`.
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
        pub(crate) const ALL_KEYS: &[Key] = &[$(Key::$key,)+];
    };
}

catalog! {
    // English, Turkish, German, French, Spanish.

    // ---- Title bars and navigation.
    Close => ["Close", "Kapat", "Schließen", "Fermer", "Cerrar"];
    SettingsTitle => ["Settings", "Ayarlar", "Einstellungen", "Paramètres", "Configuración"];
    FlowOutput => ["Output", "Çıkış", "Ausgabe", "Sortie", "Salida"];
    FlowInput => ["Input", "Giriş", "Eingabe", "Entrée", "Entrada"];
    BackToApps => [
        "Back to apps",
        "Uygulamalara dön",
        "Zurück zu den Apps",
        "Retour aux applications",
        "Volver a las aplicaciones",
    ];
    BackToProfiles => [
        "Back to profiles",
        "Profillere dön",
        "Zurück zu den Profilen",
        "Retour aux profils",
        "Volver a los perfiles",
    ];
    BackToSettings => [
        "Back to settings",
        "Ayarlara dön",
        "Zurück zu den Einstellungen",
        "Retour aux paramètres",
        "Volver a la configuración",
    ];

    // ---- Apps view: devices.
    Starting => ["Starting", "Başlatılıyor", "Wird gestartet", "Démarrage", "Iniciando"];
    WaitingForAudioCore => [
        "Waiting for the audio core…",
        "Ses altyapısı bekleniyor…",
        "Warten auf den Audiodienst…",
        "En attente du moteur audio…",
        "Esperando al motor de audio…",
    ];
    NoPlaybackDevices => [
        "No playback devices",
        "Ses çıkış cihazı yok",
        "Keine Wiedergabegeräte",
        "Aucun périphérique de lecture",
        "No hay dispositivos de reproducción",
    ];
    ConnectPlaybackDevice => [
        "Connect speakers or headphones and they appear here.",
        "Hoparlör ya da kulaklık bağladığınızda burada görünür.",
        "Schließen Sie Lautsprecher oder Kopfhörer an, dann erscheinen sie hier.",
        "Branchez des haut-parleurs ou un casque pour les voir ici.",
        "Conecta altavoces o auriculares y aparecerán aquí.",
    ];
    NoRecordingDevices => [
        "No recording devices",
        "Ses giriş cihazı yok",
        "Keine Aufnahmegeräte",
        "Aucun périphérique d’enregistrement",
        "No hay dispositivos de grabación",
    ];
    ConnectRecordingDevice => [
        "Connect a microphone and it appears here.",
        "Mikrofon bağladığınızda burada görünür.",
        "Schließen Sie ein Mikrofon an, dann erscheint es hier.",
        "Branchez un micro pour le voir ici.",
        "Conecta un micrófono y aparecerá aquí.",
    ];
    ProfileOnlyMode => [
        "Profile-only mode",
        "Yalnızca profil modu",
        "Nur-Profil-Modus",
        "Mode profils uniquement",
        "Modo solo perfiles",
    ];
    ProfileOnlyDeviceHelp => [
        "Windows did not allow switching devices from here. Levels still follow when you switch in Windows.",
        "Windows buradan cihaz değiştirmeye izin vermedi. Cihazı Windows’ta değiştirdiğinizde ses düzeyleri yine uygulanır.",
        "Windows lässt hier keinen Gerätewechsel zu. Wechseln Sie in Windows, passen sich die Lautstärken trotzdem an.",
        "Windows n’autorise pas le changement de périphérique ici. Les volumes suivent quand vous changez dans Windows.",
        "Windows no permite cambiar de dispositivo desde aquí. Los volúmenes se ajustan igualmente al cambiarlo en Windows.",
    ];
    MicNoteHeading => [
        "One level for the whole microphone",
        "Tüm mikrofon için tek ses düzeyi",
        "Eine Lautstärke für das ganze Mikrofon",
        "Un seul volume pour tout le micro",
        "Un solo volumen para todo el micrófono",
    ];
    MicNote => [
        "Windows sets the microphone itself, so these levels move together and are not saved.",
        "Mikrofon düzeyini Windows kendisi ayarlar; bu yüzden bu düzeyler birlikte değişir ve kaydedilmez.",
        "Windows steuert das Mikrofon selbst, daher ändern sich diese Lautstärken gemeinsam und werden nicht gespeichert.",
        "Windows règle le micro lui-même : ces volumes varient ensemble et ne sont pas enregistrés.",
        "Windows ajusta el micrófono directamente, así que estos volúmenes cambian juntos y no se guardan.",
    ];
    DeviceDefaultName => [
        "{0} (default)",
        "{0} (varsayılan)",
        "{0} (Standard)",
        "{0} (par défaut)",
        "{0} (predeterminado)",
    ];
    MoreDevices => [
        "More devices",
        "Diğer cihazlar",
        "Weitere Geräte",
        "Autres périphériques",
        "Más dispositivos",
    ];
    WindowsDefault => [
        "Default, set in Windows",
        "Windows’ta varsayılan",
        "Standard laut Windows",
        "Par défaut dans Windows",
        "Predeterminado en Windows",
    ];
    DefaultOutput => [
        "Default output",
        "Varsayılan çıkış",
        "Standardausgabe",
        "Sortie par défaut",
        "Salida predeterminada",
    ];
    DefaultInput => [
        "Default input",
        "Varsayılan giriş",
        "Standardeingabe",
        "Entrée par défaut",
        "Entrada predeterminada",
    ];
    MakeDefault => [
        "Make default",
        "Varsayılan yap",
        "Als Standard festlegen",
        "Définir par défaut",
        "Predeterminar",
    ];
    MakeDefaultOutputHint => [
        "Make this the default playback device",
        "Bu cihazı varsayılan ses çıkışı yap",
        "Als Standardwiedergabegerät festlegen",
        "Définir comme périphérique de lecture par défaut",
        "Usar como dispositivo de reproducción predeterminado",
    ];
    MakeDefaultInputHint => [
        "Make this the default recording device",
        "Bu cihazı varsayılan ses girişi yap",
        "Als Standardaufnahmegerät festlegen",
        "Définir comme périphérique d’enregistrement par défaut",
        "Usar como dispositivo de grabación predeterminado",
    ];
    DeviceActive => ["Active", "Etkin", "Aktiv", "Actif", "Activo"];
    DeviceDisabled => ["Disabled", "Devre dışı", "Deaktiviert", "Désactivé", "Deshabilitado"];
    DeviceNotPresent => ["Not present", "Mevcut değil", "Nicht vorhanden", "Absent", "No presente"];
    DeviceUnplugged => [
        "Unplugged",
        "Takılı değil",
        "Nicht angeschlossen",
        "Débranché",
        "Desconectado",
    ];
    DeviceNotConnected => [
        "Not connected",
        "Bağlı değil",
        "Nicht verbunden",
        "Non connecté",
        "No conectado",
    ];

    // ---- Apps view: applications.
    ProcessWithPid => ["Process {0}", "İşlem {0}", "Prozess {0}", "Processus {0}", "Proceso {0}"];
    SavedNotPlaying => [
        "Saved, not playing",
        "Kayıtlı, şu an çalmıyor",
        "Gespeichert, gerade inaktiv",
        "Enregistrés, inactifs",
        "Guardados, inactivos",
    ];
    SavedNotRecording => [
        "Saved, not recording",
        "Kayıtlı, şu an ses almıyor",
        "Gespeichert, nimmt nicht auf",
        "Enregistrés, sans capture",
        "Guardados, sin grabar",
    ];
    RulesForApp => [
        "Rules for {0}",
        "{0} kuralları",
        "Regeln für {0}",
        "Règles pour {0}",
        "Reglas de {0}",
    ];
    RulesHint => [
        "Rules: lock the level, choose the output",
        "Kurallar: ses düzeyini kilitle, çıkışı seç",
        "Regeln: Lautstärke sperren, Ausgabe wählen",
        "Règles : verrouiller le volume, choisir la sortie",
        "Reglas: bloquear el volumen, elegir la salida",
    ];
    ForgetSavedLevel => [
        "Forget saved level",
        "Kayıtlı ses düzeyini sil",
        "Gespeicherte Lautstärke vergessen",
        "Oublier le volume enregistré",
        "Olvidar el volumen guardado",
    ];
    ForgetSavedLevelHint => [
        "Forget the saved level for this device",
        "Bu cihaz için kayıtlı ses düzeyini sil",
        "Gespeicherte Lautstärke für dieses Gerät vergessen",
        "Oublier le volume enregistré pour ce périphérique",
        "Olvidar el volumen guardado para este dispositivo",
    ];
    RoutedToDevice => ["on {0}", "çıkış: {0}", "auf {0}", "sur {0}", "en {0}"];
    RoutedToDeviceHint => [
        "Plays on this device whichever device is the default",
        "Varsayılan cihaz hangisi olursa olsun bu cihazda çalar",
        "Spielt auf diesem Gerät, egal welches Gerät Standard ist",
        "Joue sur ce périphérique, quel que soit celui par défaut",
        "Suena en este dispositivo, sea cual sea el predeterminado",
    ];
    LockedLevelHint => [
        "Level locked: changes from other apps are undone",
        "Ses düzeyi kilitli: diğer uygulamaların değişiklikleri geri alınır",
        "Lautstärke gesperrt: Änderungen anderer Apps werden rückgängig gemacht",
        "Volume verrouillé : les changements des autres applications sont annulés",
        "Volumen bloqueado: se deshacen los cambios de otras aplicaciones",
    ];
    SavedForDevice => [
        "Saved for this device",
        "Bu cihaz için kayıtlı",
        "Für dieses Gerät gespeichert",
        "Enregistré pour ce périphérique",
        "Guardado para este dispositivo",
    ];
    PlayingNotSavedYet => [
        "Playing, not saved yet",
        "Çalıyor, henüz kaydedilmedi",
        "Spielt, noch nicht gespeichert",
        "En lecture, pas encore enregistré",
        "Reproduciendo, aún sin guardar",
    ];
    NoStableAppName => [
        "No stable name, this run only",
        "Kalıcı adı yok, yalnızca bu oturum için",
        "Kein fester Name, nur für diese Sitzung",
        "Pas de nom fixe, pour cette session seulement",
        "Sin nombre fijo, solo para esta sesión",
    ];
    SessionNotPlaying => [
        "This session is not currently playing",
        "Bu oturum şu anda ses çalmıyor",
        "Diese Sitzung gibt gerade nichts wieder",
        "Cette session ne joue rien pour l’instant",
        "Esta sesión no está reproduciendo ahora",
    ];
    SessionNotRecording => [
        "This session is not currently recording",
        "Bu oturum şu anda kayıt yapmıyor",
        "Diese Sitzung nimmt gerade nicht auf",
        "Cette session n’enregistre rien pour l’instant",
        "Esta sesión no está grabando ahora",
    ];
    AppVolume => [
        "{0} volume",
        "{0} ses düzeyi",
        "Lautstärke von {0}",
        "Volume de {0}",
        "Volumen de {0}",
    ];
    AppMicLevel => [
        "{0} microphone level",
        "{0} mikrofon düzeyi",
        "Mikrofonlautstärke von {0}",
        "Volume du micro de {0}",
        "Volumen del micrófono de {0}",
    ];
    LockVolume => [
        "Lock volume",
        "Ses düzeyini kilitle",
        "Lautstärke sperren",
        "Verrouiller le volume",
        "Bloquear el volumen",
    ];
    LockVolumeHint => [
        "Undo changes other apps make to this level",
        "Diğer uygulamaların bu düzeyde yaptığı değişiklikleri geri al",
        "Änderungen anderer Apps an dieser Lautstärke rückgängig machen",
        "Annuler les changements de volume faits par d’autres applications",
        "Deshacer los cambios de otras aplicaciones en este volumen",
    ];
    Default => ["Default", "Varsayılan", "Standard", "Par défaut", "Predeterminado"];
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
    Muted => ["Muted", "Sessiz", "Stumm", "Muet", "Silenciado"];
    Mute => ["Mute", "Sesi kapat", "Stummschalten", "Couper le son", "Silenciar"];
    Unmute => [
        "Unmute",
        "Sesi aç",
        "Stummschaltung aufheben",
        "Rétablir le son",
        "Activar el sonido",
    ];
    // French, German and Spanish set a no-break space before the sign.
    Percent => ["{0}%", "%{0}", "{0}\u{a0}%", "{0}\u{a0}%", "{0}\u{a0}%"];
    NothingPlayingOn => [
        "Nothing playing on {0}",
        "{0} cihazında ses çalmıyor",
        "Keine Wiedergabe auf {0}",
        "Aucune lecture sur {0}",
        "Sin reproducción en {0}",
    ];
    AppsAppearWhenPlaying => [
        "Apps show up here as soon as they make a sound.",
        "Uygulamalar ses çıkarmaya başladığında burada görünür.",
        "Apps erscheinen hier, sobald sie Ton wiedergeben.",
        "Les applications apparaissent ici dès qu’elles émettent du son.",
        "Las aplicaciones aparecen aquí en cuanto emiten sonido.",
    ];
    NothingRecordingFrom => [
        "Nothing recording from {0}",
        "{0} cihazından kayıt yapılmıyor",
        "Keine Aufnahme von {0}",
        "Aucun enregistrement depuis {0}",
        "Sin grabación desde {0}",
    ];
    AppsAppearWhenRecording => [
        "Apps show up here as soon as they start recording.",
        "Uygulamalar kayda başladığında burada görünür.",
        "Apps erscheinen hier, sobald sie aufnehmen.",
        "Les applications apparaissent ici dès qu’elles enregistrent.",
        "Las aplicaciones aparecen aquí en cuanto empiezan a grabar.",
    ];
    SavedLevelsApplyOnStart => [
        "Saved levels that apply when these start",
        "Açıldıklarında uygulanacak kayıtlı düzeyler",
        "Gespeicherte Lautstärken beim Start dieser Apps",
        "Volumes enregistrés, appliqués au lancement",
        "Volúmenes guardados que se aplican al iniciarse",
    ];
    LiveLevelsSavedOnOne => [
        "{0} of {1} saved on {2}",
        "{2}: {0}/{1} kayıtlı",
        "{0} von {1} auf {2} gespeichert",
        "{0} sur {1} enregistré sur {2}",
        "{0} de {1} guardado en {2}",
    ];
    LiveLevelsSavedOnMany => [
        "{0} of {1} saved on {2}",
        "{2}: {0}/{1} kayıtlı",
        "{0} von {1} auf {2} gespeichert",
        "{0} sur {1} enregistrés sur {2}",
        "{0} de {1} guardados en {2}",
    ];
    SavedLevelsOnOne => [
        "{0} saved on {1}",
        "{1}: {0} kayıtlı",
        "{0} auf {1} gespeichert",
        "{0} enregistré sur {1}",
        "{0} guardado en {1}",
    ];
    SavedLevelsOnMany => [
        "{0} saved on {1}",
        "{1}: {0} kayıtlı",
        "{0} auf {1} gespeichert",
        "{0} enregistrés sur {1}",
        "{0} guardados en {1}",
    ];
    NothingSavedOn => [
        "Nothing saved on {0}",
        "{0}: kayıt yok",
        "Nichts auf {0} gespeichert",
        "Rien d’enregistré sur {0}",
        "Nada guardado en {0}",
    ];
    AppsOnDeviceOne => [
        "{0} app on {1}",
        "{1}: {0} uygulama",
        "{0} App auf {1}",
        "{0} application sur {1}",
        "{0} aplicación en {1}",
    ];
    AppsOnDeviceMany => [
        "{0} apps on {1}",
        "{1}: {0} uygulama",
        "{0} Apps auf {1}",
        "{0} applications sur {1}",
        "{0} aplicaciones en {1}",
    ];

    // ---- Settings view.
    GeneralSection => ["General", "Genel", "Allgemein", "Général", "General"];
    StartupSection => ["Startup", "Başlangıç", "Start", "Démarrage", "Inicio"];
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
        "Afficher l’icône d’angle",
        "Mostrar el icono de esquina",
    ];
    AppearanceTitle => ["Appearance", "Görünüm", "Darstellung", "Apparence", "Apariencia"];
    SettingsUpdateAvailable => [
        "Settings, update available",
        "Ayarlar, güncelleme var",
        "Einstellungen, Update verfügbar",
        "Paramètres, mise à jour disponible",
        "Configuración, actualización disponible",
    ];

    // ---- Settings view: updates.
    UpdatesSection => ["Updates", "Güncellemeler", "Updates", "Mises à jour", "Actualizaciones"];
    CheckForUpdates => [
        "Check for updates",
        "Güncellemeleri denetle",
        "Nach Updates suchen",
        "Rechercher les mises à jour",
        "Buscar actualizaciones",
    ];
    CheckNow => ["Check now", "Şimdi denetle", "Jetzt suchen", "Vérifier", "Buscar ahora"];
    CheckForUpdatesNow => [
        "Check for updates now",
        "Güncellemeleri şimdi denetle",
        "Jetzt nach Updates suchen",
        "Rechercher les mises à jour maintenant",
        "Buscar actualizaciones ahora",
    ];
    UpdateInstalledVersion => ["Version {0}", "Sürüm {0}", "Version {0}", "Version {0}", "Versión {0}"];
    UpdateChecking => ["Checking…", "Denetleniyor…", "Wird gesucht…", "Vérification…", "Buscando…"];
    UpdateUpToDate => [
        "Up to date (version {0})",
        "Güncel (sürüm {0})",
        "Aktuell (Version {0})",
        "À jour (version {0})",
        "Actualizado (versión {0})",
    ];
    UpdateAvailable => [
        "Version {0} is available",
        "Yeni sürüm çıktı: {0}",
        "Version {0} ist verfügbar",
        "La version {0} est disponible",
        "La versión {0} está disponible",
    ];
    UpdateOffline => [
        "Could not reach GitHub",
        "GitHub’a ulaşılamadı",
        "GitHub nicht erreichbar",
        "GitHub injoignable",
        "Sin conexión con GitHub",
    ];
    UpdateRateLimited => [
        "GitHub limit reached; try later",
        "GitHub sınırı doldu, sonra deneyin",
        "GitHub-Limit erreicht; später erneut versuchen",
        "Limite GitHub atteinte ; réessayez plus tard",
        "Límite de GitHub alcanzado; inténtelo más tarde",
    ];
    UpdateUnexpected => [
        "Unexpected answer from GitHub",
        "GitHub’dan beklenmeyen yanıt",
        "Unerwartete Antwort von GitHub",
        "Réponse inattendue de GitHub",
        "Respuesta inesperada de GitHub",
    ];
    OpenReleasePage => [
        "Open release page",
        "Sürüm sayfasını aç",
        "Release-Seite öffnen",
        "Ouvrir la page de la version",
        "Abrir la página de la versión",
    ];
    UpdatesNote => [
        "When on, Resonance asks GitHub for its newest release about once a day, shortly after it starts or while it runs. Only the app’s name and version are sent, and nothing is downloaded.",
        "Açıkken Resonance, açıldıktan kısa süre sonra ya da çalışırken, günde yaklaşık bir kez GitHub’a en yeni sürümü sorar. Yalnızca uygulamanın adı ve sürümü gönderilir; hiçbir şey indirilmez.",
        "Wenn aktiv, fragt Resonance etwa einmal täglich bei GitHub nach der neuesten Version, kurz nach dem Start oder während es läuft. Gesendet werden nur Name und Version der App; nichts wird heruntergeladen.",
        "Si activé, Resonance demande à GitHub sa dernière version environ une fois par jour, peu après son lancement ou pendant qu’il tourne. Seuls le nom et la version de l’app sont envoyés ; rien n’est téléchargé.",
        "Si está activado, Resonance pregunta a GitHub por su última versión aproximadamente una vez al día, poco después de iniciarse o mientras se ejecuta. Solo se envían el nombre y la versión de la app; no se descarga nada.",
    ];
    OpaqueMode => ["Opaque mode", "Opak mod", "Deckender Modus", "Mode opaque", "Modo opaco"];
    LanguageTitle => ["Language", "Dil", "Sprache", "Langue", "Idioma"];
    LanguageWithName => [
        "Language, {0}",
        "Dil, {0}",
        "Sprache, {0}",
        "Langue, {0}",
        "Idioma, {0}",
    ];
    LanguageSystem => [
        "Same as Windows",
        "Windows ile aynı",
        "Wie Windows",
        "Comme Windows",
        "Igual que Windows",
    ];
    LanguageSystemHint => [
        "Follows the Windows display language.",
        "Windows’un görüntüleme dilini izler.",
        "Folgt der Anzeigesprache von Windows.",
        "Suit la langue d’affichage de Windows.",
        "Sigue el idioma de Windows.",
    ];

    // ---- Shortcuts.
    ShortcutsTitle => [
        "Shortcuts",
        "Kısayollar",
        "Tastenkürzel",
        "Raccourcis",
        "Atajos de teclado",
    ];
    ShortcutsWithSummary => [
        "Shortcuts, {0}",
        "Kısayollar, {0}",
        "Tastenkürzel, {0}",
        "Raccourcis, {0}",
        "Atajos de teclado, {0}",
    ];
    ShortcutSummaryNeedsAttention => [
        "Needs attention",
        "Kontrol edin",
        "Bitte prüfen",
        "À vérifier",
        "Revisar",
    ];
    ShortcutSummaryCount => [
        "{0} set",
        "{0} atandı",
        "{0} festgelegt",
        "{0} définis",
        "{0} asignados",
    ];
    PanelSection => ["Panel", "Panel", "Panel", "Panneau", "Panel"];
    ShowOrHidePanel => [
        "Show or hide",
        "Göster/gizle",
        "Ein-/Ausblenden",
        "Afficher/masquer",
        "Mostrar/ocultar",
    ];
    NextDevice => [
        "Next device",
        "Sonraki cihaz",
        "Nächstes Gerät",
        "Périphérique suivant",
        "Siguiente dispositivo",
    ];
    OutputDevices => [
        "Output devices",
        "Çıkış cihazları",
        "Ausgabegeräte",
        "Périphériques de sortie",
        "Dispositivos de salida",
    ];
    ProfileOnlyShortcutHelp => [
        "Profile-only: device shortcuts can only explain.",
        "Yalnızca profil modunda cihaz kısayolları sadece bilgi verir.",
        "Nur-Profil-Modus: Gerätekürzel geben nur Hinweise.",
        "Profils seuls : les raccourcis ne font qu’informer.",
        "Solo perfiles: los atajos solo informan.",
    ];
    ShortcutsWorkEverywhere => [
        "Shortcuts work everywhere in Windows.",
        "Kısayollar Windows’un her yerinde çalışır.",
        "Tastenkürzel funktionieren überall in Windows.",
        "Les raccourcis fonctionnent partout dans Windows.",
        "Los atajos funcionan en todo Windows.",
    ];
    DeviceDetailNotConnected => [
        "{0} · Not connected",
        "{0} · Bağlı değil",
        "{0} · Nicht verbunden",
        "{0} · Non connecté",
        "{0} · No conectado",
    ];
    ClearShortcutFor => [
        "Clear shortcut for {0}",
        "{0} kısayolunu kaldır",
        "Tastenkürzel für {0} löschen",
        "Effacer le raccourci de {0}",
        "Quitar el atajo de {0}",
    ];
    CancelRecordingFor => [
        "Cancel recording for {0}",
        "{0} için tuş kaydını iptal et",
        "Aufzeichnung für {0} abbrechen",
        "Annuler la saisie pour {0}",
        "Cancelar la captura para {0}",
    ];
    ChangeShortcutFor => [
        "Change shortcut for {0}",
        "{0} kısayolunu değiştir",
        "Tastenkürzel für {0} ändern",
        "Modifier le raccourci de {0}",
        "Cambiar el atajo de {0}",
    ];
    SetShortcutFor => [
        "Set shortcut for {0}",
        "{0} için kısayol ata",
        "Tastenkürzel für {0} festlegen",
        "Définir un raccourci pour {0}",
        "Asignar un atajo a {0}",
    ];
    Cancel => ["Cancel", "İptal", "Abbrechen", "Annuler", "Cancelar"];
    Change => ["Change", "Değiştir", "Ändern", "Modifier", "Cambiar"];
    SetShortcut => ["Set", "Ata", "Festlegen", "Définir", "Asignar"];
    ShortcutNotSet => ["Not set", "Atanmadı", "Nicht belegt", "Non défini", "Sin asignar"];
    RecordingPrompt => [
        "Press keys…",
        "Tuşlara basın…",
        "Tasten drücken…",
        "En attente…",
        "Pulsa teclas…",
    ];
    ShortcutKeyNotSupported => [
        "That key cannot be used. Try a letter, a digit or a function key.",
        "Bu tuş kullanılamaz. Harf, rakam ya da işlev tuşu deneyin.",
        "Diese Taste ist nicht möglich. Verwenden Sie einen Buchstaben, eine Ziffer oder eine F-Taste.",
        "Touche non prise en charge. Essayez une lettre, un chiffre ou une touche F.",
        "Esa tecla no sirve. Prueba con una letra, un número o una tecla F.",
    ];
    ShortcutModifierRequired => [
        "Hold Ctrl, Alt or Shift as well.",
        "Ctrl, Alt ya da Shift tuşunu da basılı tutun.",
        "Halten Sie zusätzlich Strg, Alt oder Umschalt gedrückt.",
        "Maintenez aussi Ctrl, Alt ou Maj.",
        "Mantén pulsada también Ctrl, Alt o Mayús.",
    ];
    ShortcutInUseByApp => [
        "In use by another app. Try another combination.",
        "Başka bir uygulama kullanıyor. Farklı bir birleşim deneyin.",
        "Von einer anderen App belegt. Wählen Sie eine andere Kombination.",
        "Utilisé par une autre application. Essayez-en une autre.",
        "Otra aplicación lo usa. Prueba otra combinación.",
    ];
    ShortcutNothingReceived => [
        "Nothing came through. Another app may own that combination.",
        "Tuş algılanmadı. Bu birleşimi başka bir uygulama kullanıyor olabilir.",
        "Nichts empfangen. Eventuell belegt eine andere App diese Kombination.",
        "Rien reçu. Une autre application utilise peut-être ces touches.",
        "No llegó nada. Puede que otra aplicación use esa combinación.",
    ];
    ShortcutUpdateFailed => [
        "Could not update the shortcuts. Try again.",
        "Kısayollar güncellenemedi. Yeniden deneyin.",
        "Tastenkürzel nicht geändert. Versuchen Sie es erneut.",
        "Impossible de modifier les raccourcis. Réessayez.",
        "No se pudieron actualizar los atajos. Inténtalo de nuevo.",
    ];
    ShortcutAlreadyUsedFor => [
        "Already used for {0}.",
        "{0} için zaten kullanılıyor.",
        "Bereits für {0} vergeben.",
        "Déjà utilisé pour {0}.",
        "Ya se usa para {0}.",
    ];
    // Turkish starts the sentence with it.
    ShortcutPanelTarget => ["the panel", "Panel", "das Panel", "le panneau", "el panel"];
    ShortcutOtherDeviceTarget => [
        "another device",
        "Başka bir cihaz",
        "ein anderes Gerät",
        "un autre périphérique",
        "otro dispositivo",
    ];
    UnknownKeyCode => ["Key 0x{0}", "Tuş 0x{0}", "Taste 0x{0}", "Touche 0x{0}", "Tecla 0x{0}"];
    Space => ["Space", "Boşluk", "Leertaste", "Espace", "Espacio"];
    Tab => ["Tab", "Tab", "Tab", "Tab", "Tab"];
    Enter => ["Enter", "Enter", "Eingabe", "Entrée", "Entrar"];
    Backspace => ["Backspace", "Backspace", "Rücktaste", "Retour arrière", "Retroceso"];
    Insert => ["Insert", "Insert", "Einfg", "Inser", "Insert"];
    Delete => ["Delete", "Delete", "Entf", "Suppr", "Supr"];
    Home => ["Home", "Home", "Pos1", "Origine", "Inicio"];
    End => ["End", "End", "Ende", "Fin", "Fin"];
    PageUp => ["Page Up", "Page Up", "Bild auf", "Page préc.", "Re Pág"];
    PageDown => ["Page Down", "Page Down", "Bild ab", "Page suiv.", "Av Pág"];
    ArrowLeft => ["Left", "Sol ok", "Links", "Gauche", "Izquierda"];
    ArrowRight => ["Right", "Sağ ok", "Rechts", "Droite", "Derecha"];
    ArrowUp => ["Up", "Yukarı ok", "Oben", "Haut", "Arriba"];
    ArrowDown => ["Down", "Aşağı ok", "Unten", "Bas", "Abajo"];
    Ctrl => ["Ctrl", "Ctrl", "Strg", "Ctrl", "Ctrl"];
    Alt => ["Alt", "Alt", "Alt", "Alt", "Alt"];
    Shift => ["Shift", "Shift", "Umschalt", "Maj", "Mayús"];
    Win => ["Win", "Win", "Win", "Win", "Win"];

    // ---- Device priority.
    DevicePriority => [
        "Device priority",
        "Cihaz önceliği",
        "Gerätepriorität",
        "Priorité des périphériques",
        "Prioridad de dispositivos",
    ];
    // The view's own title, beside the Output/Input switch.
    PriorityViewTitle => [
        "Device priority",
        "Cihaz önceliği",
        "Gerätepriorität",
        "Priorité",
        "Prioridad",
    ];
    PriorityWithSummary => [
        "Device priority, {0}",
        "Cihaz önceliği, {0}",
        "Gerätepriorität, {0}",
        "Priorité des périphériques, {0}",
        "Prioridad de dispositivos, {0}",
    ];
    PrioritySummaryOn => ["On", "Açık", "An", "Activée", "Activada"];
    PrioritySummaryOutputs => ["Outputs", "Çıkışlar", "Ausgaben", "Sorties", "Salidas"];
    PrioritySummaryInputs => ["Inputs", "Girişler", "Eingaben", "Entrées", "Entradas"];
    PrioritySummaryOff => ["Off", "Kapalı", "Aus", "Désactivée", "Desactivada"];
    AnotherOutput => [
        "Another output",
        "Başka bir çıkış",
        "Eine andere Ausgabe",
        "Une autre sortie",
        "Otra salida",
    ];
    AnotherInput => [
        "Another input",
        "Başka bir giriş",
        "Eine andere Eingabe",
        "Une autre entrée",
        "Otra entrada",
    ];
    PriorityOffOutput => [
        "Off. The default output changes only when you or Windows change it.",
        "Kapalı. Varsayılan çıkış yalnızca siz ya da Windows değiştirdiğinde değişir.",
        "Aus. Die Standardausgabe ändert sich nur, wenn Sie oder Windows sie ändern.",
        "Désactivée. La sortie par défaut ne change que si vous ou Windows la changez.",
        "Desactivada. La salida predeterminada solo cambia si la cambias tú o Windows.",
    ];
    PriorityOffInput => [
        "Off. The default input changes only when you or Windows change it.",
        "Kapalı. Varsayılan giriş yalnızca siz ya da Windows değiştirdiğinde değişir.",
        "Aus. Die Standardeingabe ändert sich nur, wenn Sie oder Windows sie ändern.",
        "Désactivée. L’entrée par défaut ne change que si vous ou Windows la changez.",
        "Desactivada. La entrada predeterminada solo cambia si la cambias tú o Windows.",
    ];
    PriorityEmpty => [
        "Add the devices you use, the one you want most first.",
        "Kullandığınız cihazları ekleyin; en çok istediğiniz en üstte olsun.",
        "Fügen Sie Ihre Geräte hinzu, das bevorzugte zuerst.",
        "Ajoutez vos périphériques, le préféré en premier.",
        "Añade tus dispositivos, el preferido primero.",
    ];
    PriorityNoneConnected => [
        "None of these is connected, so the default stays as it is.",
        "Bunların hiçbiri bağlı değil; varsayılan olduğu gibi kalır.",
        "Keines davon ist verbunden, der Standard bleibt also, wie er ist.",
        "Aucun n’est connecté, le périphérique par défaut reste inchangé.",
        "Ninguno está conectado, así que el predeterminado no cambia.",
    ];
    PriorityFollowingDefault => [
        "{0} is the first one connected, and the default.",
        "{0}, bağlı olanların ilki ve varsayılan cihaz.",
        "{0} ist das erste verbundene Gerät und Standard.",
        "{0} est le premier connecté et celui par défaut.",
        "{0} es el primero conectado y el predeterminado.",
    ];
    PrioritySwitchingTo => [
        "Switching to {0}, the first one connected.",
        "Bağlı olanların ilki olan {0} cihazına geçiliyor.",
        "Wechsel zu {0}, dem ersten verbundenen Gerät.",
        "Passage à {0}, le premier connecté.",
        "Cambiando a {0}, el primero conectado.",
    ];
    PriorityManual => [
        "{0} was chosen by hand. The list applies again when a device in it is plugged in or removed.",
        "{0} elle seçildi. Listedeki bir cihaz takıldığında ya da çıkarıldığında liste yeniden uygulanır.",
        "{0} wurde von Hand gewählt. Die Liste gilt wieder, sobald ein Gerät daraus an- oder abgesteckt wird.",
        "{0} a été choisi manuellement. La liste s’applique de nouveau quand l’un de ses périphériques est branché ou retiré.",
        "{0} se eligió a mano. La lista vuelve a aplicarse cuando se conecta o se quita uno de sus dispositivos.",
    ];
    PriorityPaused => [
        "Paused: the default kept changing. The list applies again in a minute, or when you change it.",
        "Duraklatıldı: varsayılan sürekli değişti. Liste bir dakika sonra ya da siz değiştirdiğinizde yeniden uygulanır.",
        "Pausiert: Der Standard änderte sich ständig. Die Liste gilt in einer Minute wieder oder sobald Sie sie ändern.",
        "En pause : le périphérique par défaut changeait sans cesse. La liste s’applique de nouveau dans une minute, ou dès que vous la modifiez.",
        "En pausa: el predeterminado cambiaba sin parar. La lista vuelve a aplicarse en un minuto o cuando la cambies.",
    ];
    RemoveFromList => [
        "Remove {0} from the list",
        "{0} cihazını listeden çıkar",
        "{0} aus der Liste entfernen",
        "Retirer {0} de la liste",
        "Quitar {0} de la lista",
    ];
    MoveUp => [
        "Move {0} up",
        "{0} cihazını yukarı taşı",
        "{0} nach oben verschieben",
        "Monter {0}",
        "Subir {0}",
    ];
    MoveDown => [
        "Move {0} down",
        "{0} cihazını aşağı taşı",
        "{0} nach unten verschieben",
        "Descendre {0}",
        "Bajar {0}",
    ];
    AddToList => [
        "Add {0} to the list",
        "{0} cihazını listeye ekle",
        "{0} zur Liste hinzufügen",
        "Ajouter {0} à la liste",
        "Añadir {0} a la lista",
    ];
    SwitchingUnavailable => [
        "Switching is unavailable",
        "Cihaz değiştirilemiyor",
        "Wechseln nicht möglich",
        "Changement impossible",
        "No se puede cambiar",
    ];
    PriorityUnavailableHelp => [
        "Windows did not allow switching devices from here, so no list can switch them.",
        "Windows buradan cihaz değiştirmeye izin vermedi; bu yüzden liste de cihaz değiştiremez.",
        "Windows lässt hier keinen Gerätewechsel zu, daher kann auch keine Liste wechseln.",
        "Windows n’autorise pas le changement de périphérique ici : aucune liste ne peut donc en changer.",
        "Windows no permite cambiar de dispositivo desde aquí, así que ninguna lista puede hacerlo.",
    ];
    SwitchOutputsAutomatically => [
        "Switch outputs automatically",
        "Çıkışı otomatik değiştir",
        "Ausgabe automatisch wechseln",
        "Changer de sortie automatiquement",
        "Cambiar de salida automáticamente",
    ];
    SwitchInputsAutomatically => [
        "Switch inputs automatically",
        "Girişi otomatik değiştir",
        "Eingabe automatisch wechseln",
        "Changer d’entrée automatiquement",
        "Cambiar de entrada automáticamente",
    ];
    InOrderOfPreference => [
        "In order of preference",
        "Tercih sırasına göre",
        "In bevorzugter Reihenfolge",
        "Par ordre de préférence",
        "Por orden de preferencia",
    ];
    NoPriorityDevicesYet => [
        "No devices yet. Add one below.",
        "Henüz cihaz yok. Aşağıdan ekleyin.",
        "Noch keine Geräte. Unten hinzufügen.",
        "Aucun périphérique. Ajoutez-en un ci-dessous.",
        "Aún no hay dispositivos. Añade uno abajo.",
    ];
    AddADevice => [
        "Add a device",
        "Cihaz ekle",
        "Gerät hinzufügen",
        "Ajouter un périphérique",
        "Añadir un dispositivo",
    ];
    EveryDeviceListed => [
        "Every known device is in the list.",
        "Bilinen tüm cihazlar listede.",
        "Alle bekannten Geräte sind in der Liste.",
        "Tous les périphériques connus sont dans la liste.",
        "Todos los dispositivos conocidos están en la lista.",
    ];
    PriorityMoveHint => [
        "Ctrl+Up or Ctrl+Down moves the focused device.",
        "Ctrl+Yukarı/Aşağı ok seçili cihazı taşır.",
        "Strg+Pfeil hoch/runter verschiebt das Gerät.",
        "Ctrl+Haut/Bas déplace le périphérique actif.",
        "Ctrl+Arriba/Abajo mueve el dispositivo activo.",
    ];
    PriorityFirstConnectedHint => [
        "The first connected device becomes the default.",
        "Bağlı ilk cihaz varsayılan olur.",
        "Das erste verbundene Gerät wird Standard.",
        "Le premier connecté devient celui par défaut.",
        "El primero conectado será el predeterminado.",
    ];

    // ---- Appearance.
    Theme => ["Theme", "Tema", "Design", "Thème", "Tema"];
    ThemeWithName => ["Theme, {0}", "Tema, {0}", "Design, {0}", "Thème, {0}", "Tema, {0}"];
    NamedTheme => ["{0} theme", "{0} teması", "Design {0}", "Thème {0}", "Tema {0}"];
    Accent => [
        "Accent",
        "Vurgu rengi",
        "Akzentfarbe",
        "Couleur d’accentuation",
        "Color de énfasis",
    ];
    NamedAccent => [
        "{0} accent",
        "{0} vurgu rengi",
        "Akzentfarbe {0}",
        "Accentuation {0}",
        "Énfasis {0}",
    ];
    ThemeDefault => [
        "Theme default",
        "Temanın rengi",
        "Designfarbe",
        "Couleur du thème",
        "Color del tema",
    ];
    ThemeDefaultAccent => [
        "Theme default accent",
        "Temanın kendi vurgu rengi",
        "Akzentfarbe des Designs",
        "Accentuation du thème",
        "Énfasis del tema",
    ];
    AppearanceAppliesNow => [
        "Applies at once; nothing restarts.",
        "Hemen uygulanır, yeniden başlatma gerekmez.",
        "Gilt sofort, ohne Neustart.",
        "S’applique immédiatement, sans redémarrage.",
        "Se aplica al instante, sin reiniciar.",
    ];
    FollowWindowsTheme => [
        "Follow Windows light/dark",
        "Windows’un açık/koyu modunu izle",
        "Hell/Dunkel von Windows übernehmen",
        "Suivre le mode de Windows",
        "Seguir el modo de Windows",
    ];
    FollowWindowsThemeHint => [
        "Picks the theme’s light or dark table.",
        "Temanın açık ya da koyu sürümünü seçer.",
        "Wählt die helle oder dunkle Variante.",
        "Choisit la variante claire ou sombre du thème.",
        "Elige la variante clara u oscura del tema.",
    ];
    ThemeVariant => ["Use", "Mod", "Modus", "Mode", "Modo"];
    ThemeLight => ["Light", "Açık", "Hell", "Clair", "Claro"];
    ThemeDark => ["Dark", "Koyu", "Dunkel", "Sombre", "Oscuro"];
    Opacity => ["Opacity", "Opaklık", "Deckkraft", "Opacité", "Opacidad"];
    ThemeViolet => ["Violet", "Mor", "Violett", "Violet", "Violeta"];
    ThemeMidnight => ["Midnight", "Gece", "Mitternacht", "Minuit", "Medianoche"];
    ThemeGraphite => ["Graphite", "Grafit", "Graphit", "Graphite", "Grafito"];
    ThemeSakura => ["Sakura", "Sakura", "Sakura", "Sakura", "Sakura"];
    ThemeEmber => ["Ember", "Kor", "Glut", "Braise", "Brasa"];
    ThemeForest => ["Forest", "Orman", "Wald", "Forêt", "Bosque"];
    AccentViolet => ["Violet", "Mor", "Violett", "Violet", "Violeta"];
    AccentCyan => ["Cyan", "Camgöbeği", "Cyan", "Cyan", "Cian"];
    AccentMint => ["Mint", "Nane", "Mint", "Menthe", "Menta"];
    AccentOrange => ["Orange", "Turuncu", "Orange", "Orange", "Naranja"];
    AccentRose => ["Rose", "Pembe", "Rosé", "Rose", "Rosa"];
    AccentGold => ["Gold", "Altın", "Gold", "Or", "Oro"];
    AccentSky => ["Sky", "Gök mavisi", "Himmelblau", "Bleu ciel", "Celeste"];

    // ---- Profiles: export, import and cleanup.
    ProfilesTitle => ["Profiles", "Profiller", "Profile", "Profils", "Perfiles"];
    ProfilesWithSummary => [
        "Profiles, {0}",
        "Profiller, {0}",
        "Profile, {0}",
        "Profils, {0}",
        "Perfiles, {0}",
    ];
    ProfilesNoneSaved => ["None saved", "Kayıt yok", "Nichts gespeichert", "Aucun", "Ninguno"];
    ProfilesSavedCountOne => [
        "{0} saved",
        "{0} kayıtlı",
        "{0} gespeichert",
        "{0} enregistré",
        "{0} guardado",
    ];
    ProfilesSavedCountMany => [
        "{0} saved",
        "{0} kayıtlı",
        "{0} gespeichert",
        "{0} enregistrés",
        "{0} guardados",
    ];
    BackUpAndRestore => [
        "Back up and restore",
        "Yedekle ve geri yükle",
        "Sichern und wiederherstellen",
        "Sauvegarder et restaurer",
        "Copia de seguridad y restauración",
    ];
    SaveToFile => [
        "Save to a file",
        "Dosyaya kaydet",
        "In Datei speichern",
        "Enregistrer dans un fichier",
        "Guardar en un archivo",
    ];
    ExportButton => ["Export…", "Dışa aktar…", "Exportieren…", "Exporter…", "Exportar…"];
    Exporting => [
        "Exporting…",
        "Dışa aktarılıyor…",
        "Wird exportiert…",
        "Exportation…",
        "Exportando…",
    ];
    ExportProfiles => [
        "Export profiles",
        "Profilleri dışa aktar",
        "Profile exportieren",
        "Exporter les profils",
        "Exportar perfiles",
    ];
    IncludeSettings => [
        "Include settings",
        "Ayarları da ekle",
        "Einstellungen einschließen",
        "Inclure les paramètres",
        "Incluir la configuración",
    ];
    LoadFromFile => [
        "Load from a file",
        "Dosyadan yükle",
        "Aus Datei laden",
        "Charger depuis un fichier",
        "Cargar desde un archivo",
    ];
    ImportButton => ["Import…", "İçe aktar…", "Importieren…", "Importer…", "Importar…"];
    Opening => ["Opening…", "Açılıyor…", "Wird geöffnet…", "Ouverture…", "Abriendo…"];
    ImportProfiles => [
        "Import profiles",
        "Profilleri içe aktar",
        "Profile importieren",
        "Importer des profils",
        "Importar perfiles",
    ];
    CleanUpSection => ["Clean up", "Temizlik", "Bereinigen", "Nettoyage", "Limpieza"];
    CleanupNote => [
        "Checked each time Resonance starts. A level counts as seen whenever its app plays.",
        "Resonance her açıldığında denetlenir. Bir ses düzeyi, uygulaması her ses çaldığında görülmüş sayılır.",
        "Wird bei jedem Start von Resonance geprüft. Eine Lautstärke gilt als gesehen, sobald ihre App etwas abspielt.",
        "Vérifié à chaque démarrage de Resonance. Un volume compte comme vu dès que son application joue du son.",
        "Se comprueba cada vez que se inicia Resonance. Un volumen cuenta como visto cuando su aplicación suena.",
    ];
    NoSavedLevelsYet => [
        "No saved levels yet.",
        "Henüz kayıtlı ses düzeyi yok.",
        "Noch keine Lautstärken gespeichert.",
        "Aucun volume enregistré.",
        "Aún no hay volúmenes guardados.",
    ];
    StoredLevelsOne => [
        "{0} saved level",
        "{0} kayıtlı ses düzeyi",
        "{0} gespeicherte Lautstärke",
        "{0} volume enregistré",
        "{0} volumen guardado",
    ];
    StoredLevelsMany => [
        "{0} saved levels",
        "{0} kayıtlı ses düzeyi",
        "{0} gespeicherte Lautstärken",
        "{0} volumes enregistrés",
        "{0} volúmenes guardados",
    ];
    StoredDevicesOne => [
        "{0} device",
        "{0} cihaz",
        "{0} Gerät",
        "{0} périphérique",
        "{0} dispositivo",
    ];
    StoredDevicesMany => [
        "{0} devices",
        "{0} cihaz",
        "{0} Geräten",
        "{0} périphériques",
        "{0} dispositivos",
    ];
    // Turkish puts the place first and fixes its case on the noun the
    // device counts above end in: "2 cihazda 5 kayıtlı ses düzeyi."
    StoredSummary => ["{0} on {1}.", "{1}da {0}.", "{0} auf {1}.", "{0} sur {1}.", "{0} en {1}."];
    CleanupRemoveAfter => [
        "Remove entries not seen for",
        "Saklama süresi",
        "Aufbewahrungsdauer",
        "Durée de conservation",
        "Tiempo de conservación",
    ];
    CleanupKeepLonger => [
        "Keep entries longer",
        "Kayıtları daha uzun sakla",
        "Einträge länger behalten",
        "Garder les entrées plus longtemps",
        "Conservar las entradas más tiempo",
    ];
    CleanupRemoveSooner => [
        "Remove entries sooner",
        "Kayıtları daha erken sil",
        "Einträge früher löschen",
        "Supprimer les entrées plus tôt",
        "Quitar las entradas antes",
    ];
    CleanupNever => ["Never", "Süresiz", "Für immer", "Illimitée", "Ilimitado"];
    CleanupOneYear => ["1 year", "1 yıl", "1 Jahr", "1 an", "1 año"];
    CleanupDays => ["{0} days", "{0} gün", "{0} Tage", "{0} jours", "{0} días"];
    Remove => ["Remove", "Sil", "Löschen", "Supprimer", "Quitar"];
    RemoveEntriesOne => [
        "Remove {0} entry",
        "{0} kaydı sil",
        "{0} Eintrag löschen",
        "Supprimer {0} entrée",
        "Quitar {0} entrada",
    ];
    RemoveEntriesMany => [
        "Remove {0} entries",
        "{0} kaydı sil",
        "{0} Einträge löschen",
        "Supprimer {0} entrées",
        "Quitar {0} entradas",
    ];
    RemoveEntriesQuestionOne => [
        "Remove {0} entry?",
        "{0} kayıt silinsin mi?",
        "{0} Eintrag löschen?",
        "Supprimer {0} entrée ?",
        "¿Quitar {0} entrada?",
    ];
    RemoveEntriesQuestionMany => [
        "Remove {0} entries?",
        "{0} kayıt silinsin mi?",
        "{0} Einträge löschen?",
        "Supprimer {0} entrées ?",
        "¿Quitar {0} entradas?",
    ];
    KeepTheEntries => [
        "Keep the entries",
        "Kayıtları sakla",
        "Einträge behalten",
        "Garder les entrées",
        "Conservar las entradas",
    ];
    SavedLevelsKeptForever => [
        "Saved levels are kept until you forget them.",
        "Kayıtlı düzeyler siz silene kadar saklanır.",
        "Lautstärken bleiben, bis Sie sie löschen.",
        "Les volumes restent jusqu’à leur suppression.",
        "Los volúmenes se conservan hasta que los borres.",
    ];
    CleanUpNow => [
        "Clean up now",
        "Şimdi temizle",
        "Jetzt bereinigen",
        "Nettoyer",
        "Limpiar ahora",
    ];
    NothingToRemove => [
        "Nothing to remove",
        "Silinecek kayıt yok",
        "Nichts zu löschen",
        "Rien à supprimer",
        "Nada que quitar",
    ];
    EntriesToRemoveOne => [
        "{0} entry to remove",
        "{0} kayıt silinecek",
        "{0} Eintrag zu löschen",
        "{0} entrée à supprimer",
        "{0} entrada por quitar",
    ];
    EntriesToRemoveMany => [
        "{0} entries to remove",
        "{0} kayıt silinecek",
        "{0} Einträge zu löschen",
        "{0} entrées à supprimer",
        "{0} entradas por quitar",
    ];
    SeenToday => ["Seen today", "Bugün görüldü", "Heute gesehen", "Vu aujourd’hui", "Visto hoy"];
    SeenYesterday => ["Seen yesterday", "Dün görüldü", "Gestern gesehen", "Vu hier", "Visto ayer"];
    SeenDaysAgo => [
        "Seen {0} days ago",
        "{0} gün önce görüldü",
        "Vor {0} Tagen gesehen",
        "Vu il y a {0} jours",
        "Visto hace {0} días",
    ];
    SeenWeeksAgo => [
        "Seen {0} weeks ago",
        "{0} hafta önce görüldü",
        "Vor {0} Wochen gesehen",
        "Vu il y a {0} semaines",
        "Visto hace {0} semanas",
    ];
    SeenMonthsAgo => [
        "Seen {0} months ago",
        "{0} ay önce görüldü",
        "Vor {0} Monaten gesehen",
        "Vu il y a {0} mois",
        "Visto hace {0} meses",
    ];
    SeenOverAYearAgo => [
        "Seen over a year ago",
        "Bir yıldır görülmedi",
        "Vor über einem Jahr gesehen",
        "Vu il y a plus d’un an",
        "Visto hace más de un año",
    ];

    // ---- Import preview.
    ImportColumnDevicesOne => ["device", "cihaz", "Gerät", "périphérique", "dispositivo"];
    ImportColumnDevicesMany => ["devices", "cihaz", "Geräte", "périphériques", "dispositivos"];
    ImportColumnEntriesOne => ["entry", "kayıt", "Eintrag", "entrée", "entrada"];
    ImportColumnEntriesMany => ["entries", "kayıt", "Einträge", "entrées", "entradas"];
    ImportColumnNewOne => ["new", "yeni", "neu", "nouvelle", "nueva"];
    ImportColumnNewMany => ["new", "yeni", "neu", "nouvelles", "nuevas"];
    ImportColumnReplacedOne => ["replaced", "değişecek", "ersetzt", "remplacée", "reemplazada"];
    ImportColumnReplacedMany => [
        "replaced",
        "değişecek",
        "ersetzt",
        "remplacées",
        "reemplazadas",
    ];
    HowToImport => [
        "How to import",
        "İçe aktarma biçimi",
        "Art des Imports",
        "Mode d’importation",
        "Cómo importar",
    ];
    Merge => ["Merge", "Birleştir", "Ergänzen", "Fusionner", "Combinar"];
    Replace => ["Replace", "Değiştir", "Ersetzen", "Remplacer", "Reemplazar"];
    AddToWhatIsSaved => [
        "Add to what is saved",
        "Kayıtlı olana ekle",
        "Vorhandenes ergänzen",
        "Ajouter à l’existant",
        "Suma a lo actual",
    ];
    ReplaceWhatIsSaved => [
        "Replace what is saved",
        "Kayıtlı olanı değiştir",
        "Vorhandenes ersetzen",
        "Remplacer l’existant",
        "Sustituye todo",
    ];
    AlsoImportSettings => [
        "Also import settings",
        "Ayarları da içe aktar",
        "Auch Einstellungen importieren",
        "Importer aussi les paramètres",
        "Importar también la configuración",
    ];
    NotInThisFile => [
        "Not in this file",
        "Bu dosyada yok",
        "Nicht enthalten",
        "Non inclus",
        "No incluida",
    ];
    ReplaceExplanation => [
        "Every saved level and output choice not in the file is removed. Export first to keep a copy.",
        "Dosyada olmayan tüm kayıtlı düzeyler ve çıkış seçimleri silinir. Bir kopya için önce dışa aktarın.",
        "Alle gespeicherten Lautstärken und Ausgaben, die nicht in der Datei sind, werden entfernt. Exportieren Sie vorher, um eine Kopie zu behalten.",
        "Tous les volumes et choix de sortie absents du fichier sont supprimés. Exportez d’abord pour garder une copie.",
        "Se quitan todos los volúmenes y salidas guardados que no estén en el archivo. Exporta antes para conservar una copia.",
    ];
    MergeExplanation => [
        "The file’s levels replace the same app on the same device; other saved levels stay.",
        "Dosyadaki düzeyler aynı cihazdaki aynı uygulamanın yerine geçer; diğer kayıtlı düzeyler kalır.",
        "Die Lautstärken der Datei ersetzen dieselbe App auf demselben Gerät; alle anderen bleiben erhalten.",
        "Les volumes du fichier remplacent ceux de la même application sur le même périphérique ; les autres restent.",
        "Los volúmenes del archivo sustituyen a los de la misma aplicación en el mismo dispositivo; el resto se conserva.",
    ];
    AppsMoveOutputOne => [
        "{0} app will play on another output.",
        "{0} uygulama başka bir çıkışta çalacak.",
        "{0} App spielt dann auf einer anderen Ausgabe.",
        "{0} application jouera sur une autre sortie.",
        "{0} aplicación sonará en otra salida.",
    ];
    AppsMoveOutputMany => [
        "{0} apps will play on another output.",
        "{0} uygulama başka bir çıkışta çalacak.",
        "{0} Apps spielen dann auf einer anderen Ausgabe.",
        "{0} applications joueront sur une autre sortie.",
        "{0} aplicaciones sonarán en otra salida.",
    ];
    Import => ["Import", "İçe aktar", "Importieren", "Importer", "Importar"];
    Importing => [
        "Importing…",
        "İçe aktarılıyor…",
        "Wird importiert…",
        "Importation…",
        "Importando…",
    ];
    CancelImport => [
        "Cancel the import",
        "İçe aktarmayı iptal et",
        "Import abbrechen",
        "Annuler l’importation",
        "Cancelar la importación",
    ];

    // ---- What an export or import reports.
    SaveDialogFailed => [
        "Could not open the Save dialog.",
        "Kaydetme penceresi açılamadı.",
        "Der Speichern-Dialog ließ sich nicht öffnen.",
        "Impossible d’ouvrir la fenêtre Enregistrer.",
        "No se pudo abrir el cuadro Guardar.",
    ];
    OpenDialogFailed => [
        "Could not open the Open dialog.",
        "Açma penceresi açılamadı.",
        "Der Öffnen-Dialog ließ sich nicht öffnen.",
        "Impossible d’ouvrir la fenêtre Ouvrir.",
        "No se pudo abrir el cuadro Abrir.",
    ];
    NothingToExport => [
        "Nothing is saved yet to export.",
        "Dışa aktarılacak kayıt yok.",
        "Noch nichts zum Exportieren gespeichert.",
        "Rien n’est encore enregistré à exporter.",
        "Aún no hay nada guardado para exportar.",
    ];
    TooManyToExport => [
        "Too many saved levels to fit in one file.",
        "Kayıtlı düzeyler tek dosyaya sığmayacak kadar çok.",
        "Zu viele Lautstärken für eine einzige Datei.",
        "Trop de volumes pour un seul fichier.",
        "Demasiados volúmenes para un solo archivo.",
    ];
    ProtectedFile => [
        "{0} is Resonance’s own profile file. Choose another name.",
        "{0}, Resonance’ın kendi profil dosyası. Başka bir ad seçin.",
        "{0} ist die eigene Profildatei von Resonance. Wählen Sie einen anderen Namen.",
        "{0} est le fichier de profils de Resonance. Choisissez un autre nom.",
        "{0} es el archivo de perfiles de Resonance. Elige otro nombre.",
    ];
    CouldNotSave => [
        "Could not save {0}.",
        "{0} kaydedilemedi.",
        "{0} konnte nicht gespeichert werden.",
        "Impossible d’enregistrer {0}.",
        "No se pudo guardar {0}.",
    ];
    CouldNotRead => [
        "Could not read {0}.",
        "{0} okunamadı.",
        "{0} konnte nicht gelesen werden.",
        "Impossible de lire {0}.",
        "No se pudo leer {0}.",
    ];
    NamedFileTooLarge => [
        "{0} is too large to be a profile file.",
        "{0} profil dosyası için fazla büyük.",
        "{0} ist zu groß für eine Profildatei.",
        "{0} est trop volumineux pour des profils.",
        "{0} es demasiado grande para perfiles.",
    ];
    SavedTo => [
        "Saved to {0}.",
        "{0} olarak kaydedildi.",
        "In {0} gespeichert.",
        "Enregistré dans {0}.",
        "Guardado en {0}.",
    ];
    CouldNotStart => [
        "Could not start. Try again.",
        "Başlatılamadı. Yeniden deneyin.",
        "Start fehlgeschlagen. Erneut versuchen.",
        "Impossible de démarrer. Réessayez.",
        "No se pudo iniciar. Inténtalo de nuevo.",
    ];
    NoAnswer => [
        "Resonance did not answer. Try again.",
        "Resonance yanıt vermedi. Yeniden deneyin.",
        "Resonance antwortet nicht. Erneut versuchen.",
        "Resonance n’a pas répondu. Réessayez.",
        "Resonance no respondió. Inténtalo de nuevo.",
    ];
    NotJson => [
        "This file is not valid JSON.",
        "Bu dosya geçerli bir JSON değil.",
        "Diese Datei ist kein gültiges JSON.",
        "Ce fichier n’est pas un JSON valide.",
        "Este archivo no es un JSON válido.",
    ];
    WrongFormat => [
        "This is not a Resonance profile file.",
        "Bu bir Resonance profil dosyası değil.",
        "Das ist keine Resonance-Profildatei.",
        "Ce n’est pas un fichier de profils Resonance.",
        "No es un archivo de perfiles de Resonance.",
    ];
    NeedsNewer => [
        "This file needs a newer Resonance.",
        "Daha yeni bir Resonance sürümü gerekiyor.",
        "Erfordert ein neueres Resonance.",
        "Nécessite un Resonance plus récent.",
        "Necesita un Resonance más nuevo.",
    ];
    NeedsNewerFormat => [
        "This file needs a newer Resonance (format {0}).",
        "Daha yeni bir Resonance sürümü gerekiyor (biçim {0}).",
        "Erfordert ein neueres Resonance (Format {0}).",
        "Nécessite un Resonance plus récent (format {0}).",
        "Necesita un Resonance más nuevo (formato {0}).",
    ];
    NoUsableProfiles => [
        "This file holds no usable profiles.",
        "Bu dosyada kullanılabilir profil yok.",
        "Diese Datei enthält keine verwendbaren Profile.",
        "Ce fichier ne contient aucun profil utilisable.",
        "Este archivo no contiene perfiles utilizables.",
    ];
    FileTooLarge => [
        "This file is too large to be a profile file.",
        "Bu dosya, profil dosyası için fazla büyük.",
        "Diese Datei ist zu groß für eine Profildatei.",
        "Fichier trop volumineux pour des profils.",
        "Demasiado grande para un archivo de perfiles.",
    ];
    ImportNotSaved => [
        "Import not saved yet; Resonance keeps trying.",
        "İçe aktarma kaydedilemedi; yeniden denenecek.",
        "Import nicht gespeichert, neuer Versuch folgt.",
        "Importation non enregistrée ; nouvel essai.",
        "No se guardó la importación; se reintentará.",
    ];
    ImportedOne => [
        "Imported {0} entry ({1} new, {2} replaced).",
        "{0} kayıt içe aktarıldı ({1} yeni, {2} değişen).",
        "{0} Eintrag importiert (neu: {1}, ersetzt: {2}).",
        "{0} entrée importée (nouvelles : {1}, remplacées : {2}).",
        "{0} entrada importada (nuevas: {1}, reemplazadas: {2}).",
    ];
    ImportedMany => [
        "Imported {0} entries ({1} new, {2} replaced).",
        "{0} kayıt içe aktarıldı ({1} yeni, {2} değişen).",
        "{0} Einträge importiert (neu: {1}, ersetzt: {2}).",
        "{0} entrées importées (nouvelles : {1}, remplacées : {2}).",
        "{0} entradas importadas (nuevas: {1}, reemplazadas: {2}).",
    ];
    ImportedWithSettingsOne => [
        "Imported {0} entry and settings ({1} new, {2} replaced).",
        "{0} kayıt ve ayarlar içe aktarıldı ({1} yeni, {2} değişen).",
        "{0} Eintrag und Einstellungen importiert (neu: {1}, ersetzt: {2}).",
        "{0} entrée et paramètres importés (nouvelles : {1}, remplacées : {2}).",
        "{0} entrada y configuración importadas (nuevas: {1}, reemplazadas: {2}).",
    ];
    ImportedWithSettingsMany => [
        "Imported {0} entries and settings ({1} new, {2} replaced).",
        "{0} kayıt ve ayarlar içe aktarıldı ({1} yeni, {2} değişen).",
        "{0} Einträge und Einstellungen importiert (neu: {1}, ersetzt: {2}).",
        "{0} entrées et paramètres importés (nouvelles : {1}, remplacées : {2}).",
        "{0} entradas y configuración importadas (nuevas: {1}, reemplazadas: {2}).",
    ];
    FilterProfiles => [
        "Resonance profiles (*.json)",
        "Resonance profilleri (*.json)",
        "Resonance-Profile (*.json)",
        "Profils Resonance (*.json)",
        "Perfiles de Resonance (*.json)",
    ];
    FilterAllFiles => [
        "All files (*.*)",
        "Tüm dosyalar (*.*)",
        "Alle Dateien (*.*)",
        "Tous les fichiers (*.*)",
        "Todos los archivos (*.*)",
    ];

    // ---- Toasts.
    ToastOutputDevice => [
        "Output device",
        "Çıkış cihazı",
        "Ausgabegerät",
        "Périphérique de sortie",
        "Dispositivo de salida",
    ];
    ToastPartlySwitched => [
        "Only partly switched to",
        "Kısmen bu cihaza geçildi",
        "Nur teilweise gewechselt zu",
        "Changement partiel vers",
        "Cambio parcial a",
    ];
    ToastCouldNotSwitch => [
        "Could not switch",
        "Geçiş yapılamadı",
        "Wechsel fehlgeschlagen",
        "Changement impossible",
        "No se pudo cambiar",
    ];
    ToastOutputUnchanged => [
        "Output device unchanged",
        "Çıkış cihazı değişmedi",
        "Ausgabegerät unverändert",
        "Sortie inchangée",
        "La salida no cambió",
    ];
    ToastNoDeviceConnected => [
        "No device connected",
        "Bağlı cihaz yok",
        "Kein Gerät verbunden",
        "Aucun périphérique connecté",
        "Ningún dispositivo conectado",
    ];
    ToastOutputByPriority => [
        "Output device, by priority",
        "Çıkış cihazı, önceliğe göre",
        "Ausgabegerät, nach Priorität",
        "Sortie, par priorité",
        "Salida, por prioridad",
    ];
    ToastInputByPriority => [
        "Input device, by priority",
        "Giriş cihazı, önceliğe göre",
        "Eingabegerät, nach Priorität",
        "Entrée, par priorité",
        "Entrada, por prioridad",
    ];
    ToastPriorityPaused => [
        "Device priority paused",
        "Cihaz önceliği duraklatıldı",
        "Gerätepriorität pausiert",
        "Priorité en pause",
        "Prioridad en pausa",
    ];
    ToastDefaultKeptChanging => [
        "The default kept changing",
        "Varsayılan sürekli değişti",
        "Standard wechselte ständig",
        "Changements trop fréquents",
        "Demasiados cambios seguidos",
    ];
    ToastUpdateAvailable => [
        "Update available",
        "Güncelleme var",
        "Update verfügbar",
        "Mise à jour disponible",
        "Actualización disponible",
    ];
    ToastUpdateVersion => [
        "Resonance {0}",
        "Resonance {0}",
        "Resonance {0}",
        "Resonance {0}",
        "Resonance {0}",
    ];

    // ---- Tray menu and corner widget.
    TrayOpenResonance => [
        "Open Resonance",
        "Resonance’ı aç",
        "Resonance öffnen",
        "Ouvrir Resonance",
        "Abrir Resonance",
    ];
    TrayOpenResonanceWithShortcut => [
        "Open Resonance ({0})",
        "Resonance’ı aç ({0})",
        "Resonance öffnen ({0})",
        "Ouvrir Resonance ({0})",
        "Abrir Resonance ({0})",
    ];
    TrayQuitResonance => [
        "Quit Resonance",
        "Resonance’tan çık",
        "Resonance beenden",
        "Quitter Resonance",
        "Salir de Resonance",
    ];
    WidgetNoDevices => [
        "No devices",
        "Cihaz yok",
        "Keine Geräte",
        "Aucun périphérique",
        "Sin dispositivos",
    ];
    WidgetProfileOnly => [
        "Profile-only",
        "Yalnızca profil",
        "Nur Profile",
        "Profils seuls",
        "Solo perfiles",
    ];
    WidgetClickToSwitch => [
        "Click to switch",
        "Değiştirmek için tıklayın",
        "Zum Wechseln klicken",
        "Cliquez pour changer",
        "Haz clic para cambiar",
    ];
    WidgetSwitchInWindows => [
        "Change the device in Windows Settings. Levels still follow it.",
        "Cihazı Windows Ayarları’ndan değiştirin. Ses düzeyleri yine uygulanır.",
        "Wechseln Sie das Gerät in den Windows-Einstellungen. Die Lautstärken folgen.",
        "Changez de périphérique dans les Paramètres Windows. Les volumes suivent.",
        "Cambia el dispositivo en Configuración de Windows. Los volúmenes se ajustan.",
    ];
    WidgetOpenPanel => [
        "Open panel",
        "Paneli aç",
        "Panel öffnen",
        "Ouvrir le panneau",
        "Abrir el panel",
    ];
    WidgetHideIcon => [
        "Hide icon",
        "Simgeyi gizle",
        "Symbol ausblenden",
        "Masquer l’icône",
        "Ocultar el icono",
    ];
}

/// `key` in `lang`, with its numbered placeholders filled from `args`. A
/// placeholder without an argument is left as it is, and an argument's own
/// text is never read for placeholders.
pub(crate) fn fmt(lang: Lang, key: Key, args: &[&str]) -> String {
    let template = tr(lang, key);
    let mut output = String::with_capacity(template.len() + 16);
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

/// Of a pair of keys, the one for `n` things: `one` for a single thing,
/// `many` otherwise. French counts zero as singular too.
pub(crate) fn pick(lang: Lang, (one, many): (Key, Key), n: usize) -> Key {
    let single = n == 1 || (n == 0 && lang == Lang::Fr);
    if single {
        one
    } else {
        many
    }
}

/// A count and its noun, from the pair of keys [`pick`] chooses between,
/// each taking the number as `{0}`.
pub(crate) fn count(lang: Lang, keys: (Key, Key), n: usize) -> String {
    count_in(lang, keys, n, &[])
}

/// The same, for a sentence that takes more than the number: `rest` fills
/// `{1}` onwards.
pub(crate) fn count_in(lang: Lang, keys: (Key, Key), n: usize, rest: &[&str]) -> String {
    let n_text = n.to_string();
    let args: Vec<&str> = std::iter::once(n_text.as_str())
        .chain(rest.iter().copied())
        .collect();
    fmt(lang, pick(lang, keys, n), &args)
}

/// A percentage written the way `lang` writes it: `64%`, `%64`, `64 %`.
pub(crate) fn percent(lang: Lang, fraction: f32) -> String {
    fmt(lang, Key::Percent, &[&format!("{:.0}", fraction * 100.0)])
}

/// Splits `{digits}tail` into the number and the tail.
fn placeholder(part: &str) -> Option<(usize, &str)> {
    let (digits, tail) = part.split_once('}')?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((digits.parse().ok()?, tail))
}

/// The Windows display language, or English when it is not one the table
/// has.
#[cfg(windows)]
pub(crate) fn system_lang() -> Lang {
    use windows::core::link;

    // Declared here rather than through a `windows` feature: it is the only
    // function the crate needs from Win32_Globalization.
    link!("kernel32.dll" "system" fn GetUserDefaultUILanguage() -> u16);

    // SAFETY: Takes no arguments and only reads the user's settings.
    let langid = unsafe { GetUserDefaultUILanguage() };
    Lang::from_langid(langid).unwrap_or_default()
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
    fn every_key_has_text_in_every_language() {
        for &key in ALL_KEYS {
            for lang in Lang::ALL {
                let text = tr(lang, key);
                assert!(!text.trim().is_empty(), "{lang:?} {key:?}");
                assert_eq!(text, text.trim(), "{lang:?} {key:?} has stray spaces");
            }
        }
    }

    #[test]
    fn placeholders_match_english_in_every_language() {
        for &key in ALL_KEYS {
            let expected = placeholders(tr(Lang::En, key));
            for lang in Lang::ALL {
                assert_eq!(placeholders(tr(lang, key)), expected, "{lang:?} {key:?}");
            }
        }
    }

    /// Placeholders are numbered from zero without gaps, and a brace is
    /// never left unmatched, so a template cannot hide a typo.
    #[test]
    fn placeholders_are_well_formed() {
        for &key in ALL_KEYS {
            for lang in Lang::ALL {
                let text = tr(lang, key);
                let found = placeholders(text);
                let expected: BTreeSet<usize> = (0..found.len()).collect();
                assert_eq!(found, expected, "{lang:?} {key:?}");
                assert_eq!(
                    text.matches('{').count(),
                    text.matches('}').count(),
                    "{lang:?} {key:?}"
                );
                assert_eq!(text.matches('{').count(), found.len(), "{lang:?} {key:?}");
            }
        }
    }

    /// A loose guard against a translation that is plainly not one: real fit
    /// is checked by drawing every view in every language.
    #[test]
    fn translations_stay_near_the_english_length() {
        for &key in ALL_KEYS {
            let english = tr(Lang::En, key).chars().count();
            for lang in Lang::ALL {
                let translated = tr(lang, key).chars().count();
                assert!(
                    translated * 2 <= english * 5 + 40,
                    "{lang:?} {key:?}: {translated} characters, English {english}",
                );
            }
        }
    }

    #[test]
    fn windows_language_ids_map_by_primary_language() {
        for (langid, expected) in [
            (0x0409, Some(Lang::En)), // English (United States)
            (0x0809, Some(Lang::En)), // English (United Kingdom)
            (0x041F, Some(Lang::Tr)), // Turkish (Türkiye)
            (0x0407, Some(Lang::De)), // German (Germany)
            (0x0C07, Some(Lang::De)), // German (Austria)
            (0x0807, Some(Lang::De)), // German (Switzerland)
            (0x040C, Some(Lang::Fr)), // French (France)
            (0x0C0C, Some(Lang::Fr)), // French (Canada)
            (0x0C0A, Some(Lang::Es)), // Spanish (Spain, modern sort)
            (0x080A, Some(Lang::Es)), // Spanish (Mexico)
            (0x0416, None),           // Portuguese (Brazil)
            (0x0411, None),           // Japanese
            (0x0000, None),           // LANG_NEUTRAL
            (0x007F, None),           // LANG_INVARIANT
        ] {
            assert_eq!(Lang::from_langid(langid), expected, "{langid:#06x}");
        }
    }

    #[test]
    fn a_language_the_table_lacks_falls_back_to_english() {
        assert_eq!(Lang::from_langid(0x0416).unwrap_or_default(), Lang::En);
        assert_eq!(Lang::resolve(Language::System, Lang::default()), Lang::En);
    }

    #[test]
    fn a_setting_names_its_language_or_follows_the_system() {
        assert_eq!(Lang::resolve(Language::System, Lang::Tr), Lang::Tr);
        assert_eq!(Lang::resolve(Language::System, Lang::Fr), Lang::Fr);
        for (setting, lang) in [
            (Language::English, Lang::En),
            (Language::Turkish, Lang::Tr),
            (Language::German, Lang::De),
            (Language::French, Lang::Fr),
            (Language::Spanish, Lang::Es),
        ] {
            assert_eq!(Lang::resolve(setting, Lang::Tr), lang);
            assert_eq!(Lang::resolve(setting, Lang::En), lang);
        }
    }

    #[test]
    fn the_system_language_is_one_the_table_has() {
        assert!(Lang::ALL.contains(&system_lang()));
    }

    #[test]
    fn format_reorders_arguments_and_leaves_their_text_alone() {
        assert_eq!(
            fmt(Lang::Tr, Key::LiveLevelsSavedOnMany, &["2", "3", "DAC {0}"]),
            "DAC {0}: 2/3 kayıtlı",
        );
        assert_eq!(
            fmt(Lang::En, Key::SavedLevelsOnMany, &["2"]),
            "2 saved on {1}"
        );
        assert_eq!(fmt(Lang::En, Key::Close, &["unused"]), "Close");
    }

    /// One of anything reads in the singular where the language makes the
    /// difference: French and Spanish make their nouns and participles
    /// agree with the count.
    #[test]
    fn one_of_anything_reads_in_the_singular() {
        let saved = (Key::ProfilesSavedCountOne, Key::ProfilesSavedCountMany);
        assert_eq!(count(Lang::Fr, saved, 1), "1 enregistré");
        assert_eq!(count(Lang::Es, saved, 1), "1 guardado");
        assert_eq!(count(Lang::Fr, saved, 2), "2 enregistrés");
        assert_eq!(count(Lang::En, saved, 1), "1 saved");

        let on = (Key::SavedLevelsOnOne, Key::SavedLevelsOnMany);
        assert_eq!(
            count_in(Lang::Fr, on, 1, &["Enceintes"]),
            "1 enregistré sur Enceintes"
        );
        assert_eq!(
            count_in(Lang::Es, on, 1, &["Altavoces"]),
            "1 guardado en Altavoces"
        );
        assert_eq!(
            count_in(Lang::Es, on, 3, &["Altavoces"]),
            "3 guardados en Altavoces"
        );
        assert_eq!(
            count_in(Lang::Tr, on, 3, &["Hoparlör"]),
            "Hoparlör: 3 kayıtlı"
        );

        let live = (Key::LiveLevelsSavedOnOne, Key::LiveLevelsSavedOnMany);
        assert_eq!(
            count_in(Lang::Fr, live, 1, &["1", "Enceintes"]),
            "1 sur 1 enregistré sur Enceintes"
        );
        assert_eq!(
            count_in(Lang::Es, live, 1, &["2", "Altavoces"]),
            "1 de 2 guardado en Altavoces"
        );
        assert_eq!(
            count_in(Lang::En, live, 2, &["4", "Speakers"]),
            "2 of 4 saved on Speakers"
        );

        let new = (Key::ImportColumnNewOne, Key::ImportColumnNewMany);
        let replaced = (Key::ImportColumnReplacedOne, Key::ImportColumnReplacedMany);
        assert_eq!(tr(Lang::Fr, pick(Lang::Fr, new, 1)), "nouvelle");
        assert_eq!(tr(Lang::Fr, pick(Lang::Fr, replaced, 0)), "remplacée");
        assert_eq!(tr(Lang::Es, pick(Lang::Es, new, 1)), "nueva");
        assert_eq!(tr(Lang::Es, pick(Lang::Es, replaced, 0)), "reemplazadas");
        assert_eq!(tr(Lang::Es, pick(Lang::Es, new, 6)), "nuevas");
    }

    /// A template that opens on a number followed by a word ("{0} saved")
    /// counts something, and so comes as a pair of keys picked by the
    /// count, never one key filled with `fmt`. The few that open on a name
    /// instead, or count only what is always several, are listed with why.
    #[test]
    fn counted_words_come_in_pairs() {
        const NOT_COUNTS: &[(Key, &str)] = &[
            (Key::NamedTheme, "{0} is a theme's name"),
            (Key::NamedAccent, "{0} is an accent's name"),
            (Key::AppVolume, "{0} is an application's name"),
            (Key::AppMicLevel, "{0} is an application's name"),
            (Key::PriorityFollowingDefault, "{0} is a device's name"),
            (Key::PriorityManual, "{0} is a device's name"),
            (Key::NamedFileTooLarge, "{0} is a file name"),
            (Key::ProtectedFile, "{0} is a file name"),
            (Key::CouldNotSave, "{0} is a file name"),
            (Key::CouldNotRead, "{0} is a file name"),
            (
                Key::ShortcutSummaryCount,
                "shown only for two shortcuts or more",
            ),
            (
                Key::CleanupDays,
                "every step but a year is seven days or more",
            ),
            (
                Key::StoredSummary,
                "{0} and {1} are counted phrases already",
            ),
        ];
        let name = |key: Key| format!("{key:?}");
        let mut found = Vec::new();
        for &key in ALL_KEYS {
            let english = tr(Lang::En, key);
            let opens_on_count = english
                .strip_prefix("{0} ")
                .and_then(|rest| rest.chars().next())
                .is_some_and(|c| c.is_ascii_lowercase());
            let paired = name(key).ends_with("One") || name(key).ends_with("Many");
            if opens_on_count && !paired && !NOT_COUNTS.iter().any(|(k, _)| *k == key) {
                found.push(name(key));
            }
        }
        assert!(found.is_empty(), "counted without a plural pair: {found:?}");

        // Every singular has its plural, with the same placeholders.
        for &key in ALL_KEYS {
            let Some(stem) = name(key).strip_suffix("One").map(str::to_owned) else {
                continue;
            };
            let many = ALL_KEYS
                .iter()
                .find(|other| name(**other) == format!("{stem}Many"))
                .unwrap_or_else(|| panic!("{stem}One has no {stem}Many"));
            for lang in Lang::ALL {
                assert_eq!(
                    placeholders(tr(lang, key)),
                    placeholders(tr(lang, *many)),
                    "{lang:?} {stem}"
                );
            }
        }
    }

    #[test]
    fn counts_pick_the_noun_each_language_wants() {
        let entries = (Key::EntriesToRemoveOne, Key::EntriesToRemoveMany);
        assert_eq!(count(Lang::En, entries, 1), "1 entry to remove");
        assert_eq!(count(Lang::En, entries, 0), "0 entries to remove");
        assert_eq!(count(Lang::En, entries, 3), "3 entries to remove");
        assert_eq!(count(Lang::Fr, entries, 0), "0 entrée à supprimer");
        assert_eq!(count(Lang::Fr, entries, 2), "2 entrées à supprimer");
        assert_eq!(count(Lang::Tr, entries, 5), "5 kayıt silinecek");
        let summary = fmt(
            Lang::Tr,
            Key::StoredSummary,
            &[
                &count(Lang::Tr, (Key::StoredLevelsOne, Key::StoredLevelsMany), 5),
                &count(Lang::Tr, (Key::StoredDevicesOne, Key::StoredDevicesMany), 2),
            ],
        );
        assert_eq!(summary, "2 cihazda 5 kayıtlı ses düzeyi.");
    }

    #[test]
    fn percentages_follow_each_language() {
        assert_eq!(percent(Lang::En, 0.64), "64%");
        assert_eq!(percent(Lang::Tr, 0.64), "%64");
        assert_eq!(percent(Lang::De, 0.64), "64\u{a0}%");
    }

    #[test]
    fn native_names_are_written_in_their_own_language() {
        let names: Vec<_> = Lang::ALL.iter().map(|lang| lang.native_name()).collect();
        assert_eq!(
            names,
            ["English", "Türkçe", "Deutsch", "Français", "Español"]
        );
    }
}
