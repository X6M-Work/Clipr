//! Configuration TOML : %APPDATA%\Clipr\config.toml (créée avec les valeurs
//! par défaut au premier lancement).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264 (most compatible)",
            Self::Hevc => "HEVC / H.265 (smaller files)",
            Self::Av1 => "AV1 (smallest files)",
        }
    }

    pub fn short_name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum UploadProvider {
    /// Temporaire, sans compte, jusqu'à 1 Go (litterbox.catbox.moe).
    #[default]
    Litterbox,
    /// Permanent, sans compte, jusqu'à 200 Mo (catbox.moe).
    Catbox,
    /// Envoi direct sur un Webhook Discord (compresse automatiquement sous 10 Mo si besoin).
    Discord,
    /// Upload direct vers YouTube (OAuth 2.0 + Resumable Upload API v3).
    Youtube,
    /// Endpoint HTTP POST multipart personnalisé renvoyant l'URL.
    Custom,
}

impl UploadProvider {
    pub fn label(self) -> &'static str {
        match self {
            Self::Litterbox => "Litterbox (temporary, no account)",
            Self::Catbox => "Catbox (permanent, no account)",
            Self::Discord => "Discord Webhook (auto < 10 MB)",
            Self::Youtube => "YouTube (direct video upload)",
            Self::Custom => "Custom HTTP POST endpoint",
        }
    }

    pub fn short_name(self) -> &'static str {
        match self {
            Self::Litterbox => "Litterbox",
            Self::Catbox => "Catbox",
            Self::Discord => "Discord",
            Self::Youtube => "YouTube",
            Self::Custom => "Custom",
        }
    }
}

/// Format des captures d'écran.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ScreenshotFormat {
    /// Sans perte (scène de jeu en 4K : souvent 5 à 15 Mo).
    #[default]
    Png,
    /// JPEG qualité 92 : bien plus léger pour une scène de jeu, mais pas pour
    /// un bureau ou du texte (aplats que le PNG compresse mieux).
    Jpg,
}

impl ScreenshotFormat {
    pub fn ext(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpg => "jpg",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Durée gardée en mémoire, en secondes (5-300).
    pub buffer_seconds: u32,
    /// Images par seconde : 30 ou 60.
    pub fps: u32,
    /// Hauteur de la vidéo encodée (ex. 1080, 720) ; 0 = résolution de l'écran.
    /// La mise à l'échelle est faite par le GPU pendant la conversion NV12.
    pub output_height: u32,
    /// Débit vidéo moyen en kbit/s (le plafond est 1,5×).
    pub video_bitrate_kbps: u32,
    /// Raccourci global, ex. "Alt+F10", "Ctrl+Shift+S".
    pub hotkey: String,
    /// Raccourci de capture d'écran PNG (vide = désactivé).
    pub screenshot_hotkey: String,
    /// Format des captures : `png` (sans perte) ou `jpg` (bien plus léger).
    pub screenshot_format: ScreenshotFormat,
    /// Copier chaque capture dans le presse-papiers (Ctrl+V dans Discord…).
    pub copy_screenshots: bool,
    /// Raccourci activer/couper le micro (vide = aucun).
    pub mic_hotkey: String,
    /// Raccourci démarrer/arrêter un enregistrement continu (session complète, vide = aucun).
    pub record_hotkey: String,
    /// Raccourci « repère » : chapitre dans la session en cours, sans clip (vide = aucun).
    pub bookmark_hotkey: String,
    /// Raccourci « clip court » : seulement les `short_clip_seconds` dernières
    /// secondes du replay (vide = aucun).
    pub short_clip_hotkey: String,
    /// Raccourci pause / reprise de l'enregistrement (vide = aucun).
    pub pause_hotkey: String,
    /// Durée d'un clip court, en secondes (5-300, au plus la durée du replay).
    pub short_clip_seconds: u32,
    /// Post-roll : secondes encore enregistrées après l'appui avant d'écrire
    /// le clip (0-30, 0 = clip immédiat).
    pub clip_after_seconds: u32,
    /// Continuer à remplir le replay en RAM pendant un enregistrement de
    /// session complète (faux : la session n'écrit que sur disque).
    pub replay_during_session: bool,
    /// Replay sur disque (dossier temporaire) au lieu de la RAM : quelques
    /// centaines de Ko de RAM au lieu de dizaines de Mo, mais écritures
    /// continues au débit d'enregistrement.
    pub replay_on_disk: bool,
    /// Dossier de sortie des clips.
    pub output_dir: PathBuf,
    /// Capturer le son du système (loopback).
    pub system_audio: bool,
    /// Mixer le micro par défaut dans la piste audio.
    pub microphone: bool,
    /// Débit AAC en kbit/s (96, 128, 160 ou 192).
    pub audio_bitrate_kbps: u32,
    /// Volume du son système dans les clips, en % (0-300).
    pub system_volume: u32,
    /// Volume du micro dans les clips, en % (0-300).
    pub mic_volume: u32,
    /// Porte de bruit sur le micro (coupe clavier et souffle entre les phrases).
    pub mic_noise_gate: bool,
    /// Ajoute une 2e piste audio « micro seul » aux clips (montage).
    pub separate_mic_track: bool,
    /// Bip système quand un clip est enregistré.
    pub sound_on_save: bool,
    /// Préfixer le nom des clips par le jeu au premier plan (sinon « Clipr »).
    pub name_by_game: bool,
    /// Taille max du dossier de clips en Go (0 = illimité) : au-delà, les plus
    /// anciens clips Clipr partent à la Corbeille.
    pub max_storage_gb: u32,
    /// Âge max des clips en jours (0 = illimité) : au-delà, les clips Clipr
    /// (hors favoris) partent à la Corbeille.
    pub max_age_days: u32,
    /// Écran capturé (nom de périphérique Windows, ex. `\\.\DISPLAY2`) ;
    /// vide = écran principal.
    pub monitor: String,
    /// Périphérique de sortie audio (ID WASAPI, vide = périphérique par défaut).
    pub audio_output_device: String,
    /// Périphérique microphone (ID WASAPI, vide = périphérique par défaut).
    pub mic_device: String,
    /// Capturer uniquement l'audio du jeu au premier plan (Windows 11 Process Loopback).
    pub game_audio_only: bool,
    /// Applications supplémentaires à inclure en mode « audio du jeu uniquement »
    /// (ex. `["Discord", "TeamSpeak"]`), chacune via Windows 11 Process Loopback.
    pub extra_audio_apps: Vec<String>,
    /// Démarrer/mettre en pause le replay automatiquement quand un jeu tourne.
    pub auto_record_games: bool,
    /// Exécutables toujours reconnus comme jeux, même en fenêtre (ex. `["Minecraft"]`).
    pub always_games: Vec<String>,
    /// Exécutables jamais reconnus comme jeux, même en plein écran (ex. `["PotPlayerMini64"]`).
    pub never_games: Vec<String>,
    /// Démarrer une session complète quand un jeu se lance, l'arrêter (et
    /// l'enregistrer) quand son processus se termine.
    pub auto_session_games: bool,
    /// Mettre le replay en pause pendant que Windows est verrouillé (jamais
    /// pendant un enregistrement complet, qui continue).
    pub pause_when_locked: bool,
    /// Ranger chaque enregistrement dans un sous-dossier au nom du jeu.
    pub folder_per_game: bool,
    /// Capturer uniquement la fenêtre du jeu (masque le bureau et les Alt-Tab).
    pub game_window_capture: bool,
    /// Afficher une notification discrète en surimpression (clip/capture/micro).
    pub overlay_notifications: bool,
    /// Touche Push-to-Talk pour le micro (vide = micro ouvert en continu).
    pub mic_ptt_key: String,
    /// Codec vidéo matériel (h264, hevc, av1).
    pub video_codec: VideoCodec,
    /// Service d'upload par lien (Litterbox, Catbox, Discord Webhook, Custom).
    pub upload_provider: UploadProvider,
    /// Durée de conservation Litterbox ("1h", "12h", "24h", "72h").
    pub upload_expiry: String,
    /// URL cible pour Discord Webhook ou endpoint HTTP personnalisé.
    #[serde(with = "secret")]
    pub upload_url: String,
    /// Userhash Catbox optionnel (pour rattacher les uploads à un compte Catbox).
    #[serde(with = "secret")]
    pub upload_userhash: String,
    /// OAuth 2.0 Desktop Client ID (Google Cloud Console) pour l'upload YouTube.
    pub youtube_client_id: String,
    /// OAuth 2.0 Desktop Client Secret pour l'upload YouTube.
    #[serde(with = "secret")]
    pub youtube_client_secret: String,
    /// Refresh token OAuth 2.0 obtenu après connexion Google. Chiffré dans le
    /// fichier avec DPAPI (préfixe `dpapi:`) ; une valeur en clair (anciennes
    /// configs) reste lue et sera chiffrée au prochain enregistrement.
    #[serde(with = "secret")]
    pub youtube_refresh_token: String,
    /// Visibilité par défaut sur YouTube : "unlisted", "private", ou "public".
    pub youtube_privacy: String,
}

/// Sérialisation d'un secret chiffré par DPAPI, en hexadécimal.
mod secret {
    use serde::{Deserialize, Deserializer, Serializer};

    const PREFIX: &str = "dpapi:";

    pub fn encode(plain: &str) -> String {
        if plain.is_empty() {
            return String::new();
        }
        match crate::sys::dpapi::protect(plain.as_bytes()) {
            Ok(b) => PREFIX.to_owned() + &b.iter().map(|x| format!("{x:02x}")).collect::<String>(),
            Err(e) => {
                tracing::warn!("chiffrement du secret impossible, écrit en clair : {e:#}");
                plain.to_owned()
            }
        }
    }

    pub fn decode(stored: &str) -> String {
        let Some(hex) = stored.strip_prefix(PREFIX) else { return stored.to_owned() };
        let bytes: Option<Vec<u8>> = (0..hex.len())
            .step_by(2)
            .map(|i| hex.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok()))
            .collect();
        match bytes.map(|b| crate::sys::dpapi::unprotect(&b)) {
            Some(Ok(p)) => String::from_utf8(p).unwrap_or_default(),
            // Autre compte/machine ou valeur abîmée : il faudra se reconnecter.
            _ => {
                tracing::warn!("secret illisible (autre compte Windows ?) : reconnexion nécessaire");
                String::new()
            }
        }
    }

    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&encode(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        Ok(decode(&String::deserialize(d)?))
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            buffer_seconds: 30,
            fps: 60,
            output_height: 0,
            video_bitrate_kbps: 12_000,
            hotkey: "Alt+F10".into(),
            screenshot_hotkey: "Alt+F11".into(),
            screenshot_format: ScreenshotFormat::Png,
            copy_screenshots: false,
            mic_hotkey: String::new(),
            record_hotkey: String::new(),
            bookmark_hotkey: String::new(),
            short_clip_hotkey: String::new(),
            pause_hotkey: String::new(),
            short_clip_seconds: 15,
            clip_after_seconds: 0,
            replay_during_session: true,
            replay_on_disk: false,
            output_dir: crate::paths::default_output_dir(),
            system_audio: true,
            microphone: false,
            audio_bitrate_kbps: 160,
            system_volume: 100,
            mic_volume: 100,
            mic_noise_gate: false,
            separate_mic_track: false,
            sound_on_save: true,
            name_by_game: false,
            max_storage_gb: 0,
            max_age_days: 0,
            monitor: String::new(),
            audio_output_device: String::new(),
            mic_device: String::new(),
            game_audio_only: false,
            extra_audio_apps: Vec::new(),
            auto_record_games: false,
            always_games: Vec::new(),
            never_games: Vec::new(),
            auto_session_games: false,
            pause_when_locked: false,
            folder_per_game: false,
            game_window_capture: false,
            overlay_notifications: true,
            mic_ptt_key: String::new(),
            video_codec: VideoCodec::H264,
            upload_provider: UploadProvider::Litterbox,
            upload_expiry: "24h".into(),
            upload_url: String::new(),
            upload_userhash: String::new(),
            youtube_client_id: String::new(),
            youtube_client_secret: String::new(),
            youtube_refresh_token: String::new(),
            youtube_privacy: "unlisted".into(),
        }
    }
}

const HEADER: &str = "# Clipr configuration — edit then restart Clipr (or use \"Reload config\").\n\
# fps: 30, 60 or 120 | buffer_seconds: 5-300 | audio_bitrate_kbps: 96, 128, 160 or 192\n\
# Upload secrets are stored encrypted for your Windows account (\"dpapi:…\"); type a plain value to replace one.\n\n";

/// Noms d'exécutables d'une liste de `config.toml` : espaces et `.exe`
/// retirés, entrées vides et doublons (casse ignorée) supprimés.
fn clean_app_names(list: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in list {
        let n = name.trim();
        let n = match n.len().checked_sub(4).and_then(|i| Some((n.get(..i)?, n.get(i..)?))) {
            Some((stem, ext)) if ext.eq_ignore_ascii_case(".exe") => stem,
            _ => n,
        };
        let n = n.trim();
        if !n.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(n)) {
            out.push(n.to_string());
        }
    }
    out
}

impl Config {
    /// « Réinitialiser » des paramètres : tout revient par défaut sauf le
    /// dossier des clips (la bibliothèque ne doit pas sembler vide) et les
    /// comptes d'envoi (webhook, Catbox, YouTube), longs à retrouver.
    pub fn defaults_keeping_accounts(&self) -> Config {
        Config {
            output_dir: self.output_dir.clone(),
            upload_url: self.upload_url.clone(),
            upload_userhash: self.upload_userhash.clone(),
            youtube_client_id: self.youtube_client_id.clone(),
            youtube_client_secret: self.youtube_client_secret.clone(),
            youtube_refresh_token: self.youtube_refresh_token.clone(),
            ..Config::default()
        }
    }

    pub fn path(app_dir: &Path) -> PathBuf {
        app_dir.join("config.toml")
    }

    /// Charge la config ; la crée si absente. Une config invalide est signalée
    /// et remplacée par les valeurs par défaut (sans écraser le fichier).
    pub fn load(app_dir: &Path) -> Config {
        let path = Self::path(app_dir);
        let cfg = match std::fs::read_to_string(&path) {
            Ok(s) => match toml::from_str::<Config>(&s) {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!("config invalide ({}) : {e} — valeurs par défaut utilisées", path.display());
                    Config::default()
                }
            },
            Err(_) => {
                let c = Config::default();
                if let Err(e) = c.save(&path) {
                    tracing::warn!("impossible d'écrire la config par défaut : {e:#}");
                }
                c
            }
        };
        let mut cfg = cfg.sanitized();
        // Scripts de mesure (tools/*.ps1) : les clips de test ne vont pas
        // dans la galerie. Jamais écrit dans le fichier de config.
        if let Some(d) = std::env::var_os("CLIPR_OUTPUT_DIR") {
            cfg.output_dir = d.into();
        }
        cfg
    }

    /// Copie sans secrets, pour le journal : `clipr.log` ne doit jamais
    /// contenir de jeton, de webhook ni de userhash (déchiffrés en mémoire).
    pub fn redacted(&self) -> Config {
        let hide = |s: &str| if s.is_empty() { String::new() } else { "<hidden>".into() };
        Config {
            upload_url: hide(&self.upload_url),
            upload_userhash: hide(&self.upload_userhash),
            youtube_client_secret: hide(&self.youtube_client_secret),
            youtube_refresh_token: hide(&self.youtube_refresh_token),
            ..self.clone()
        }
    }

    /// Erreur de syntaxe de `config.toml` (valeurs par défaut utilisées à la
    /// place), sur une ligne ; `None` si le fichier est valide ou absent.
    pub fn check(app_dir: &Path) -> Option<String> {
        let text = std::fs::read_to_string(Self::path(app_dir)).ok()?;
        let e = toml::from_str::<Config>(&text).err()?;
        Some(e.to_string().split_whitespace().collect::<Vec<_>>().join(" "))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        // Fichier existant illisible (édition à la main ratée) : gardé à côté
        // plutôt qu'écrasé par les valeurs par défaut.
        if let Ok(old) = std::fs::read_to_string(path) {
            if toml::from_str::<Config>(&old).is_err() {
                let bak = path.with_extension("invalid.toml");
                if std::fs::write(&bak, old).is_ok() {
                    tracing::warn!(path = %bak.display(), "config invalide sauvegardée avant remplacement");
                }
            }
        }
        let body = toml::to_string_pretty(self).context("sérialisation TOML")?;
        std::fs::write(path, format!("{HEADER}{body}")).with_context(|| format!("écriture de {}", path.display()))
    }

    fn sanitized(mut self) -> Self {
        self.buffer_seconds = self.buffer_seconds.clamp(5, 300);
        self.fps = if self.fps <= 30 {
            30
        } else if self.fps <= 60 {
            60
        } else {
            120
        };
        self.video_bitrate_kbps = self.video_bitrate_kbps.clamp(1_000, 50_000);
        if self.output_height != 0 {
            self.output_height = self.output_height.clamp(240, 2160);
        }
        self.audio_bitrate_kbps = match self.audio_bitrate_kbps {
            0..=111 => 96,
            112..=143 => 128,
            144..=175 => 160,
            _ => 192,
        };
        self.max_storage_gb = self.max_storage_gb.min(100_000);
        self.max_age_days = self.max_age_days.min(3650);
        for list in [&mut self.extra_audio_apps, &mut self.always_games, &mut self.never_games] {
            *list = clean_app_names(list);
        }
        // Même combinaison que le clip : la seconde ne pourrait pas être
        // enregistrée (et serait signalée à tort comme prise par une autre appli).
        if !self.screenshot_hotkey.is_empty() && same_hotkey(&self.screenshot_hotkey, &self.hotkey) {
            tracing::warn!(hotkey = %self.hotkey, "raccourci de capture identique à celui du clip : capture désactivée");
            self.screenshot_hotkey.clear();
        }
        if !self.mic_hotkey.is_empty()
            && (same_hotkey(&self.mic_hotkey, &self.hotkey) || same_hotkey(&self.mic_hotkey, &self.screenshot_hotkey))
        {
            tracing::warn!(hotkey = %self.mic_hotkey, "raccourci du micro déjà utilisé : désactivé");
            self.mic_hotkey.clear();
        }
        if !self.record_hotkey.is_empty()
            && (same_hotkey(&self.record_hotkey, &self.hotkey)
                || same_hotkey(&self.record_hotkey, &self.screenshot_hotkey)
                || same_hotkey(&self.record_hotkey, &self.mic_hotkey))
        {
            tracing::warn!(hotkey = %self.record_hotkey, "raccourci d'enregistrement continu déjà utilisé : désactivé");
            self.record_hotkey.clear();
        }
        if !self.bookmark_hotkey.is_empty()
            && [&self.hotkey, &self.screenshot_hotkey, &self.mic_hotkey, &self.record_hotkey]
                .iter()
                .any(|k| same_hotkey(&self.bookmark_hotkey, k))
        {
            tracing::warn!(hotkey = %self.bookmark_hotkey, "raccourci de repère déjà utilisé : désactivé");
            self.bookmark_hotkey.clear();
        }
        if !self.short_clip_hotkey.is_empty()
            && [&self.hotkey, &self.screenshot_hotkey, &self.mic_hotkey, &self.record_hotkey, &self.bookmark_hotkey]
                .iter()
                .any(|k| same_hotkey(&self.short_clip_hotkey, k))
        {
            tracing::warn!(hotkey = %self.short_clip_hotkey, "raccourci de clip court déjà utilisé : désactivé");
            self.short_clip_hotkey.clear();
        }
        if !self.pause_hotkey.is_empty()
            && [
                &self.hotkey,
                &self.screenshot_hotkey,
                &self.mic_hotkey,
                &self.record_hotkey,
                &self.bookmark_hotkey,
                &self.short_clip_hotkey,
            ]
            .iter()
            .any(|k| same_hotkey(&self.pause_hotkey, k))
        {
            tracing::warn!(hotkey = %self.pause_hotkey, "raccourci de pause déjà utilisé : désactivé");
            self.pause_hotkey.clear();
        }
        self.short_clip_seconds = self.short_clip_seconds.clamp(5, 300);
        self.clip_after_seconds = self.clip_after_seconds.min(30);
        self.system_volume = self.system_volume.min(300);
        self.mic_volume = self.mic_volume.min(300);
        if self.output_dir.as_os_str().is_empty() {
            self.output_dir = crate::paths::default_output_dir();
        }
        self
    }
}

/// Compare deux raccourcis : d'abord via le `HotKey` parsé (détecte
/// `Ctrl+Shift+S` == `Ctrl+Shift+KeyS`, `Ctrl+Alt+F10` == `Alt+Ctrl+F10`, etc.),
/// avec repli textuel sans casse ni espaces.
pub(crate) fn same_hotkey(a: &str, b: &str) -> bool {
    if let (Ok(ha), Ok(hb)) = (a.parse::<global_hotkey::hotkey::HotKey>(), b.parse::<global_hotkey::hotkey::HotKey>()) {
        return ha == hb;
    }
    let norm = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
    norm(a) == norm(b)
}

#[cfg(test)]
mod tests {
    #[test]
    fn reset_keeps_folder_and_accounts() {
        let mut c = super::Config {
            fps: 120,
            microphone: true,
            output_dir: "D:\\Clips".into(),
            upload_url: "https://discord.com/api/webhooks/1/x".into(),
            youtube_refresh_token: "tok".into(),
            ..Default::default()
        };
        c = c.defaults_keeping_accounts();
        let d = super::Config::default();
        assert_eq!((c.fps, c.microphone), (d.fps, d.microphone));
        assert_eq!(c.output_dir, std::path::PathBuf::from("D:\\Clips"));
        assert_eq!(c.upload_url, "https://discord.com/api/webhooks/1/x");
        assert_eq!(c.youtube_refresh_token, "tok");
    }

    use super::*;

    #[test]
    fn invalid_config_is_reported_and_kept() {
        let dir = std::env::temp_dir().join(format!("clipr-cfgchk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = Config::path(&dir);
        assert!(Config::check(&dir).is_none(), "absent : rien à signaler");
        std::fs::write(&path, "fps = \"soixante\"\n").unwrap();
        let err = Config::check(&dir).expect("erreur signalée");
        assert!(err.contains("fps") && !err.contains('\n'), "{err}");
        Config::default().save(&path).unwrap();
        assert!(Config::check(&dir).is_none());
        let bak = std::fs::read_to_string(path.with_extension("invalid.toml")).unwrap();
        assert!(bak.contains("soixante"), "ancienne version gardée");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_copy_hides_secrets() {
        let c = Config {
            upload_url: "https://discord.com/api/webhooks/1/abc".into(),
            youtube_refresh_token: "1//tok".into(),
            youtube_client_secret: "GOCSPX-x".into(),
            upload_userhash: "hash123".into(),
            ..Config::default()
        };
        let text = format!("{:?}", c.redacted());
        for secret in ["webhooks", "1//tok", "GOCSPX", "hash123"] {
            assert!(!text.contains(secret), "{secret} dans le journal");
        }
        assert!(format!("{:?}", Config::default().redacted()).contains("youtube_refresh_token: \"\""));
    }

    #[test]
    fn refresh_token_is_encrypted_at_rest() {
        let c = Config { youtube_refresh_token: "1//tok-en".into(), ..Config::default() };
        let text = toml::to_string_pretty(&c).unwrap();
        assert!(!text.contains("1//tok-en"), "jeton en clair dans le fichier");
        assert!(text.contains("youtube_refresh_token = \"dpapi:"));
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.youtube_refresh_token, "1//tok-en");
        // Anciennes configs en clair : relues telles quelles.
        let legacy: Config = toml::from_str("youtube_refresh_token = \"plain\"").unwrap();
        assert_eq!(legacy.youtube_refresh_token, "plain");
        // Valeur illisible : vidée (reconnexion), sans rendre la config invalide.
        let bad: Config = toml::from_str("youtube_refresh_token = \"dpapi:zz01\"").unwrap();
        assert!(bad.youtube_refresh_token.is_empty());
        // Webhook Discord, userhash et secret client : chiffrés aussi.
        let c = Config {
            upload_url: "https://discord.com/api/webhooks/1/abc".into(),
            upload_userhash: "hash123".into(),
            youtube_client_secret: "GOCSPX-x".into(),
            ..Config::default()
        };
        let text = toml::to_string_pretty(&c).unwrap();
        assert!(!text.contains("webhooks") && !text.contains("hash123") && !text.contains("GOCSPX"));
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!((back.upload_url, back.upload_userhash, back.youtube_client_secret),
            (c.upload_url, c.upload_userhash, c.youtube_client_secret));
        // Vide reste vide.
        assert!(toml::to_string_pretty(&Config::default()).unwrap().contains("youtube_refresh_token = \"\""));
    }

    #[test]
    fn roundtrip_and_partial() {
        let c = Config::default();
        let s = toml::to_string_pretty(&c).unwrap();
        assert_eq!(toml::from_str::<Config>(&s).unwrap(), c);
        let p: Config = toml::from_str("fps = 30\nmicrophone = true\n").unwrap();
        assert_eq!(p.fps, 30);
        assert!(p.microphone);
        assert_eq!(p.buffer_seconds, 30);
    }

    #[test]
    fn app_lists_are_cleaned() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let c = Config {
            always_games: v(&[" Minecraft.EXE ", "minecraft", "", "  ", "javaw.exe", "日本", "日本語.exe", ".exe"]),
            never_games: v(&["vlc", "VLC.exe"]),
            extra_audio_apps: v(&["Discord.exe"]),
            ..Config::default()
        }
        .sanitized();
        assert_eq!(c.always_games, ["Minecraft", "javaw", "日本", "日本語"]);
        assert_eq!(c.never_games, ["vlc"]);
        assert_eq!(c.extra_audio_apps, ["Discord"]);
    }

    #[test]
    fn sanitizes() {
        let c = Config { fps: 45, buffer_seconds: 1, audio_bitrate_kbps: 150, ..Config::default() }.sanitized();
        assert_eq!((c.fps, c.buffer_seconds, c.audio_bitrate_kbps), (60, 5, 160));
    }

    #[test]
    fn same_hotkeys_disable_screenshot() {
        let c = Config { hotkey: "Alt+F10".into(), screenshot_hotkey: "alt + f10".into(), ..Config::default() }.sanitized();
        assert!(c.screenshot_hotkey.is_empty());
        let c = Config::default().sanitized();
        assert_eq!(c.screenshot_hotkey, "Alt+F11");
        let c = Config { mic_hotkey: "Alt+F11".into(), ..Config::default() }.sanitized();
        assert!(c.mic_hotkey.is_empty(), "micro sur le raccourci de capture : désactivé");
        let c = Config { mic_hotkey: "Ctrl+Alt+M".into(), ..Config::default() }.sanitized();
        assert_eq!(c.mic_hotkey, "Ctrl+Alt+M");
        let c = Config { bookmark_hotkey: "Alt+F10".into(), ..Config::default() }.sanitized();
        assert!(c.bookmark_hotkey.is_empty(), "repère sur le raccourci de clip : désactivé");
        let c = Config { bookmark_hotkey: "Alt+F12".into(), ..Config::default() }.sanitized();
        assert_eq!(c.bookmark_hotkey, "Alt+F12");
        let c = Config { short_clip_hotkey: "Alt+F12".into(), bookmark_hotkey: "Alt+F12".into(), ..Config::default() }.sanitized();
        assert!(c.short_clip_hotkey.is_empty(), "clip court sur le raccourci de repère : désactivé");
        let c = Config { short_clip_hotkey: "Alt+F9".into(), short_clip_seconds: 1, ..Config::default() }.sanitized();
        assert_eq!((c.short_clip_hotkey.as_str(), c.short_clip_seconds), ("Alt+F9", 5));
        let c = Config { pause_hotkey: "Alt+F10".into(), ..Config::default() }.sanitized();
        assert!(c.pause_hotkey.is_empty(), "pause sur le raccourci de clip : désactivé");
        let c = Config { pause_hotkey: "Ctrl+Alt+P".into(), ..Config::default() }.sanitized();
        assert_eq!(c.pause_hotkey, "Ctrl+Alt+P");
        // Combinaisons équivalentes (ordre des modificateurs, KeyS vs S).
        let c = Config { hotkey: "Ctrl+Shift+S".into(), screenshot_hotkey: "Ctrl+Shift+KeyS".into(), ..Config::default() }.sanitized();
        assert!(c.screenshot_hotkey.is_empty());
        let c = Config { hotkey: "Ctrl+Alt+F10".into(), screenshot_hotkey: "Alt+Ctrl+F10".into(), ..Config::default() }.sanitized();
        assert!(c.screenshot_hotkey.is_empty());
    }
}
