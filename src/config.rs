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
    /// Raccourci activer/couper le micro (vide = aucun).
    pub mic_hotkey: String,
    /// Raccourci démarrer/arrêter un enregistrement continu (session complète, vide = aucun).
    pub record_hotkey: String,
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
    pub upload_url: String,
    /// Userhash Catbox optionnel (pour rattacher les uploads à un compte Catbox).
    pub upload_userhash: String,
    /// OAuth 2.0 Desktop Client ID (Google Cloud Console) pour l'upload YouTube.
    pub youtube_client_id: String,
    /// OAuth 2.0 Desktop Client Secret pour l'upload YouTube.
    pub youtube_client_secret: String,
    /// Refresh token OAuth 2.0 obtenu après connexion Google.
    pub youtube_refresh_token: String,
    /// Visibilité par défaut sur YouTube : "unlisted", "private", ou "public".
    pub youtube_privacy: String,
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
            mic_hotkey: String::new(),
            record_hotkey: String::new(),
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
            monitor: String::new(),
            audio_output_device: String::new(),
            mic_device: String::new(),
            game_audio_only: false,
            extra_audio_apps: Vec::new(),
            auto_record_games: false,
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
# fps: 30, 60 or 120 | buffer_seconds: 5-300 | audio_bitrate_kbps: 96, 128, 160 or 192\n\n";

impl Config {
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

    pub fn save(&self, path: &Path) -> Result<()> {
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
        self.system_volume = self.system_volume.min(300);
        self.mic_volume = self.mic_volume.min(300);
        if self.output_dir.as_os_str().is_empty() {
            self.output_dir = crate::paths::default_output_dir();
        }
        self
    }
}

/// Compare deux raccourcis sans tenir compte de la casse ni des espaces
/// (« alt + f10 » = « Alt+F10 »).
fn same_hotkey(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
    norm(a) == norm(b)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
