//! Bibliothèque de clips : liste des MP4 du dossier de sortie, métadonnées et
//! miniatures (générées par un thread de fond, mises en cache sur disque).

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;

pub const THUMB_W: u32 = 320;
pub const THUMB_H: u32 = 180;

pub struct Clip {
    pub path: PathBuf,
    pub name: String,
    /// Texte de recherche, calculé une fois au scan : nom et jeu en
    /// minuscules, `_` remplacés par des espaces (voir `search_text`).
    pub name_lower: String,
    /// Date locale (année, mois, jour) pour le regroupement par jour.
    pub day: super::style::Day,
    pub size: u64,
    pub modified: SystemTime,
    pub duration: Option<f64>,
    /// Chapitres (clips sauvegardés pendant une session), hors « Start ».
    pub chapters: u16,
    pub thumb: Option<egui::TextureHandle>,
    pub thumb_failed: bool,
    /// Favori (★) : protégé du nettoyage automatique.
    pub favorite: bool,
    /// Position de reprise (long clip à moitié vu), barre sous la miniature.
    pub resume: Option<f64>,
    /// Capture d'écran (PNG) plutôt que clip vidéo.
    pub is_image: bool,
    /// Jeu (filtres et pastille) : préfixe du nom horodaté, sinon dossier de
    /// jeu ; `None` pour un clip renommé à la racine.
    pub game: Option<String>,
    requested: bool,
    /// Dernier affichage à l'écran : seules les miniatures visibles sont
    /// chargées, les autres sont libérées (galeries de centaines de clips).
    seen: Option<Instant>,
}

/// Délai après lequel la miniature d'un clip sorti de l'écran est libérée
/// (elle revient du cache disque en quelques ms).
const THUMB_EVICT: Duration = Duration::from_secs(20);
/// Plafond de miniatures chargées (320×180 RGBA ≈ 230 Ko de texture, mais
/// ~460 Ko de mémoire du processus avec les copies du pilote OpenGL) : au-delà,
/// les moins récemment vues sont libérées même avant `THUMB_EVICT`. Assez
/// pour une galerie compacte en plein écran, et ~30 Mo au pire.
const MAX_THUMBS: usize = 64;
/// Une demande pas encore servie est annulée si la carte sort de l'écran
/// plus longtemps que ce délai (défilement rapide d'une grande galerie).
const STALE_REQUEST: Duration = Duration::from_secs(2);

/// Clips dont la miniature est encore attendue ; le worker saute les autres.
type Wanted = std::sync::Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>>;

struct ThumbResult {
    path: PathBuf,
    modified: SystemTime,
    data: Option<Thumb>,
}

/// Miniature en cache : durée, nombre de chapitres, pixels RGBA.
type Thumb = (f64, u16, Vec<u8>);

pub struct Library {
    pub dir: PathBuf,
    pub clips: Vec<Clip>,
    last_scan: Option<Instant>,
    /// Notifications de changement du dossier : évite de le relire à vide.
    watch: Option<crate::sys::dirwatch::DirWatch>,
    /// Le cache disque a été nettoyé pendant cette session.
    pruned: bool,
    cache_dir: PathBuf,
    jobs: Sender<(PathBuf, SystemTime, u64)>,
    results: Receiver<ThumbResult>,
    wanted: Wanted,
}

impl Library {
    pub fn new(dir: PathBuf) -> Self {
        Self::with_cache(dir, crate::paths::thumb_cache_dir())
    }

    /// Bibliothèque avec un dossier de cache donné (tests : dossier temporaire).
    pub fn with_cache(dir: PathBuf, cache_dir: PathBuf) -> Self {
        let (jobs, job_rx) = channel::<(PathBuf, SystemTime, u64)>();
        let (res_tx, results) = channel();
        let wanted = Wanted::default();
        let _ = std::thread::Builder::new().name("clipr-thumbs".into()).spawn({
            let (cache_dir, wanted) = (cache_dir.clone(), wanted.clone());
            move || thumb_worker(job_rx, res_tx, cache_dir, wanted)
        });
        Self { dir, clips: Vec::new(), last_scan: None, watch: None, pruned: false, cache_dir, jobs, results, wanted }
    }

    pub fn set_dir(&mut self, dir: PathBuf) {
        if dir != self.dir {
            self.dir = dir;
            self.clips.clear();
            self.last_scan = None;
            self.watch = None;
        }
    }

    /// Relit le dossier (immédiatement si `force`). Sinon au plus toutes les
    /// 2 s, et seulement si Windows signale un changement (filet de sécurité :
    /// rescan toutes les 60 s, ou toutes les 2 s si la surveillance a échoué).
    pub fn refresh(&mut self, force: bool) {
        if !force {
            if let Some(t) = self.last_scan {
                let age = t.elapsed();
                if age < Duration::from_secs(2) {
                    return;
                }
                if let Some(w) = &self.watch {
                    if !w.changed() && age < Duration::from_secs(60) {
                        return;
                    }
                }
            }
        }
        if self.watch.is_none() {
            self.watch = crate::sys::dirwatch::DirWatch::new(&self.dir);
        }
        self.last_scan = Some(Instant::now());
        if !self.dir.is_dir() {
            self.clips.clear();
            return;
        }
        let mut old: HashMap<PathBuf, Clip> = self.clips.drain(..).map(|c| (c.path.clone(), c)).collect();
        // Racine + enregistrements Clipr des sous-dossiers de jeu.
        for (path, meta) in crate::paths::media_files(&self.dir) {
            let Some(ext) = path.extension().and_then(|x| x.to_str()).map(str::to_ascii_lowercase) else { continue };
            if ext != "mp4" && !crate::paths::is_image_ext(&ext) {
                continue;
            }
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let clip = match old.remove(&path) {
                Some(mut c) if c.modified == modified && c.size == meta.len() => {
                    // Le favori ne change pas la date du fichier : relu lors
                    // des rafraîchissements forcés (après une action).
                    if force {
                        c.favorite = crate::favorites::is_favorite(&path);
                        c.resume = if c.is_image { None } else { crate::resume::load(&path) };
                    }
                    c
                }
                _ => {
                    let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                    let game = clip_game(&name, &path, &self.dir);
                    Clip {
                        name_lower: search_text(&name, game.as_deref()),
                        game,
                        day: super::style::local_day(modified),
                        name,
                        favorite: crate::favorites::is_favorite(&path),
                        resume: if crate::paths::is_image_ext(&ext) { None } else { crate::resume::load(&path) },
                        is_image: crate::paths::is_image_ext(&ext),
                        path,
                        size: meta.len(),
                        modified,
                        duration: None,
                        chapters: 0,
                        thumb: None,
                        thumb_failed: false,
                        requested: false,
                        seen: None,
                    }
                }
            };
            self.clips.push(clip);
        }
        self.clips.sort_by_key(|c| std::cmp::Reverse(c.modified));
        if !self.pruned && !self.clips.is_empty() {
            self.pruned = true;
            let keep: std::collections::HashSet<PathBuf> =
                self.clips.iter().map(|c| cache_key(&self.cache_dir, &c.path, c.modified, c.size)).collect();
            prune_cache(&self.cache_dir, &keep);
        }
    }

    /// Note les clips affichés à l'écran ; vrai si l'un d'eux attend encore
    /// sa miniature (il faut alors redessiner pour la demander).
    pub fn mark_visible(&mut self, idx: &[usize]) -> bool {
        let now = Instant::now();
        let mut pending = false;
        for &i in idx {
            if let Some(c) = self.clips.get_mut(i) {
                c.seen = Some(now);
                pending |= !c.requested;
            }
        }
        pending
    }

    /// Demande les miniatures des clips visibles, libère celles des clips
    /// hors écran depuis un moment et intègre celles qui sont prêtes.
    pub fn update_thumbs(&mut self, ctx: &egui::Context) {
        let mut wanted = self.wanted.lock().unwrap_or_else(|e| e.into_inner());
        for c in self.clips.iter_mut() {
            let recent = c.seen.is_some_and(|t| t.elapsed() < Duration::from_secs(1));
            if recent && !c.requested {
                c.requested = true;
                wanted.insert(c.path.clone());
                let _ = self.jobs.send((c.path.clone(), c.modified, c.size));
            } else if c.thumb.is_some() && c.seen.is_none_or(|t| t.elapsed() > THUMB_EVICT) {
                c.thumb = None;
                c.requested = false;
            } else if c.requested
                && c.thumb.is_none()
                && !c.thumb_failed
                && c.seen.is_none_or(|t| t.elapsed() > STALE_REQUEST)
                && wanted.remove(&c.path)
            {
                // Pas encore servie et hors écran : annulée, redemandée au retour.
                c.requested = false;
            }
        }
        drop(wanted);
        self.cap_thumbs();
        let mut got = false;
        while let Ok(r) = self.results.try_recv() {
            got = true;
            let Some(c) = self.clips.iter_mut().find(|c| c.path == r.path && c.modified == r.modified) else {
                continue;
            };
            match r.data {
                Some((dur, chapters, rgba)) => {
                    c.duration = Some(dur);
                    c.chapters = chapters;
                    let img = egui::ColorImage::from_rgba_unmultiplied([THUMB_W as usize, THUMB_H as usize], &rgba);
                    c.thumb = Some(ctx.load_texture(format!("thumb:{}", c.path.display()), img, egui::TextureOptions::LINEAR));
                }
                None => c.thumb_failed = true,
            }
        }
        if got {
            ctx.request_repaint();
        }
    }

    /// Libère toutes les miniatures (fenêtre réduite longtemps) ; elles se
    /// rechargent depuis le cache disque dès que la galerie est de nouveau affichée.
    pub fn release_thumbs(&mut self) -> usize {
        let mut n = 0;
        for c in &mut self.clips {
            if c.thumb.take().is_some() {
                n += 1;
            }
            c.requested = false;
        }
        if let Ok(mut w) = self.wanted.lock() {
            w.clear();
        }
        n
    }

    /// Libère les miniatures les moins récemment vues au-delà de `MAX_THUMBS`.
    fn cap_thumbs(&mut self) {
        let mut loaded: Vec<(Option<Instant>, usize)> =
            self.clips.iter().enumerate().filter(|(_, c)| c.thumb.is_some()).map(|(i, c)| (c.seen, i)).collect();
        if loaded.len() <= MAX_THUMBS {
            return;
        }
        loaded.sort_unstable();
        for &(_, i) in &loaded[..loaded.len() - MAX_THUMBS] {
            self.clips[i].thumb = None;
            self.clips[i].requested = false;
        }
    }

    pub fn total_size(&self) -> u64 {
        self.clips.iter().map(|c| c.size).sum()
    }
}

/// Texte de recherche d'un clip : « counter strike » trouve
/// `Counter-Strike_2_2026-…`, et « valorant » un clip renommé du dossier VALORANT.
pub fn search_text(name: &str, game: Option<&str>) -> String {
    let mut s = name.to_lowercase();
    if let Some(g) = game {
        s.push(' ');
        s.push_str(&g.to_lowercase());
    }
    s.replace(['_', '-'], " ")
}

/// Jeu d'un clip : « VALORANT » pour `VALORANT_2026-12-01_21-04-12_trim`
/// (sessions comprises : `VALORANT_Session_…`), sinon le sous-dossier de jeu
/// (clip renommé rangé dans `<clips>\VALORANT`), sinon aucun.
pub fn clip_game(name: &str, path: &Path, root: &Path) -> Option<String> {
    let b = name.as_bytes();
    let stamped = (0..b.len()).find(|&i| {
        b[i] == b'_' && b.len() > i + 6 && b[i + 1..i + 5].iter().all(u8::is_ascii_digit) && b[i + 5] == b'-'
    });
    if let Some(i) = stamped {
        let g = &name[..i];
        let g = g.strip_suffix("_Session_Recovered").or_else(|| g.strip_suffix("_Session")).unwrap_or(g);
        return (!g.is_empty()).then(|| g.to_string());
    }
    let parent = path.parent()?;
    (parent != root).then(|| parent.file_name()).flatten().map(|f| f.to_string_lossy().into_owned())
}

fn cache_key(cache_dir: &Path, path: &Path, modified: SystemTime, size: u64) -> PathBuf {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut h);
    modified.hash(&mut h);
    size.hash(&mut h);
    cache_dir.join(format!("{:016x}.thumb", h.finish()))
}

/// Supprime les miniatures en cache qui ne correspondent plus à aucun clip
/// (clip supprimé, renommé ou modifié), une fois par session.
fn prune_cache(dir: &Path, keep: &std::collections::HashSet<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut removed = 0u32;
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "thumb") && !keep.contains(&p) && std::fs::remove_file(&p).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        tracing::info!(removed, "miniatures obsolètes supprimées du cache");
    }
}

/// Format du cache : "CLP2" + durée f64 + w u32 + h u32 + RGBA.
fn read_cache(p: &Path) -> Option<Thumb> {
    parse_cache(&std::fs::read(p).ok()?)
}

/// `CLP2` : durée + taille + RGBA ; `CLP3` ajoute le nombre de chapitres
/// (les anciens fichiers n'en ont pas : les sessions d'avant n'en avaient pas).
fn parse_cache(b: &[u8]) -> Option<Thumb> {
    let (chapters, rest) = match b.get(..4)? {
        b"CLP2" => (0, &b[4..]),
        b"CLP3" => (u16::from_le_bytes(b.get(4..6)?.try_into().ok()?), &b[6..]),
        _ => return None,
    };
    let dur = f64::from_le_bytes(rest.get(..8)?.try_into().ok()?);
    let w = u32::from_le_bytes(rest.get(8..12)?.try_into().ok()?);
    let h = u32::from_le_bytes(rest.get(12..16)?.try_into().ok()?);
    let rgba = rest[16..].to_vec();
    (dur.is_finite() && w == THUMB_W && h == THUMB_H && rgba.len() == (w * h * 4) as usize).then_some((dur, chapters, rgba))
}

fn write_cache(p: &Path, dur: f64, chapters: u16, rgba: &[u8]) {
    let mut b = Vec::with_capacity(22 + rgba.len());
    b.extend_from_slice(b"CLP3");
    b.extend_from_slice(&chapters.to_le_bytes());
    b.extend_from_slice(&dur.to_le_bytes());
    b.extend_from_slice(&THUMB_W.to_le_bytes());
    b.extend_from_slice(&THUMB_H.to_le_bytes());
    b.extend_from_slice(rgba);
    let _ = std::fs::write(p, b);
}

fn thumb_worker(jobs: Receiver<(PathBuf, SystemTime, u64)>, out: Sender<ThumbResult>, cache_dir: PathBuf, wanted: Wanted) {
    let Ok(_com) = crate::sys::com::ComGuard::init_mta() else { return };
    let Ok(_mf) = crate::sys::com::MfGuard::start() else { return };
    while let Ok((path, modified, size)) = jobs.recv() {
        // Demande annulée entre-temps (carte sortie de l'écran) : on saute.
        if !wanted.lock().map(|mut w| w.remove(&path)).unwrap_or(true) {
            continue;
        }
        // Un clip en cours d'écriture n'a pas encore de nom définitif (.part) :
        // ici il est complet, mais on laisse le système finir de le fermer.
        let key = cache_key(&cache_dir, &path, modified, size);
        let is_image = crate::paths::is_image_path(&path);
        let make = || {
            if is_image {
                crate::sys::thumb::image_thumbnail(&path, THUMB_W, THUMB_H)
            } else {
                crate::sys::thumb::thumbnail(&path, THUMB_W, THUMB_H)
            }
        };
        let data = read_cache(&key).or_else(|| match make() {
            Ok(t) => {
                let chapters = if is_image {
                    0
                } else {
                    crate::mux::demux::chapters(&path).iter().filter(|c| c.0 > 0.0 || c.1 != "Start").count() as u16
                };
                write_cache(&key, t.duration_s, chapters, &t.rgba);
                Some((t.duration_s, chapters, t.rgba))
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), "miniature impossible : {e:#}");
                None
            }
        });
        if out.send(ThumbResult { path, modified, data }).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn thumb_cache_reads_old_and_new_formats() {
        let rgba = vec![7u8; (super::THUMB_W * super::THUMB_H * 4) as usize];
        let p = crate::paths::test_output_dir().join(format!("thumb-{}.thumb", std::process::id()));
        super::write_cache(&p, 12.5, 3, &rgba);
        let new = super::read_cache(&p);
        let _ = std::fs::remove_file(&p);
        assert_eq!(new, Some((12.5, 3, rgba.clone())));
        // Ancien format sans chapitres.
        let mut old = b"CLP2".to_vec();
        old.extend_from_slice(&4.0f64.to_le_bytes());
        old.extend_from_slice(&super::THUMB_W.to_le_bytes());
        old.extend_from_slice(&super::THUMB_H.to_le_bytes());
        old.extend_from_slice(&rgba);
        assert_eq!(super::parse_cache(&old), Some((4.0, 0, rgba)));
        assert_eq!(super::parse_cache(b"CLP3"), None);
    }

    use super::*;

    #[test]
    fn only_visible_thumbs_requested_and_evicted() {
        let dir = std::env::temp_dir().join(format!("clipr-lib-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..5 {
            std::fs::write(dir.join(format!("Clipr_2026-01-0{}_00-00-00.mp4", i + 1)), b"x").unwrap();
        }
        let cache = dir.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("0000000000000000.thumb"), b"orphelin").unwrap();
        let mut lib = Library::with_cache(dir.clone(), cache.clone());
        lib.refresh(true);
        assert_eq!(lib.clips.len(), 5);
        // Miniature orpheline supprimée au premier scan.
        assert!(!cache.join("0000000000000000.thumb").exists());
        let ctx = egui::Context::default();

        // Rien d'affiché : aucune demande.
        lib.update_thumbs(&ctx);
        assert!(lib.clips.iter().all(|c| !c.requested));

        // Deux cartes visibles : seules elles sont demandées.
        assert!(lib.mark_visible(&[0, 2]));
        lib.update_thumbs(&ctx);
        let req: Vec<bool> = lib.clips.iter().map(|c| c.requested).collect();
        assert_eq!(req, [true, false, true, false, false]);
        assert!(!lib.mark_visible(&[0, 2]));

        // Miniature chargée puis hors écran depuis longtemps : libérée.
        let img = egui::ColorImage::new([2, 2], vec![egui::Color32::BLACK; 4]);
        lib.clips[0].thumb = Some(ctx.load_texture("t", img, egui::TextureOptions::LINEAR));
        lib.clips[0].seen = Instant::now().checked_sub(THUMB_EVICT + Duration::from_secs(1));
        lib.update_thumbs(&ctx);
        assert!(lib.clips[0].thumb.is_none() && !lib.clips[0].requested);

        // Demande non servie et carte hors écran : annulée (le worker la sautera).
        lib.wanted.lock().unwrap().insert(lib.clips[2].path.clone());
        lib.clips[2].seen = Instant::now().checked_sub(STALE_REQUEST + Duration::from_secs(1));
        lib.update_thumbs(&ctx);
        assert!(!lib.clips[2].requested);
        assert!(!lib.wanted.lock().unwrap().contains(&lib.clips[2].path));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn caps_loaded_thumbs() {
        let dir = std::env::temp_dir().join(format!("clipr-lib-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let n = MAX_THUMBS + 10;
        for i in 0..n {
            std::fs::write(dir.join(format!("Clipr_{i:04}.mp4")), b"x").unwrap();
        }
        let mut lib = Library::with_cache(dir.clone(), dir.join("cache"));
        lib.refresh(true);
        let ctx = egui::Context::default();
        let now = Instant::now();
        for (i, c) in lib.clips.iter_mut().enumerate() {
            let img = egui::ColorImage::new([2, 2], vec![egui::Color32::BLACK; 4]);
            c.thumb = Some(ctx.load_texture("t", img, egui::TextureOptions::LINEAR));
            c.requested = true;
            // Plus l'indice est grand, plus la carte a été vue récemment.
            c.seen = now.checked_sub(Duration::from_millis(10 * (n - i) as u64));
        }
        lib.cap_thumbs();
        let loaded: Vec<usize> = lib.clips.iter().enumerate().filter(|(_, c)| c.thumb.is_some()).map(|(i, _)| i).collect();
        assert_eq!(loaded.len(), MAX_THUMBS);
        assert_eq!(loaded[0], 10, "les 10 plus anciennes sont libérées");
        // Fenêtre réduite : tout est rendu, et redemandé au prochain affichage.
        assert_eq!(lib.release_thumbs(), MAX_THUMBS);
        assert!(lib.clips.iter().all(|c| c.thumb.is_none() && !c.requested));
        assert_eq!(lib.release_thumbs(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
