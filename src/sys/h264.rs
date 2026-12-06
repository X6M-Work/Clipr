//! Encodeur vidéo matériel (H.264, HEVC/H.265 ou AV1) via MFT Media Foundation.
//!
//! Points d'interop non évidents :
//! - Les MFT matériels sont **asynchrones** : il faut les déverrouiller
//!   (`MF_TRANSFORM_ASYNC_UNLOCK`) puis piloter par événements
//!   (`METransformNeedInput` / `METransformHaveOutput`).
//! - Le MFT reçoit notre device D3D11 via `MFT_MESSAGE_SET_D3D_MANAGER` : il
//!   lit directement nos textures NV12 (zéro copie CPU).
//! - Les réglages (GOP, débit, B-frames, basse latence) passent par `ICodecAPI`
//!   et doivent être posés **avant** les types de média.
//! - Si HEVC ou AV1 échoue à l'ouverture (pilote/GPU non compatible), repli
//!   automatique sur H.264.

use anyhow::{bail, Context, Result};
use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Foundation::VARIANT_TRUE;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};

use super::mf::{sample_bytes, video_type};
use crate::config::VideoCodec;

/// GUID Media Foundation standard pour AV1 (FourCC `AV01`).
const MF_VIDEO_FORMAT_AV1: GUID = GUID::from_values(
    u32::from_le_bytes(*b"AV01"),
    0x0000,
    0x0010,
    [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
);

fn codec_subtype(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MF_VIDEO_FORMAT_AV1,
    }
}

/// Codecs vidéo matériels effectivement détectés sur ce PC.
pub fn available_hw_codecs() -> Vec<VideoCodec> {
    [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1]
        .into_iter()
        .filter(|&c| find_hw_encoder(c).is_ok())
        .collect()
}

#[derive(Clone, Copy, Debug)]
pub struct H264Config {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub codec: VideoCodec,
}

pub enum EncEvent {
    NeedInput,
    HaveOutput,
    DrainComplete,
    Other,
}

pub struct EncodedFrame {
    pub data: std::sync::Arc<[u8]>,
    pub pts: i64,
    pub duration: i64,
    pub key: bool,
}

pub struct H264Encoder {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    provides_samples: bool,
    out_buf_size: u32,
    /// Sample de sortie réutilisé quand c'est Clipr qui les fournit (évite un
    /// buffer d'au moins 1 Mio alloué puis libéré à chaque image encodée).
    spare: std::sync::Mutex<Option<IMFSample>>,
    codec_api: Option<ICodecAPI>,
    pub name: String,
    pub codec: VideoCodec,
}

impl H264Encoder {
    pub fn new(mgr: &IMFDXGIDeviceManager, cfg: H264Config) -> Result<Self> {
        match Self::open_codec(mgr, cfg) {
            Ok(enc) => Ok(enc),
            Err(e) if cfg.codec != VideoCodec::H264 => {
                tracing::warn!(codec = ?cfg.codec, "encodeur matériel indisponible ({e:#}), repli sur H.264");
                Self::open_codec(mgr, H264Config { codec: VideoCodec::H264, ..cfg })
            }
            Err(e) => Err(e),
        }
    }

    fn open_codec(mgr: &IMFDXGIDeviceManager, cfg: H264Config) -> Result<Self> {
        let (activate, name) = find_hw_encoder(cfg.codec)?;
        tracing::info!(%name, codec = ?cfg.codec, "encodeur vidéo matériel trouvé");
        // SAFETY: appels COM séquentiels sur des objets valides de ce thread MTA.
        unsafe {
            let transform: IMFTransform = activate.ActivateObject().context("ActivateObject")?;
            let attrs = transform.GetAttributes()?;
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            let events: IMFMediaEventGenerator = transform.cast().context("MFT non asynchrone ?")?;

            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
                .context("SET_D3D_MANAGER (le MFT refuse notre device)")?;

            configure_codec(&transform, cfg);

            let subtype = codec_subtype(cfg.codec);
            let out = video_type(&subtype, cfg.width, cfg.height, cfg.fps)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate)?;
            match cfg.codec {
                VideoCodec::H264 => {
                    let _ = out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32);
                }
                VideoCodec::Hevc => {
                    // eAVEncH265VProfile_Main_420_8 = 1
                    let _ = out.SetUINT32(&MF_MT_MPEG2_PROFILE, 1);
                }
                VideoCodec::Av1 => {}
            }
            if let Err(e) = transform.SetOutputType(0, &out, 0) {
                if cfg.codec != VideoCodec::H264 {
                    // Certains MFT HEVC/AV1 refusent le profil explicite : réessai sans MF_MT_MPEG2_PROFILE.
                    let out_plain = video_type(&subtype, cfg.width, cfg.height, cfg.fps)?;
                    out_plain.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate)?;
                    transform
                        .SetOutputType(0, &out_plain, 0)
                        .with_context(|| format!("SetOutputType {:?} ({e})", cfg.codec))?;
                } else {
                    return Err(e).context("SetOutputType H.264");
                }
            }

            let inp = video_type(&MFVideoFormat_NV12, cfg.width, cfg.height, cfg.fps)?;
            transform.SetInputType(0, &inp, 0).context("SetInputType NV12")?;

            let info = transform.GetOutputStreamInfo(0)?;
            let provides_samples = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)
                != 0;

            tracing::debug!(provides_samples, flags = info.dwFlags, out_buf = info.cbSize, "tampons de sortie de l'encodeur");
            transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let codec_api = transform.cast::<ICodecAPI>().ok();
            Ok(Self {
                transform,
                events,
                provides_samples,
                out_buf_size: info.cbSize.max(1 << 20),
                spare: std::sync::Mutex::new(None),
                codec_api,
                name,
                codec: cfg.codec,
            })
        }
    }

    /// Attend (bloquant) le prochain événement du MFT.
    pub fn next_event(&self) -> Result<EncEvent> {
        // SAFETY: appel COM bloquant sur le générateur d'événements du MFT.
        let ev = unsafe { self.events.GetEvent(MF_EVENT_FLAG_NONE) }.context("GetEvent")?;
        // SAFETY: idem.
        let t = unsafe { ev.GetType()? };
        let status = unsafe { ev.GetStatus()? };
        if status.is_err() {
            bail!("événement d'erreur du MFT : {status:?}");
        }
        Ok(match MF_EVENT_TYPE(t as i32) {
            METransformNeedInput => EncEvent::NeedInput,
            METransformHaveOutput => EncEvent::HaveOutput,
            METransformDrainComplete => EncEvent::DrainComplete,
            _ => EncEvent::Other,
        })
    }

    /// Demande que la prochaine image soumise soit une image-clé ; faux si
    /// l'encodeur refuse le réglage.
    pub fn force_key(&self) -> bool {
        let Some(api) = &self.codec_api else { return false };
        // SAFETY: VARIANT local valide pendant l'appel ; le MFT copie la valeur.
        unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &var_u32(1)) }.is_ok()
    }

    pub fn push(&self, sample: &IMFSample) -> Result<()> {
        // SAFETY: le sample est valide ; le MFT prend sa propre référence.
        unsafe { self.transform.ProcessInput(0, sample, 0) }.context("ProcessInput")
    }

    /// Récupère une image encodée (à appeler sur `HaveOutput`).
    pub fn pull(&self) -> Result<Option<EncodedFrame>> {
        // SAFETY: MFT_OUTPUT_DATA_BUFFER contient des ManuallyDrop : on reprend
        // explicitement le sample et la collection d'événements pour les libérer.
        unsafe {
            let provided = if self.provides_samples {
                None
            } else {
                let spare = self.spare.lock().unwrap_or_else(|p| p.into_inner()).take();
                match spare {
                    Some(s) => {
                        // Attributs (CleanPoint…) et longueur de l'image précédente effacés.
                        s.DeleteAllItems()?;
                        s.GetBufferByIndex(0)?.SetCurrentLength(0)?;
                        Some(s)
                    }
                    None => {
                        let s = MFCreateSample()?;
                        s.AddBuffer(&MFCreateMemoryBuffer(self.out_buf_size)?)?;
                        Some(s)
                    }
                }
            };
            let mut buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let r = self.transform.ProcessOutput(0, &mut buf, &mut status);
            let sample = std::mem::ManuallyDrop::take(&mut buf[0].pSample);
            drop(std::mem::ManuallyDrop::take(&mut buf[0].pEvents));
            match r {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let t = self.transform.GetOutputAvailableType(0, 0)?;
                    self.transform.SetOutputType(0, &t, 0)?;
                    tracing::debug!("changement de type de sortie de l'encodeur");
                    return Ok(None);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) => return Err(e).context("ProcessOutput"),
            }
            let Some(sample) = sample else { return Ok(None) };
            let pts = sample.GetSampleTime().unwrap_or(0);
            let duration = sample.GetSampleDuration().unwrap_or(0);
            let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let data = sample_bytes(&sample)?; // copie : le sample peut resservir
            if !self.provides_samples && sample.GetBufferCount().is_ok_and(|n| n == 1) {
                *self.spare.lock().unwrap_or_else(|p| p.into_inner()) = Some(sample);
            }
            Ok(Some(EncodedFrame { data, pts, duration, key }))
        }
    }

    /// Demande au MFT de vider son pipeline ; finit par `DrainComplete`.
    pub fn drain(&self) -> Result<()> {
        // SAFETY: messages MFT sans paramètre.
        unsafe {
            self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        Ok(())
    }
}

impl Drop for H264Encoder {
    fn drop(&mut self) {
        // SAFETY: fin de flux puis détachement du device manager et arrêt du MFT.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            if let Ok(s) = self.transform.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
        }
    }
}

fn find_hw_encoder(codec: VideoCodec) -> Result<(IMFActivate, String)> {
    let out = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: codec_subtype(codec) };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: MFTEnumEx alloue un tableau de `count` pointeurs que l'on reprend
    // un par un (take) puis libère avec CoTaskMemFree.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&out),
            &mut list,
            &mut count,
        )
        .context("MFTEnumEx")?;
        let mut items: Vec<IMFActivate> = Vec::new();
        if !list.is_null() {
            for i in 0..count as usize {
                if let Some(a) = (*list.add(i)).take() {
                    items.push(a);
                }
            }
            CoTaskMemFree(Some(list as *const _));
        }
        let first = items
            .into_iter()
            .next()
            .with_context(|| format!("aucun encodeur matériel {} trouvé sur ce GPU", codec.short_name()))?;
        let mut name = PWSTR::null();
        let mut len = 0u32;
        let label = if first.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut len).is_ok() {
            let s = name.to_string().unwrap_or_default();
            CoTaskMemFree(Some(name.0 as *const _));
            s
        } else {
            "inconnu".into()
        };
        Ok((first, label))
    }
}

fn var_u32(v: u32) -> VARIANT {
    let mut var = VARIANT::default();
    // SAFETY: écriture du discriminant et du champ correspondant de l'union.
    unsafe {
        (*var.Anonymous.Anonymous).vt = VT_UI4;
        (*var.Anonymous.Anonymous).Anonymous.ulVal = v;
    }
    var
}

fn var_bool(b: bool) -> VARIANT {
    let mut var = VARIANT::default();
    // SAFETY: idem var_u32.
    unsafe {
        (*var.Anonymous.Anonymous).vt = VT_BOOL;
        (*var.Anonymous.Anonymous).Anonymous.boolVal =
            if b { VARIANT_TRUE } else { windows::Win32::Foundation::VARIANT_FALSE };
    }
    var
}

fn configure_codec(transform: &IMFTransform, cfg: H264Config) {
    let Ok(codec) = transform.cast::<ICodecAPI>() else {
        tracing::warn!("ICodecAPI indisponible : réglages par défaut de l'encodeur");
        return;
    };
    let set = |name: &str, api: &GUID, v: VARIANT| {
        // SAFETY: `v` vit pendant l'appel ; le MFT copie la valeur.
        match unsafe { codec.SetValue(api, &v) } {
            Ok(()) => tracing::info!("encodeur : {name} appliqué"),
            Err(e) => tracing::warn!("encodeur : {name} refusé ({e})"),
        }
    };
    set(
        "débit VBR plafonné",
        &CODECAPI_AVEncCommonRateControlMode,
        var_u32(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32),
    );
    set("débit moyen", &CODECAPI_AVEncCommonMeanBitRate, var_u32(cfg.bitrate));
    set("débit max", &CODECAPI_AVEncCommonMaxBitRate, var_u32(cfg.bitrate.saturating_mul(3) / 2));
    set("GOP 1 s", &CODECAPI_AVEncMPVGOPSize, var_u32(cfg.fps));
    set("0 B-frame", &CODECAPI_AVEncMPVDefaultBPictureCount, var_u32(0));
    set("basse latence", &CODECAPI_AVLowLatencyMode, var_bool(true));
    // CLIPR_QVS=0..100 : essai d'un autre compromis (0 = vitesse, 100 = qualité).
    let qvs = std::env::var("CLIPR_QVS").ok().and_then(|v| v.parse::<u32>().ok()).map_or(33, |v| v.min(100));
    set("qualité/vitesse", &CODECAPI_AVEncCommonQualityVsSpeed, var_u32(qvs));
}
