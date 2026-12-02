//! Minuterie haute résolution (≈0,5 ms) pour cadencer l'encodeur à fps fixe,
//! sans `timeBeginPeriod` (qui augmenterait la consommation de tout le système).

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS,
};

pub struct HiResTimer(HANDLE);

impl HiResTimer {
    pub fn new() -> Result<Self> {
        // SAFETY: FFI ; handle fermé dans Drop.
        let h = unsafe {
            CreateWaitableTimerExW(
                None,
                windows::core::PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .context("CreateWaitableTimerExW")?;
        Ok(Self(h))
    }

    /// Dort `ticks_100ns` (relatif). Ne fait rien si ≤ 0.
    pub fn sleep_100ns(&self, ticks_100ns: i64) {
        if ticks_100ns <= 0 {
            return;
        }
        let due = -ticks_100ns; // négatif = relatif
        // SAFETY: handle valide, pointeur sur une variable locale.
        unsafe {
            if SetWaitableTimer(self.0, &due, 0, None, None, false).is_ok() {
                WaitForSingleObject(self.0, INFINITE);
            } else {
                std::thread::sleep(std::time::Duration::from_nanos(ticks_100ns as u64 * 100));
            }
        }
    }
}

impl Drop for HiResTimer {
    fn drop(&mut self) {
        // SAFETY: handle possédé.
        let _ = unsafe { CloseHandle(self.0) };
    }
}
