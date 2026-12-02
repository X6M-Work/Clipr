//! Générateur de mire pour mesurer la synchro A/V de bout en bout :
//! une fenêtre plein écran passe au blanc 100 ms chaque seconde et, au même
//! instant QPC, un bip à 3517 Hz est joué sur le périphérique audio par
//! défaut (celui que capture le loopback). On enregistre un clip, puis
//! `tools/avsync.py` mesure l'écart flash/bip.

use anyhow::{Context, Result};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{FillRect, GetDC, GetStockObject, ReleaseDC, BLACK_BRUSH, HBRUSH, WHITE_BRUSH};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::clock::{now_100ns, TICKS_PER_SEC};

const RATE: u32 = 48_000;
const TONE: f64 = 3517.0;

extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: procédure de fenêtre par défaut.
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// Phase « actif » (flash + bip) : 100 ms au début de chaque seconde depuis `t0`.
fn active(t: i64, t0: i64) -> bool {
    t >= t0 && (t - t0) % TICKS_PER_SEC < TICKS_PER_SEC / 10
}

/// Joue la mire pendant `secs` secondes (bloquant).
pub fn run(secs: u64) -> Result<()> {
    // SAFETY: appels Win32/COM séquentiels sur ce thread ; les tampons audio
    // sont écrits dans les bornes renvoyées par GetBuffer.
    unsafe {
        // --- Fenêtre plein écran, au premier plan
        let class = WNDCLASSW { lpfnWndProc: Some(wndproc), lpszClassName: w!("CliprSyncTest"), ..Default::default() };
        RegisterClassW(&class);
        let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("CliprSyncTest"),
            w!("Clipr sync test"),
            WS_POPUP | WS_VISIBLE,
            0,
            0,
            sw,
            sh,
            None,
            None,
            None,
            None,
        )
        .context("fenêtre de test")?;
        let full = RECT { left: 0, top: 0, right: sw, bottom: sh };

        // --- Sortie audio (même périphérique que le loopback)
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let wfx = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            300_000, // 30 ms
            0,
            &wfx,
            None,
        )?;
        let render: IAudioRenderClient = client.GetService()?;
        let buf_frames = client.GetBufferSize()?;
        client.Start()?;

        // Début aligné sur la seconde suivante + 1 s de marge.
        let t0 = (now_100ns() / TICKS_PER_SEC + 2) * TICKS_PER_SEC;
        let end = t0 + secs as i64 * TICKS_PER_SEC;
        let mut white = false;
        let mut msg = MSG::default();
        while now_100ns() < end {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            // Audio : l'échantillon écrit maintenant sera joué après ce qui
            // est déjà en file (padding).
            let pad = client.GetCurrentPadding()?;
            let avail = buf_frames - pad;
            if avail > 0 {
                let p = render.GetBuffer(avail)? as *mut i16;
                let start = now_100ns() + pad as i64 * TICKS_PER_SEC / RATE as i64;
                for i in 0..avail as i64 {
                    let t = start + i * TICKS_PER_SEC / RATE as i64;
                    let v = if active(t, t0) {
                        (0.5 * 32767.0 * (2.0 * std::f64::consts::PI * TONE * t as f64 / 1e7).sin()) as i16
                    } else {
                        0
                    };
                    *p.add(i as usize * 2) = v;
                    *p.add(i as usize * 2 + 1) = v;
                }
                render.ReleaseBuffer(avail, 0)?;
            }
            // Vidéo
            let want = active(now_100ns(), t0);
            if want != white {
                white = want;
                let dc = GetDC(Some(hwnd));
                let brush = HBRUSH(GetStockObject(if white { WHITE_BRUSH } else { BLACK_BRUSH }).0);
                FillRect(dc, &full, brush);
                ReleaseDC(Some(hwnd), dc);
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let _ = client.Stop();
        let _ = DestroyWindow(hwnd);
    }
    Ok(())
}
