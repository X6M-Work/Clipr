//! Notification discrète en surimpression (toast Win32 layered topmost).
//!
//! Fenêtre transparente aux clics (`WS_EX_TRANSPARENT | WS_EX_NOACTIVATE`) :
//! aucun hook DirectX/Vulkan, aucun risque anti-cheat, 0 % CPU au repos.

use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Success,
    MicOn,
    MicOff,
    Error,
}

struct ToastMsg {
    title: String,
    subtitle: String,
    kind: ToastKind,
}

static TX: OnceLock<mpsc::Sender<ToastMsg>> = OnceLock::new();

/// Affiche un toast discret en haut à droite de l'écran principal.
/// Ne fait rien si `enabled == false`.
pub fn show_toast(enabled: bool, title: impl Into<String>, subtitle: impl Into<String>, kind: ToastKind) {
    if !enabled {
        return;
    }
    let tx = TX.get_or_init(spawn_overlay_thread);
    let _ = tx.send(ToastMsg { title: title.into(), subtitle: subtitle.into(), kind });
}

fn spawn_overlay_thread() -> mpsc::Sender<ToastMsg> {
    let (tx, rx) = mpsc::channel::<ToastMsg>();
    let _ = std::thread::Builder::new().name("clipr-overlay".into()).spawn(move || {
        overlay_loop(rx);
    });
    tx
}

const TOAST_W: i32 = 276;
/// Au-delà, le texte est tronqué (« … »).
const TOAST_MAX_W: i32 = 480;
const TOAST_H: i32 = 58;
const CORNER_R: f32 = 12.0;
const HOLD_MS: u64 = 1_850;
const FADE_MS: u64 = 350;

fn overlay_loop(rx: mpsc::Receiver<ToastMsg>) {
    let Some(hwnd) = create_overlay_window() else {
        tracing::warn!("impossible de créer la fenêtre d'overlay");
        return;
    };
    while let Ok(mut msg) = rx.recv() {
        // S'il y a déjà plusieurs messages en attente, on affiche le plus récent.
        while let Ok(newer) = rx.try_recv() {
            msg = newer;
        }
        'show: loop {
            let (pixels, w) = render_toast_bgra(&msg.title, &msg.subtitle, msg.kind);
            present_toast(hwnd, &pixels, w, 240);
            let shown_at = Instant::now();
            loop {
                pump_nonblocking();
                // Pendant l'affichage fixe, un réveil toutes les 50 ms suffit
                // (messages de la fenêtre) ; 16 ms seulement pendant le fondu.
                // Un nouveau toast réveille immédiatement le thread.
                let elapsed = shown_at.elapsed().as_millis() as u64;
                let wait = if elapsed < HOLD_MS { (HOLD_MS - elapsed).clamp(1, 50) } else { 16 };
                match rx.recv_timeout(Duration::from_millis(wait)) {
                    Ok(newer) => {
                        msg = newer;
                        continue 'show;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        // SAFETY: destruction de notre propre fenêtre sur son thread.
                        unsafe { let _ = DestroyWindow(hwnd); }
                        return;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let elapsed = shown_at.elapsed().as_millis() as u64;
                if elapsed >= HOLD_MS + FADE_MS {
                    // SAFETY: masque la fenêtre sans activer le focus.
                    unsafe { let _ = ShowWindow(hwnd, SW_HIDE); }
                    break 'show;
                } else if elapsed > HOLD_MS {
                    let t = (elapsed - HOLD_MS) as f32 / FADE_MS as f32;
                    let alpha = ((1.0 - t).clamp(0.0, 1.0) * 240.0) as u8;
                    update_alpha(hwnd, alpha);
                }
            }
        }
    }
    // SAFETY: destruction de notre propre fenêtre sur son thread.
    unsafe { let _ = DestroyWindow(hwnd); }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn create_overlay_window() -> Option<HWND> {
    // SAFETY: enregistrement d'une classe Win32 et création d'une fenêtre popup layered.
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let class_name = w!("CliprToastOverlay");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let ex = WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let hwnd = CreateWindowExW(
            ex,
            class_name,
            w!(""),
            WS_POPUP,
            0,
            0,
            TOAST_W,
            TOAST_H,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;
        Some(hwnd)
    }
}

fn pump_nonblocking() {
    let mut msg = MSG::default();
    // SAFETY: pompe les messages de notre fenêtre sur le thread qui l'a créée.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn primary_work_top_right(w: i32) -> (i32, i32) {
    let mut rc = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
    // SAFETY: SPI_GETWORKAREA écrit dans un RECT valide.
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut rc as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    }
    ((rc.right - w - 20).max(rc.left + 8), rc.top + 20)
}

/// Rendu BGRA 32 bits prémultiplié du toast : carte sombre WinRust + pastille + texte GDI.
/// Renvoie aussi la largeur : la carte s'élargit (jusqu'à `TOAST_MAX_W`) pour
/// que le texte ne soit pas tronqué (« • disk almost full (850 MB left) »).
fn render_toast_bgra(title: &str, subtitle: &str, kind: ToastKind) -> (Vec<u8>, i32) {
    let h = TOAST_H;
    let w;
    let mut out;

    // SAFETY: création d'un DIB 32 bits top-down en mémoire, dessin GDI dessus, puis libération.
    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let font_title = CreateFontW(
            -15,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let font_sub = CreateFontW(
            -12,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe UI"),
        );

        let has_sub = !subtitle.is_empty();
        let mut title_w: Vec<u16> = title.encode_utf16().collect();
        let mut sub_w: Vec<u16> = subtitle.encode_utf16().collect();
        // Mesure du texte (DT_CALCRECT ne dessine rien) pour la largeur de la carte.
        let old_font = SelectObject(mem_dc, font_title.into());
        let mut tr = RECT::default();
        DrawTextW(mem_dc, &mut title_w, &mut tr, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX);
        let mut sr = RECT::default();
        if has_sub {
            SelectObject(mem_dc, font_sub.into());
            DrawTextW(mem_dc, &mut sub_w, &mut sr, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX);
        }
        w = toast_width(tr.right.max(sr.right));
        out = vec![0u8; (w * h * 4) as usize];

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        if let Ok(bmp) = bmp {
            if !bits.is_null() {
                let old_bmp = SelectObject(mem_dc, bmp.into());
                let slice = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
                // Fond uniforme #0E0E12 (BGRA) : le texte antialiasé GDI se fond proprement dedans.
                for px in slice.as_chunks_mut::<4>().0 {
                    px[0] = 0x12; // B
                    px[1] = 0x0E; // G
                    px[2] = 0x0E; // R
                    px[3] = 0xFF; // A
                }
                let _ = SetBkMode(mem_dc, TRANSPARENT);

                SelectObject(mem_dc, font_title.into());
                let _ = SetTextColor(mem_dc, COLORREF(0x00F6F6F9)); // #F9F6F6 → quasi blanc
                tr = RECT {
                    left: 36,
                    top: if has_sub { 11 } else { 19 },
                    right: w - 14,
                    bottom: if has_sub { 31 } else { 42 },
                };
                DrawTextW(mem_dc, &mut title_w, &mut tr, DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);

                if has_sub {
                    SelectObject(mem_dc, font_sub.into());
                    let _ = SetTextColor(mem_dc, COLORREF(0x009B9393)); // gris doux
                    sr = RECT { left: 36, top: 32, right: w - 14, bottom: 50 };
                    DrawTextW(mem_dc, &mut sub_w, &mut sr, DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                }

                out.copy_from_slice(slice);
                SelectObject(mem_dc, old_bmp);
            }
            let _ = DeleteObject(bmp.into());
        }
        SelectObject(mem_dc, old_font);
        let _ = DeleteObject(font_title.into());
        let _ = DeleteObject(font_sub.into());
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
    }

    // Masque coins arrondis + bordure 1 px + pastille de statut, puis prémultiplication alpha.
    let (dot_r, dot_g, dot_b) = match kind {
        ToastKind::Success => (0xFAu8, 0xFAu8, 0xFAu8),
        ToastKind::MicOn => (0x3Eu8, 0xD3u8, 0x84u8),
        ToastKind::MicOff => (0xF5u8, 0x9Eu8, 0x0Bu8),
        ToastKind::Error => (0xEFu8, 0x44u8, 0x44u8),
    };
    let dot_cx = 20.0f32;
    let dot_cy = h as f32 * 0.5;
    let dot_rad = 4.2f32;

    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let dist = rounded_rect_sdf(x as f32 + 0.5, y as f32 + 0.5, w as f32, h as f32, CORNER_R);
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.0 {
                out[idx..idx + 4].fill(0);
                continue;
            }
            let mut b = out[idx] as f32;
            let mut g = out[idx + 1] as f32;
            let mut r = out[idx + 2] as f32;

            // Bordure subtile 1 px (#32323C)
            if dist > -1.2 {
                let bt = ((dist + 1.2) / 1.2).clamp(0.0, 1.0);
                r = r * (1.0 - bt) + 0x32 as f32 * bt;
                g = g * (1.0 - bt) + 0x32 as f32 * bt;
                b = b * (1.0 - bt) + 0x3C as f32 * bt;
            }

            // Pastille de statut antialiasée à gauche
            let dx = x as f32 + 0.5 - dot_cx;
            let dy = y as f32 + 0.5 - dot_cy;
            let d_dot = (dx * dx + dy * dy).sqrt() - dot_rad;
            let dot_cov = (0.5 - d_dot).clamp(0.0, 1.0);
            if dot_cov > 0.0 {
                r = r * (1.0 - dot_cov) + dot_r as f32 * dot_cov;
                g = g * (1.0 - dot_cov) + dot_g as f32 * dot_cov;
                b = b * (1.0 - dot_cov) + dot_b as f32 * dot_cov;
            }

            let a = (cov * 255.0).round() as u8;
            let af = a as f32 / 255.0;
            out[idx] = (b * af).round().clamp(0.0, 255.0) as u8;
            out[idx + 1] = (g * af).round().clamp(0.0, 255.0) as u8;
            out[idx + 2] = (r * af).round().clamp(0.0, 255.0) as u8;
            out[idx + 3] = a;
        }
    }
    (out, w)
}

/// Largeur de la carte pour un texte de `text` px (marge gauche 36 pour la
/// pastille, 16 à droite), entre `TOAST_W` et `TOAST_MAX_W`.
fn toast_width(text: i32) -> i32 {
    (36 + text + 16).clamp(TOAST_W, TOAST_MAX_W)
}

fn rounded_rect_sdf(x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
    let qx = (x - w * 0.5).abs() - (w * 0.5 - r);
    let qy = (y - h * 0.5).abs() - (h * 0.5 - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

fn present_toast(hwnd: HWND, bgra: &[u8], w: i32, global_alpha: u8) {
    let (px, py) = primary_work_top_right(w);
    // SAFETY: UpdateLayeredWindow avec un DIB 32 bits valide ; jamais d'activation de fenêtre.
    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -TOAST_H,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        if let Ok(bmp) = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            if !bits.is_null() {
                std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());
                let old = SelectObject(mem_dc, bmp.into());
                let dst = POINT { x: px, y: py };
                let sz = SIZE { cx: w, cy: TOAST_H };
                let src = POINT { x: 0, y: 0 };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: global_alpha,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let _ = UpdateLayeredWindow(
                    hwnd,
                    Some(screen_dc),
                    Some(&dst),
                    Some(&sz),
                    Some(mem_dc),
                    Some(&src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    px,
                    py,
                    w,
                    TOAST_H,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                SelectObject(mem_dc, old);
            }
            let _ = DeleteObject(bmp.into());
        }
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
    }
}

fn update_alpha(hwnd: HWND, global_alpha: u8) {
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: global_alpha,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    // SAFETY: mise à jour seule de l'opacité globale de la fenêtre layered existante.
    unsafe {
        let _ = UpdateLayeredWindow(hwnd, None, None, None, None, None, COLORREF(0), Some(&blend), ULW_ALPHA);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rendu hors écran seulement (DIB en mémoire), aucune fenêtre affichée.
    #[test]
    fn toast_widens_to_fit_long_text() {
        let (px, w) = render_toast_bgra("Clip saved", "30 s • Clipr", ToastKind::Success);
        assert_eq!(w, TOAST_W);
        assert_eq!(px.len(), (w * TOAST_H * 4) as usize);
        let long = "30 s • VALORANT • chapter “Clip 2” • disk almost full (850 MB left)";
        let (px, w) = render_toast_bgra("Clip saved", long, ToastKind::Success);
        assert!(w > TOAST_W && w <= TOAST_MAX_W, "{w}");
        assert_eq!(px.len(), (w * TOAST_H * 4) as usize);
        let (_, w) = render_toast_bgra("Clip saved", &long.repeat(5), ToastKind::Success);
        assert_eq!(w, TOAST_MAX_W);
    }
}
