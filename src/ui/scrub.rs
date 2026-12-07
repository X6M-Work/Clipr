//! Aperçu au survol : carte vidéo de la galerie, timeline du lecteur. Les
//! images du clip sont décodées en arrière-plan (du grossier au fin) et
//! l'image affichée suit la position horizontale de la souris.
//!
//! Galerie : une seule carte à la fois, après un court arrêt du pointeur ;
//! quitter la carte annule le décodage et libère ses images.
//!
//! Les images décodées restent de simples pixels en mémoire : une seule
//! texture, celle de l'image affichée, est envoyée au GPU (le pilote OpenGL
//! garde environ deux copies de chaque texture en mémoire du processus, une
//! texture par image doublerait ou triplerait la mémoire de l'aperçu).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;

use super::library::{THUMB_H, THUMB_W};

/// Carte de la galerie : images réparties sur le clip, à la taille de la miniature.
const CARD_FRAMES: usize = 10;
/// Arrêt du pointeur avant de décoder (un simple passage ne coûte rien).
const CARD_DWELL: Duration = Duration::from_millis(350);
/// Timeline du lecteur : plus d'images, plus petites.
const TIMELINE_FRAMES: usize = 30;
pub const TIMELINE_SIZE: (u32, u32) = (240, 135);

pub struct HoverScrub {
    path: PathBuf,
    since: Instant,
    job: Option<Receiver<(usize, Vec<u8>)>>,
    cancel: Arc<AtomicBool>,
    /// Une place par tranche du clip, remplie au fil du décodage.
    frames: Vec<Option<Arc<egui::ColorImage>>>,
    /// Texture de l'image affichée (rang, texture), mise à jour quand le pointeur change de tranche.
    shown: RefCell<Option<(usize, egui::TextureHandle)>>,
    ctx: egui::Context,
    size: (u32, u32),
    dwell: Duration,
    started: bool,
}

impl Drop for HoverScrub {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl HoverScrub {
    fn new(path: PathBuf, count: usize, size: (u32, u32), dwell: Duration, ctx: &egui::Context) -> Self {
        Self {
            path,
            since: Instant::now(),
            job: None,
            cancel: Arc::new(AtomicBool::new(false)),
            frames: vec![None; count],
            shown: RefCell::new(None),
            ctx: ctx.clone(),
            size,
            dwell,
            started: false,
        }
    }

    /// Aperçu de la timeline du lecteur (décodé au premier survol).
    pub fn for_timeline(path: PathBuf, ctx: &egui::Context) -> Self {
        Self::new(path, TIMELINE_FRAMES, TIMELINE_SIZE, Duration::ZERO, ctx)
    }

    /// Image à montrer pour ce clip quand le pointeur est à `frac` (0..=1) de
    /// la largeur de la miniature.
    pub fn frame(&self, path: &Path, frac: f32) -> Option<egui::TextureId> {
        if self.path != path {
            return None;
        }
        // Tranche pas encore décodée : la plus proche déjà prête.
        let i = frame_index(frac, self.frames.len());
        let (j, img) = self
            .frames
            .iter()
            .enumerate()
            .filter_map(|(j, f)| f.as_ref().map(|f| (j, f)))
            .min_by_key(|(j, _)| j.abs_diff(i))?;
        let mut shown = self.shown.borrow_mut();
        match &mut *shown {
            Some((k, tex)) => {
                if *k != j {
                    tex.set(img.clone(), egui::TextureOptions::LINEAR);
                    *k = j;
                }
                Some(tex.id())
            }
            None => {
                let tex = self.ctx.load_texture("scrub", img.clone(), egui::TextureOptions::LINEAR);
                let id = tex.id();
                *shown = Some((j, tex));
                Some(id)
            }
        }
    }

    /// Lance le décodage quand il est temps et reçoit les images prêtes.
    pub fn poll(&mut self, ctx: &egui::Context) {
        if !self.started && self.since.elapsed() >= self.dwell {
            self.started = true;
            let (tx, rx) = std::sync::mpsc::channel();
            let (path, cancel, count, size) = (self.path.clone(), self.cancel.clone(), self.frames.len(), self.size);
            let spawned = std::thread::Builder::new().name("clipr-scrub".into()).spawn(move || {
                let Ok(_com) = crate::sys::com::ComGuard::init_mta() else { return };
                let Ok(_mf) = crate::sys::com::MfGuard::start() else { return };
                let _ = crate::sys::thumb::preview_frames(&path, count, size, &cancel, |i, f| {
                    let _ = tx.send((i, f));
                });
            });
            if spawned.is_ok() {
                self.job = Some(rx);
            }
        }
        if let Some(rx) = &self.job {
            loop {
                match rx.try_recv() {
                    Ok((i, f)) => {
                        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
                        if i < self.frames.len() && f.len() == w * h * 4 {
                            self.frames[i] = Some(Arc::new(egui::ColorImage::from_rgba_unmultiplied([w, h], &f)));
                            ctx.request_repaint();
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        ctx.request_repaint_after(Duration::from_millis(30));
                        break;
                    }
                    // Fini (ou décodage impossible : miniature fixe).
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        self.job = None;
                        break;
                    }
                }
            }
        } else if !self.started {
            ctx.request_repaint_after(self.dwell.saturating_sub(self.since.elapsed()).max(Duration::from_millis(16)));
        }
    }
}

/// Met à jour l'aperçu d'après la carte vidéo survolée (`None` : aucune).
pub fn update(scrub: &mut Option<HoverScrub>, hovered: Option<&Path>, ctx: &egui::Context) {
    match hovered {
        None => *scrub = None,
        Some(p) => {
            if scrub.as_ref().is_none_or(|s| s.path != p) {
                *scrub = Some(HoverScrub::new(p.to_path_buf(), CARD_FRAMES, (THUMB_W, THUMB_H), CARD_DWELL, ctx));
            }
            if let Some(s) = scrub {
                s.poll(ctx);
            }
        }
    }
}

/// Tranche de la miniature sous le pointeur.
fn frame_index(frac: f32, n: usize) -> usize {
    ((frac.clamp(0.0, 1.0) * n as f32) as usize).min(n.saturating_sub(1))
}

#[cfg(test)]
mod tests {
    #[test]
    fn pointer_position_picks_a_slice() {
        assert_eq!(super::frame_index(0.0, 10), 0);
        assert_eq!(super::frame_index(0.55, 10), 5);
        assert_eq!(super::frame_index(1.0, 10), 9);
        assert_eq!(super::frame_index(-3.0, 10), 0);
        assert_eq!(super::frame_index(0.5, 0), 0);
    }
}
