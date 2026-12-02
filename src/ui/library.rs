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
    pub size: u64,
    pub modified: SystemTime,
    pub duration: Option<f64>,
    pub thumb: Option<egui::TextureHandle>,
    pub thumb_failed: bool,
    /// Favori (★) : protégé du nettoyage automatique.
    pub favorite: bool,
    /// Capture d'écran (PNG) plutôt que clip vidéo.
    pub is_image: bool,
    requested: bool,
    /// Dernier affichage à l'écran : seules les miniatures visibles sont
    /// chargées, les autres sont libérées (galeries de centaines de clips).
    seen: Option<Instant>,
}

/// Délai après lequel la miniature d'un clip sorti de l'écran est libérée
/// (elle revient du cache disque en quelques ms).
const THUMB_EVICT: Duration = Duration::from_secs(20);

struct ThumbResult {
    path: PathBuf,
    modified: SystemTime,
    data: Option<(f64, Vec<u8>)>,
}

pub struct Library {
    pub dir: PathBuf,
    pub clips: Vec<Clip>,
    last_scan: Option<Instant>,
    /// Le cache disque a été nettoyé pendant cette session.
    pruned: bool,
    cache_dir: PathBuf,
    jobs: Sender<(PathBuf, SystemTime, u64)>,
    results: Receiver<ThumbResult>,
}

impl Library {
    pub fn new(dir: PathBuf) -> Self {
        Self::with_cache(dir, crate::paths::thumb_cache_dir())
    }

    /// Bibliothèque avec un dossier de cache donné (tests : dossier temporaire).
    pub fn with_cache(dir: PathBuf, cache_dir: PathBuf) -> Self {
        let (jobs, job_rx) = channel::<(PathBuf, SystemTime, u64)>();
        let (res_tx, results) = channel();
        let _ = std::thread::Builder::new().name("clipr-thumbs".into()).spawn({
            let cache_dir = cache_dir.clone();
            move || thumb_worker(job_rx, res_tx, cache_dir)
        });
        Self { dir, clips: Vec::new(), last_scan: None, pruned: false, cache_dir, jobs, results }
    }

    pub fn set_dir(&mut self, dir: PathBuf) {
        if dir != self.dir {
            self.dir = dir;
            self.clips.clear();
            self.last_scan = None;
        }
    }

    /// Relit le dossier (au plus toutes les 2 s, ou immédiatement si `force`).
    pub fn refresh(&mut self, force: bool) {
        if !force && self.last_scan.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return;
        }
        self.last_scan = Some(Instant::now());
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            self.clips.clear();
            return;
        };
        let mut old: HashMap<PathBuf, Clip> = self.clips.drain(..).map(|c| (c.path.clone(), c)).collect();
        for e in rd.flatten() {
            let path = e.path();
            let Some(ext) = path.extension().and_then(|x| x.to_str()).map(str::to_ascii_lowercase) else { continue };
            if ext != "mp4" && ext != "png" && ext != "gif" {
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let clip = match old.remove(&path) {
                Some(mut c) if c.modified == modified && c.size == meta.len() => {
                    // Le favori ne change pas la date du fichier : relu lors
                    // des rafraîchissements forcés (après une action).
                    if force {
                        c.favorite = crate::favorites::is_favorite(&path);
                    }
                    c
                }
                _ => Clip {
                    name: path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
                    favorite: crate::favorites::is_favorite(&path),
                    is_image: ext == "png" || ext == "gif",
                    path,
                    size: meta.len(),
                    modified,
                    duration: None,
                    thumb: None,
                    thumb_failed: false,
                    requested: false,
                    seen: None,
                },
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
        for c in self.clips.iter_mut() {
            let recent = c.seen.is_some_and(|t| t.elapsed() < Duration::from_secs(1));
            if recent && !c.requested {
                c.requested = true;
                let _ = self.jobs.send((c.path.clone(), c.modified, c.size));
            } else if c.thumb.is_some() && c.seen.is_none_or(|t| t.elapsed() > THUMB_EVICT) {
                c.thumb = None;
                c.requested = false;
            }
        }
        let mut got = false;
        while let Ok(r) = self.results.try_recv() {
            got = true;
            let Some(c) = self.clips.iter_mut().find(|c| c.path == r.path && c.modified == r.modified) else {
                continue;
            };
            match r.data {
                Some((dur, rgba)) => {
                    c.duration = Some(dur);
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

    pub fn total_size(&self) -> u64 {
        self.clips.iter().map(|c| c.size).sum()
    }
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
fn read_cache(p: &Path) -> Option<(f64, Vec<u8>)> {
    let b = std::fs::read(p).ok()?;
    if b.len() < 20 || &b[..4] != b"CLP2" {
        return None;
    }
    let dur = f64::from_le_bytes(b[4..12].try_into().ok()?);
    let w = u32::from_le_bytes(b[12..16].try_into().ok()?);
    let h = u32::from_le_bytes(b[16..20].try_into().ok()?);
    let rgba = b[20..].to_vec();
    (dur.is_finite() && w == THUMB_W && h == THUMB_H && rgba.len() == (w * h * 4) as usize).then_some((dur, rgba))
}

fn write_cache(p: &Path, dur: f64, rgba: &[u8]) {
    let mut b = Vec::with_capacity(20 + rgba.len());
    b.extend_from_slice(b"CLP2");
    b.extend_from_slice(&dur.to_le_bytes());
    b.extend_from_slice(&THUMB_W.to_le_bytes());
    b.extend_from_slice(&THUMB_H.to_le_bytes());
    b.extend_from_slice(rgba);
    let _ = std::fs::write(p, b);
}

fn thumb_worker(jobs: Receiver<(PathBuf, SystemTime, u64)>, out: Sender<ThumbResult>, cache_dir: PathBuf) {
    let Ok(_com) = crate::sys::com::ComGuard::init_mta() else { return };
    let Ok(_mf) = crate::sys::com::MfGuard::start() else { return };
    while let Ok((path, modified, size)) = jobs.recv() {
        // Un clip en cours d'écriture n'a pas encore de nom définitif (.part) :
        // ici il est complet, mais on laisse le système finir de le fermer.
        let key = cache_key(&cache_dir, &path, modified, size);
        let is_image = path
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("png") || x.eq_ignore_ascii_case("gif"));
        let make = || {
            if is_image {
                crate::sys::thumb::image_thumbnail(&path, THUMB_W, THUMB_H)
            } else {
                crate::sys::thumb::thumbnail(&path, THUMB_W, THUMB_H)
            }
        };
        let data = read_cache(&key).or_else(|| match make() {
            Ok(t) => {
                write_cache(&key, t.duration_s, &t.rgba);
                Some((t.duration_s, t.rgba))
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

        let _ = std::fs::remove_dir_all(&dir);
    }
}
