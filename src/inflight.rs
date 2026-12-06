//! Plafond de tâches de fond simultanées (sauvegardes, captures d'écran) :
//! la place est réservée avant de prendre la copie coûteuse (snapshot du
//! replay, image pleine résolution) et rendue à la fin du thread, même en
//! cas d'erreur ou de panique.

use std::sync::atomic::{AtomicUsize, Ordering};

pub struct Slots {
    used: AtomicUsize,
    max: usize,
}

/// Place réservée ; rendue au `Drop`.
pub struct Slot(&'static Slots);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.used.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Slots {
    pub const fn new(max: usize) -> Self {
        Self { used: AtomicUsize::new(0), max }
    }

    pub fn max(&self) -> usize {
        self.max
    }

    /// `None` si `max` tâches sont déjà en cours.
    pub fn try_take(&'static self) -> Option<Slot> {
        self.used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < self.max).then_some(n + 1))
            .ok()
            .map(|_| Slot(self))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn caps_and_releases() {
        static S: super::Slots = super::Slots::new(2);
        let a = S.try_take().expect("1");
        let b = S.try_take().expect("2");
        assert!(S.try_take().is_none(), "plafond atteint");
        drop(a);
        let c = S.try_take().expect("place rendue");
        assert!(std::thread::spawn(move || drop((b, c))).join().is_ok());
        assert!(S.try_take().is_some());
    }
}
