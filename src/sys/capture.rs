//! Capture d'écran ou de fenêtre via Windows Graphics Capture (WGC).
//!
//! - Frame pool « free-threaded » : `FrameArrived` est appelé sur un thread du
//!   pool système, sans DispatcherQueue ni boucle de messages.
//! - 3 buffers seulement : on libère chaque frame dès la fin du callback, ce qui
//!   limite la mémoire GPU et la latence.
//! - Les textures restent sur le GPU : le callback reçoit une
//!   `ID3D11Texture2D` du device partagé, jamais de pixels côté CPU.
//! - Support HDR automatique : si l'écran capturé est en mode HDR, le pool est
//!   créé en `R16G16B16A16Float` (scRGB linéaire) pour un tone-mapping GPU vers SDR.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use windows::core::{Interface, Ref, BOOL};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind, GraphicsCaptureItem,
    GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HDC, HMONITOR, MONITORINFO,
    MONITORINFOEXW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

/// 3 tampons : l'un peut rester gardé (dernière image, pour les captures
/// d'écran sur un écran immobile) sans priver WGC de ses deux tampons de travail.
const DEFAULT_POOL_BUFFERS: i32 = 3;

/// Taille du pool WGC : 3 par défaut, `CLIPR_WGC_BUFFERS=2..4` pour comparer
/// en jeu (une frame est toujours gardée pour les captures d'écran).
fn pool_buffers() -> i32 {
    static N: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("CLIPR_WGC_BUFFERS").ok().and_then(|v| v.parse().ok()).map_or(DEFAULT_POOL_BUFFERS, |n: i32| n.clamp(2, 4))
    })
}

/// Cible de capture WGC : écran entier ou fenêtre de jeu spécifique.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureTarget {
    Monitor(String),
    Window(isize),
}

impl Default for CaptureTarget {
    fn default() -> Self {
        Self::Monitor(String::new())
    }
}

/// Dernière image reçue, conservée jusqu'à l'arrivée de la suivante.
pub struct HeldFrame {
    frame: windows::Graphics::Capture::Direct3D11CaptureFrame,
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub hdr: bool,
}

impl Drop for HeldFrame {
    fn drop(&mut self) {
        let _ = self.frame.Close();
    }
}

// SAFETY: objets WinRT/D3D11 free-threaded (frame pool free-threaded, device
// multithread protégé) ; l'accès passe toujours par le Mutex de `LastFrame`.
unsafe impl Send for HeldFrame {}

pub type LastFrame = Arc<Mutex<Option<HeldFrame>>>;

/// Signalement d'une nouvelle frame ; la texture elle-même est lue dans
/// `LastFrame` (gardée jusqu'à l'arrivée de la suivante).
pub struct CapturedFrame {
    /// Horodatage QPC (100 ns) de la composition de la frame.
    pub time_100ns: i64,
}

pub struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    item: GraphicsCaptureItem,
    token: i64,
    closed_token: i64,
    closed: Arc<AtomicBool>,
}

impl Capture {
    /// Démarre la capture de l'écran principal.
    pub fn start_primary<F>(device: &IDirect3DDevice, max_fps: u32, on_frame: F) -> Result<Self>
    where
        F: FnMut(&CapturedFrame) + Send + 'static,
    {
        Self::start(device, resolve(&CaptureTarget::Monitor(String::new()))?, max_fps, None, on_frame)
    }

    /// Démarre la capture de `target` (écran ou fenêtre de jeu, déjà résolue
    /// par [`resolve`]). `on_frame` est
    /// appelé pour chaque nouvelle frame, sur un thread du pool système (jamais
    /// en parallèle avec lui-même : WGC sérialise les événements d'un frame pool).
    pub fn start<F>(
        device: &IDirect3DDevice,
        target: Resolved,
        max_fps: u32,
        keep_last: Option<LastFrame>,
        on_frame: F,
    ) -> Result<Self>
    where
        F: FnMut(&CapturedFrame) + Send + 'static,
    {
        let Resolved { item, hdr: want_hdr, target } = target;
        let size = item.Size()?;
        tracing::info!(w = size.Width, h = size.Height, ?target, hdr = want_hdr, buffers = pool_buffers(), "capture démarrée");

        let (pool, pixel_format, hdr) = if want_hdr {
            match Direct3D11CaptureFramePool::CreateFreeThreaded(
                device,
                DirectXPixelFormat::R16G16B16A16Float,
                pool_buffers(),
                size,
            ) {
                Ok(p) => {
                    tracing::info!("HDR actif sur l'écran capturé : tone-mapping GPU FP16 → SDR BT.709 activé");
                    (p, DirectXPixelFormat::R16G16B16A16Float, true)
                }
                Err(e) => {
                    tracing::warn!("pool WGC FP16 indisponible ({e}), repli SDR 8 bits");
                    let p = Direct3D11CaptureFramePool::CreateFreeThreaded(
                        device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        pool_buffers(),
                        size,
                    )
                    .context("CreateFreeThreaded")?;
                    (p, DirectXPixelFormat::B8G8R8A8UIntNormalized, false)
                }
            }
        } else {
            let p = Direct3D11CaptureFramePool::CreateFreeThreaded(
                device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                pool_buffers(),
                size,
            )
            .context("CreateFreeThreaded")?;
            (p, DirectXPixelFormat::B8G8R8A8UIntNormalized, false)
        };
        let session = pool.CreateCaptureSession(&item)?;

        // Retire la bordure jaune (Windows 11). Exige une autorisation qui, pour
        // une appli non packagée, est accordée sans invite ; non bloquant si refusé.
        if let Err(e) = request_borderless().and_then(|_| session.SetIsBorderRequired(false)) {
            tracing::warn!("bordure de capture non désactivable : {e}");
        }
        // Évite de capturer au-delà du besoin sur un écran > 60 Hz (Win11 24H2+).
        if max_fps > 0 {
            let interval = TimeSpan { duration: 9_000_000 / max_fps as i64 };
            if let Err(e) = session.SetMinUpdateInterval(interval) {
                tracing::debug!("MinUpdateInterval indisponible : {e}");
            }
        }

        let device_for_cb = super::Agile(device.clone());
        let state = Mutex::new((on_frame, size));
        let handler = TypedEventHandler::<Direct3D11CaptureFramePool, windows::core::IInspectable>::new(
            move |pool: Ref<Direct3D11CaptureFramePool>, _| {
                let dev = &device_for_cb; // capture la struct entière (Send), pas le champ
                let Some(pool) = pool.as_ref() else { return Ok(()) };
                let Ok(mut guard) = state.lock() else { return Ok(()) };
                let (cb, last_size) = &mut *guard;
                if let Err(e) = handle_frame(pool, &dev.0, pixel_format, hdr, last_size, keep_last.as_ref(), cb) {
                    tracing::warn!("frame WGC ignorée : {e:#}");
                }
                Ok(())
            },
        );
        let token = pool.FrameArrived(&handler)?;
        // Écran débranché ou fenêtre de jeu fermée : l'élément est fermé et plus
        // aucune frame n'arrivera. Le pipeline s'arrête proprement.
        let closed = Arc::new(AtomicBool::new(false));
        let c2 = closed.clone();
        let closed_token = item.Closed(&TypedEventHandler::<GraphicsCaptureItem, windows::core::IInspectable>::new(
            move |_, _| {
                c2.store(true, Ordering::Relaxed);
                Ok(())
            },
        ))?;
        session.StartCapture().context("StartCapture")?;
        Ok(Self { pool, session, item, token, closed_token, closed })
    }

    /// Vrai si l'écran ou la fenêtre capturée a disparu.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

fn handle_frame<F: FnMut(&CapturedFrame)>(
    pool: &Direct3D11CaptureFramePool,
    device: &IDirect3DDevice,
    pixel_format: DirectXPixelFormat,
    hdr: bool,
    last_size: &mut SizeInt32,
    keep_last: Option<&LastFrame>,
    cb: &mut F,
) -> Result<()> {
    let frame = pool.TryGetNextFrame()?;
    let content = frame.ContentSize()?;
    if content.Width != last_size.Width || content.Height != last_size.Height {
        tracing::info!(w = content.Width, h = content.Height, "taille de capture modifiée");
        *last_size = content;
        pool.Recreate(device, pixel_format, pool_buffers(), content)?;
        return Ok(());
    }
    let time = frame.SystemRelativeTime()?.duration;
    let surface = frame.Surface()?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
    // SAFETY: la surface WGC est une texture D3D11 du device partagé ; on obtient
    // une référence COM comptée, valide au moins jusqu'à la fermeture de `frame`.
    let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
    let captured = CapturedFrame { time_100ns: time };
    match keep_last {
        Some(slot) => {
            // Publiée AVANT le callback : quand celui-ci signale une nouvelle
            // image, `keep_last` la contient déjà.
            if let Ok(mut s) = slot.lock() {
                *s = Some(HeldFrame {
                    frame,
                    texture,
                    width: content.Width as u32,
                    height: content.Height as u32,
                    hdr,
                });
            }
            cb(&captured);
        }
        None => {
            cb(&captured);
            frame.Close()?;
        }
    }
    Ok(())
}

/// Cible de capture résolue une seule fois (élément WGC + état HDR de son
/// écran) : sa taille sert à dimensionner le pipeline, puis elle est passée à
/// [`Capture::start`] sans réénumérer les écrans ni réinterroger le HDR.
pub struct Resolved {
    item: GraphicsCaptureItem,
    pub hdr: bool,
    target: CaptureTarget,
}

impl Resolved {
    /// Taille actuelle (pixels physiques).
    pub fn size(&self) -> Result<(u32, u32)> {
        let s = self.item.Size()?;
        Ok((s.Width as u32, s.Height as u32))
    }
}

pub fn resolve(target: &CaptureTarget) -> Result<Resolved> {
    let (item, hdr) = capture_item(target)?;
    Ok(Resolved { item, hdr, target: target.clone() })
}

/// Un écran branché, pour le choix dans les paramètres.
#[derive(Clone, Debug)]
pub struct MonitorDesc {
    /// Nom de périphérique stable tant que le branchement ne change pas (`\\.\DISPLAY1`).
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    /// HDR activé dans Windows pour cet écran (tone-mapping GPU automatique).
    pub hdr: bool,
}

fn enum_monitors() -> Vec<(HMONITOR, MonitorDesc)> {
    unsafe extern "system" fn cb(h: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        // SAFETY: `data` est le &mut Vec passé à EnumDisplayMonitors ci-dessous,
        // vivant pendant toute l'énumération (appel synchrone).
        let out = unsafe { &mut *(data.0 as *mut Vec<(HMONITOR, MonitorDesc)>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: MONITORINFOEXW commence par MONITORINFO ; cbSize annonce la
        // taille étendue, l'API remplit alors aussi szDevice.
        if unsafe { GetMonitorInfoW(h, &mut info as *mut _ as *mut MONITORINFO) }.as_bool() {
            let r = info.monitorInfo.rcMonitor;
            let len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
            out.push((
                h,
                MonitorDesc {
                    name: String::from_utf16_lossy(&info.szDevice[..len]),
                    width: (r.right - r.left).max(0) as u32,
                    height: (r.bottom - r.top).max(0) as u32,
                    primary: info.monitorInfo.dwFlags & 1 != 0, // MONITORINFOF_PRIMARY
                    hdr: false,
                },
            ));
        }
        BOOL(1)
    }
    let mut out: Vec<(HMONITOR, MonitorDesc)> = Vec::new();
    // SAFETY: rappel synchrone ; le pointeur reste valide pendant l'appel.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut out as *mut _ as isize)) };
    out
}

/// Noms des écrans en mode HDR (espace colorimétrique ST.2084 / BT.2020).
pub fn hdr_monitor_names() -> Vec<String> {
    dxgi_outputs().into_iter().filter(|(_, hdr)| *hdr).map(|(n, _)| n).collect()
}

/// Sorties DXGI : (nom de périphérique, HDR actif).
fn dxgi_outputs() -> Vec<(String, bool)> {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput6};
    let mut out = Vec::new();
    // SAFETY: énumération DXGI en lecture seule ; interfaces relâchées en fin de portée.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return out };
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut o = 0;
            while let Ok(output) = adapter.EnumOutputs(o) {
                if let Ok(desc) = output.cast::<IDXGIOutput6>().and_then(|o6| o6.GetDesc1()) {
                    let n = desc.DeviceName.iter().position(|&c| c == 0).unwrap_or(32);
                    let hdr = desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                    out.push((String::from_utf16_lossy(&desc.DeviceName[..n]), hdr));
                }
                o += 1;
            }
            a += 1;
        }
    }
    out
}

/// Écrans branchés, l'écran principal en premier.
pub fn monitors() -> Vec<MonitorDesc> {
    let hdr = hdr_monitor_names();
    let mut v: Vec<MonitorDesc> = enum_monitors()
        .into_iter()
        .map(|(_, mut d)| {
            d.hdr = hdr.iter().any(|n| n.eq_ignore_ascii_case(&d.name));
            d
        })
        .collect();
    v.sort_by_key(|d| (!d.primary, d.name.clone()));
    v
}

fn monitor_is_hdr(hmon: HMONITOR) -> bool {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: MONITORINFOEXW commence par MONITORINFO ; cbSize annonce la taille étendue.
    if !unsafe { GetMonitorInfoW(hmon, &mut info as *mut _ as *mut MONITORINFO) }.as_bool() {
        return false;
    }
    let len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
    let name = String::from_utf16_lossy(&info.szDevice[..len]);
    hdr_monitor_names().iter().any(|n| n.eq_ignore_ascii_case(&name))
}

fn capture_item(target: &CaptureTarget) -> Result<(GraphicsCaptureItem, bool)> {
    match target {
        CaptureTarget::Monitor(name) => {
            let found = (!name.is_empty())
                .then(|| enum_monitors().into_iter().find(|(_, d)| d.name.eq_ignore_ascii_case(name)).map(|(h, _)| h))
                .flatten();
            if !name.is_empty() && found.is_none() {
                tracing::warn!(name, "écran introuvable : écran principal utilisé");
            }
            // SAFETY: FFI sans pointeur ; renvoie toujours un moniteur avec ce drapeau.
            let hmon = found.unwrap_or_else(|| unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) });
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            // SAFETY: HMONITOR valide obtenu juste au-dessus.
            let item = unsafe { interop.CreateForMonitor(hmon) }.context("CreateForMonitor")?;
            Ok((item, monitor_is_hdr(hmon)))
        }
        CaptureTarget::Window(hwnd_raw) => {
            let hwnd = HWND(*hwnd_raw as *mut _);
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            // SAFETY: HWND fourni par le détecteur de jeu ; WinRT renvoie une erreur si la fenêtre n'existe plus.
            let item = unsafe { interop.CreateForWindow(hwnd) }.context("CreateForWindow")?;
            // SAFETY: MonitorFromWindow renvoie toujours un moniteur valide avec MONITOR_DEFAULTTONEAREST.
            let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            Ok((item, monitor_is_hdr(hmon)))
        }
    }
}

fn request_borderless() -> windows::core::Result<()> {
    GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)?.join()?;
    Ok(())
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.token);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

#[cfg(test)]
mod tests {
    /// Chaque écran Windows doit être retrouvé côté DXGI sous le même nom,
    /// sinon la détection HDR ne pourrait jamais rien signaler.
    #[test]
    fn dxgi_names_match_monitors() {
        let outs = super::dxgi_outputs();
        for m in super::monitors() {
            assert!(outs.iter().any(|(n, _)| n.eq_ignore_ascii_case(&m.name)), "{} absent de DXGI : {outs:?}", m.name);
        }
    }
}
