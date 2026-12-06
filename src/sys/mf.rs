//! Outils Media Foundation partagés : device manager DXGI et pool de samples NV12.

use anyhow::{Context, Result};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

use windows::core::{implement, Interface, GUID};
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_VIDEO_ENCODER};
use windows::Win32::Media::MediaFoundation::*;

use super::d3d::D3d;

/// `IMFDXGIDeviceManager` : la façon dont MF partage notre device D3D11 avec
/// le MFT d'encodage et l'allocateur de samples.
pub fn device_manager(d3d: &D3d) -> Result<IMFDXGIDeviceManager> {
    let mut token = 0u32;
    let mut mgr = None;
    // SAFETY: pointeurs de sortie sur des locaux.
    unsafe {
        MFCreateDXGIDeviceManager(&mut token, &mut mgr).context("MFCreateDXGIDeviceManager")?;
        let mgr = mgr.context("device manager nul")?;
        mgr.ResetDevice(&d3d.device, token).context("ResetDevice")?;
        Ok(mgr)
    }
}

pub fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

pub fn video_type(subtype: &GUID, w: u32, h: u32, fps: u32) -> Result<IMFMediaType> {
    // SAFETY: appels COM simples sur un objet créé ici.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(w, h))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        // Même colorimétrie que celle produite par le video processor.
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        Ok(t)
    }
}

/// Pool de textures NV12 enveloppées dans des `IMFSample`.
///
/// L'allocateur MF fournit des samples « suivis » : une texture ne revient dans
/// le pool que lorsque plus personne (nous ou l'encodeur) ne tient le sample.
/// C'est ce qui garantit qu'on n'écrit jamais dans une texture en cours
/// d'encodage, sans synchronisation manuelle.
pub struct Nv12Pool {
    alloc: IMFVideoSampleAllocatorEx,
    usage: Arc<PoolUsage>,
}

/// Occupation du pool (mesure pour dimensionner `max`) : samples sortis et
/// pas encore rendus, pic observé, et refus faute de sample libre.
#[derive(Default)]
pub struct PoolUsage {
    in_use: AtomicI64,
    pub peak: AtomicU64,
    pub empty: AtomicU64,
}

/// Prévenu par l'allocateur chaque fois qu'un sample revient dans le pool.
#[implement(IMFVideoSampleAllocatorNotify)]
struct ReleaseNotify(Arc<PoolUsage>);

impl IMFVideoSampleAllocatorNotify_Impl for ReleaseNotify_Impl {
    fn NotifyRelease(&self) -> windows::core::Result<()> {
        self.0.in_use.fetch_sub(1, Ordering::Relaxed);
        Ok(())
    }
}

pub struct Nv12Frame {
    pub sample: IMFSample,
    pub texture: ID3D11Texture2D,
    pub subresource: u32,
}

impl Nv12Pool {
    pub fn new(mgr: &IMFDXGIDeviceManager, w: u32, h: u32, fps: u32, max: u32) -> Result<Self> {
        // SAFETY: appels COM ; `alloc` reçoit un pointeur d'interface du bon IID.
        unsafe {
            let mut raw = std::ptr::null_mut();
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)
                .context("MFCreateVideoSampleAllocatorEx")?;
            let alloc = IMFVideoSampleAllocatorEx::from_raw(raw);
            alloc.SetDirectXManager(mgr)?;
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 2)?;
            let attrs = attrs.context("attributs nuls")?;
            // RENDER_TARGET : la texture est la cible du VideoProcessorBlt.
            attrs.SetUINT32(&MF_SA_D3D11_BINDFLAGS, (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32)?;
            let t = video_type(&MFVideoFormat_NV12, w, h, fps)?;
            alloc
                .InitializeSampleAllocatorEx(2, max, &attrs, &t)
                .context("InitializeSampleAllocatorEx")?;
            let usage = Arc::new(PoolUsage::default());
            if let Ok(cb) = alloc.cast::<IMFVideoSampleAllocatorCallback>() {
                let notify: IMFVideoSampleAllocatorNotify = ReleaseNotify(usage.clone()).into();
                let _ = cb.SetCallback(&notify);
            }
            Ok(Self { alloc, usage })
        }
    }

    /// Prend un sample libre ; `None` si le pool est vide (encodeur en retard).
    pub fn get(&self) -> Result<Option<Nv12Frame>> {
        // SAFETY: appels COM ; `GetResource` remplit un pointeur du bon IID.
        unsafe {
            let sample = match self.alloc.AllocateSample() {
                Ok(s) => s,
                Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => {
                    self.usage.empty.fetch_add(1, Ordering::Relaxed);
                    return Ok(None);
                }
                Err(e) => return Err(e).context("AllocateSample"),
            };
            let n = self.usage.in_use.fetch_add(1, Ordering::Relaxed) + 1;
            self.usage.peak.fetch_max(n.max(0) as u64, Ordering::Relaxed);
            let buf: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
            let mut raw = std::ptr::null_mut();
            buf.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            let texture = ID3D11Texture2D::from_raw(raw);
            let subresource = buf.GetSubresourceIndex()?;
            Ok(Some(Nv12Frame { sample, texture, subresource }))
        }
    }
}

impl Nv12Pool {
    pub fn usage(&self) -> Arc<PoolUsage> {
        self.usage.clone()
    }
}

impl Drop for Nv12Pool {
    fn drop(&mut self) {
        // SAFETY: libère les textures restantes du pool.
        let _ = unsafe { self.alloc.UninitializeSampleAllocator() };
    }
}

/// Copie le contenu d'un sample compressé (une seule copie, directement dans
/// l'`Arc` stocké par le ring buffer).
pub fn sample_bytes(sample: &IMFSample) -> Result<std::sync::Arc<[u8]>> {
    // SAFETY: Lock/Unlock appariés ; on copie `len` octets depuis le pointeur
    // renvoyé par MF, valide jusqu'à Unlock.
    unsafe {
        let buf = sample.ConvertToContiguousBuffer()?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buf.Lock(&mut ptr, None, Some(&mut len))?;
        let v: std::sync::Arc<[u8]> = std::slice::from_raw_parts(ptr, len as usize).into();
        buf.Unlock()?;
        Ok(v)
    }
}
