//! Vérifie un clip avec le lecteur de sources Media Foundation, c'est-à-dire
//! le même démultiplexeur MP4 et les mêmes décodeurs que le lecteur Windows.

use anyhow::{Context, Result};
use windows::core::HSTRING;
use windows::Win32::Media::MediaFoundation::*;

pub struct StreamReport {
    pub samples: u64,
    pub first: i64,
    pub last: i64,
}

/// Décode tout le fichier (vidéo → NV12, audio → PCM). Renvoie
/// (vidéo, audio) ; une erreur de démultiplexage ou de décodage remonte.
pub fn decode_file(path: &std::path::Path) -> Result<(StreamReport, StreamReport)> {
    // SAFETY: appels COM séquentiels sur un lecteur créé ici (thread MTA).
    unsafe {
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None)
            .context("le démultiplexeur MP4 de Windows refuse le fichier")?;
        let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let audio = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
        let vt = MFCreateMediaType()?;
        vt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        vt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader.SetCurrentMediaType(video, None, &vt).context("pas de décodeur H.264 pour ce flux")?;
        let at = MFCreateMediaType()?;
        at.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        at.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        let has_audio = reader.SetCurrentMediaType(audio, None, &at).is_ok();

        let mut reports = [
            StreamReport { samples: 0, first: i64::MAX, last: 0 },
            StreamReport { samples: 0, first: i64::MAX, last: 0 },
        ];
        for (i, stream) in [video, audio].into_iter().enumerate() {
            if i == 1 && !has_audio {
                break;
            }
            loop {
                let mut flags = 0u32;
                let mut ts = 0i64;
                let mut sample = None;
                reader
                    .ReadSample(stream, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))
                    .context("erreur de décodage")?;
                if sample.is_some() {
                    let r = &mut reports[i];
                    r.samples += 1;
                    r.first = r.first.min(ts);
                    r.last = r.last.max(ts);
                }
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    break;
                }
            }
        }
        let [v, a] = reports;
        Ok((v, a))
    }
}
