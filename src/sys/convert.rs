//! Conversion BGRA → NV12 sur le GPU avec `ID3D11VideoProcessor`.
//!
//! Choisi plutôt que le Video Processor MFT : appel synchrone, pas de
//! négociation de types MF, et on maîtrise les textures. Sur Iris Xe, le
//! travail est fait par le moteur vidéo (VEBOX), pas par les unités 3D du jeu.
//! Le redimensionnement éventuel (capture ≠ sortie) est fait dans le même Blt.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_RATIONAL,
};

use super::d3d::D3d;

const MAX_CACHED_VIEWS: usize = 16;

pub struct Converter {
    ctx: ID3D11DeviceContext,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    in_size: (u32, u32),
    out_size: (u32, u32),
    fps: u32,
    hdr: bool,
    // Les vues sont coûteuses à créer : cache indexé par texture. Les textures
    // WGC et NV12 viennent de petits pools recyclés, le cache reste petit.
    in_views: Vec<(ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    out_views: Vec<(ID3D11Texture2D, u32, ID3D11VideoProcessorOutputView)>,
}

impl Converter {
    pub fn new(d3d: &D3d, in_size: (u32, u32), out_size: (u32, u32), fps: u32, hdr: bool) -> Result<Self> {
        let vdev: ID3D11VideoDevice = d3d.device.cast().context("ID3D11VideoDevice")?;
        let vctx: ID3D11VideoContext = d3d.context.cast().context("ID3D11VideoContext")?;
        let (enumerator, vp) = create_vp(&vdev, &vctx, in_size, out_size, fps, hdr)?;
        Ok(Self { ctx: d3d.context.clone(), vdev, vctx, enumerator, vp, in_size, out_size, fps, hdr, in_views: Vec::new(), out_views: Vec::new() })
    }

    /// Convertit `input` (BGRA SDR ou RGBA16F HDR scRGB) vers la sous-ressource
    /// `out_sub` de `output` (NV12 SDR BT.709). Tout reste sur le GPU.
    pub fn convert(
        &mut self,
        input: &ID3D11Texture2D,
        in_size: (u32, u32),
        hdr: bool,
        output: &ID3D11Texture2D,
        out_sub: u32,
    ) -> Result<()> {
        if in_size != self.in_size || hdr != self.hdr {
            let (e, vp) = create_vp(&self.vdev, &self.vctx, in_size, self.out_size, self.fps, hdr)?;
            self.enumerator = e;
            self.vp = vp;
            self.in_size = in_size;
            self.hdr = hdr;
            self.in_views.clear();
            self.out_views.clear();
        }
        let in_view = self.input_view(input)?;
        let out_view = self.output_view(output, out_sub)?;
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(in_view)),
            ..Default::default()
        };
        let mut streams = [stream];
        // SAFETY: vues et processeur valides, créés sur le même device ; le
        // tableau `streams` vit pendant l'appel.
        let r = unsafe { self.vctx.VideoProcessorBlt(&self.vp, &out_view, 0, &streams) };
        // Libère la référence prise par ManuallyDrop.
        // SAFETY: on reprend exactement la valeur placée ci-dessus, une seule fois.
        unsafe { ManuallyDrop::drop(&mut streams[0].pInputSurface) };
        r.context("VideoProcessorBlt")?;
        // Soumet tout de suite le travail au GPU : sinon D3D11 le garde en
        // tampon et l'encodeur doit attendre (activement) sa fin au ProcessInput.
        // SAFETY: méthode sans argument sur le contexte immédiat (protégé multithread).
        unsafe { self.ctx.Flush() };
        Ok(())
    }

    fn input_view(&mut self, tex: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView> {
        if let Some((_, v)) = self.in_views.iter().find(|(t, _)| t == tex) {
            return Ok(v.clone());
        }
        if self.in_views.len() >= MAX_CACHED_VIEWS {
            self.in_views.clear(); // textures WGC recréées (changement de taille)
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut view = None;
        // SAFETY: `desc` et `view` sont des locaux valides pendant l'appel.
        unsafe { self.vdev.CreateVideoProcessorInputView(tex, &self.enumerator, &desc, Some(&mut view)) }
            .context("CreateVideoProcessorInputView")?;
        let view = view.context("vue d'entrée nulle")?;
        self.in_views.push((tex.clone(), view.clone()));
        Ok(view)
    }

    fn output_view(&mut self, tex: &ID3D11Texture2D, sub: u32) -> Result<ID3D11VideoProcessorOutputView> {
        if let Some((_, _, v)) = self.out_views.iter().find(|(t, s, _)| t == tex && *s == sub) {
            return Ok(v.clone());
        }
        if self.out_views.len() >= MAX_CACHED_VIEWS {
            self.out_views.clear();
        }
        let mut td = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: pointeur de sortie valide.
        unsafe { tex.GetDesc(&mut td) };
        let desc = if td.ArraySize > 1 {
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2DArray: D3D11_TEX2D_ARRAY_VPOV { MipSlice: 0, FirstArraySlice: sub, ArraySize: 1 },
                },
            }
        } else {
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            }
        };
        let mut view = None;
        // SAFETY: idem input_view.
        unsafe { self.vdev.CreateVideoProcessorOutputView(tex, &self.enumerator, &desc, Some(&mut view)) }
            .context("CreateVideoProcessorOutputView")?;
        let view = view.context("vue de sortie nulle")?;
        self.out_views.push((tex.clone(), sub, view.clone()));
        Ok(view)
    }
}

fn create_vp(
    vdev: &ID3D11VideoDevice,
    vctx: &ID3D11VideoContext,
    (iw, ih): (u32, u32),
    (ow, oh): (u32, u32),
    fps: u32,
    hdr: bool,
) -> Result<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)> {
    let rate = DXGI_RATIONAL { Numerator: fps, Denominator: 1 };
    let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: rate,
        InputWidth: iw,
        InputHeight: ih,
        OutputFrameRate: rate,
        OutputWidth: ow,
        OutputHeight: oh,
        // Pas de post-traitement « qualité » : on veut le chemin le plus léger.
        Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
    };
    // SAFETY: appels COM avec des structures locales valides.
    unsafe {
        let enumerator = vdev.CreateVideoProcessorEnumerator(&content).context("CreateVideoProcessorEnumerator")?;
        let vp = vdev.CreateVideoProcessor(&enumerator, 0).context("CreateVideoProcessor")?;
        let src = RECT { left: 0, top: 0, right: iw as i32, bottom: ih as i32 };
        let dst = RECT { left: 0, top: 0, right: ow as i32, bottom: oh as i32 };
        vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src));
        vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst));
        vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&dst));
        vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
        // Espaces colorimétriques explicites :
        // - SDR : RGB plein G2.2 → YUV BT.709 studio (16-235)
        // - HDR : scRGB linéaire FP16 (G1.0, primaires P709, valeurs > 1.0) →
        //         tone-mapping matériel GPU vers YUV BT.709 SDR studio.
        if let Ok(vctx1) = vctx.cast::<ID3D11VideoContext1>() {
            let in_cs = if hdr {
                DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
            } else {
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            };
            vctx1.VideoProcessorSetStreamColorSpace1(&vp, 0, in_cs);
            vctx1.VideoProcessorSetOutputColorSpace1(&vp, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
        }
        Ok((enumerator, vp))
    }
}
