//! Encodeur AAC-LC via le MFT « Microsoft AAC Audio Encoder » (synchrone,
//! logiciel : ~0,1 % CPU pour du stéréo 48 kHz).

use anyhow::{Context, Result};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

use super::mf::sample_bytes;
use crate::audio_mix::{CHANNELS, RATE};

pub struct AacFrame {
    pub data: std::sync::Arc<[u8]>,
    pub pts: i64,
    pub duration: i64,
}

pub struct AacEncoder {
    transform: IMFTransform,
    out_size: u32,
}

impl AacEncoder {
    /// `bitrate` en bit/s : 96 000, 128 000, 160 000 ou 192 000.
    pub fn new(bitrate: u32) -> Result<Self> {
        // SAFETY: appels COM séquentiels sur des objets créés ici.
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER).context("MFT AAC")?;
            let block = (CHANNELS * 2) as u32;
            let inp = MFCreateMediaType()?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            inp.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            inp.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            inp.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE as u32)?;
            inp.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS as u32)?;
            inp.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block)?;
            inp.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE as u32 * block)?;
            transform.SetInputType(0, &inp, 0).context("AAC SetInputType")?;

            let out = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE as u32)?;
            out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS as u32)?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate / 8)?;
            out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // trames AAC brutes (pas d'ADTS)
            out.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?; // AAC-LC
            transform.SetOutputType(0, &out, 0).context("AAC SetOutputType")?;

            let info = transform.GetOutputStreamInfo(0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self { transform, out_size: info.cbSize.max(8192) })
        }
    }

    /// AudioSpecificConfig AAC-LC (ISO 14496-3) : type 2, 48 kHz (index 3), 2 canaux.
    pub fn audio_specific_config() -> Vec<u8> {
        let (aot, freq_idx, ch) = (2u16, 3u16, CHANNELS as u16);
        let v = (aot << 11) | (freq_idx << 7) | (ch << 3);
        v.to_be_bytes().to_vec()
    }

    /// Encode des trames PCM (i16 stéréo) horodatées `pts` (100 ns).
    pub fn encode(&mut self, pcm: &[i16], pts: i64, out: &mut Vec<AacFrame>) -> Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        let bytes = pcm.len() * 2;
        let frames = (pcm.len() / CHANNELS) as i64;
        // SAFETY: on copie `bytes` octets dans un buffer MF d'au moins cette
        // taille, entre Lock et Unlock.
        unsafe {
            let buf = MFCreateMemoryBuffer(bytes as u32)?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, ptr, bytes);
            buf.Unlock()?;
            buf.SetCurrentLength(bytes as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(frames * crate::clock::TICKS_PER_SEC / RATE)?;
            self.transform.ProcessInput(0, &sample, 0).context("AAC ProcessInput")?;
        }
        self.drain_output(out)
    }

    fn drain_output(&mut self, out: &mut Vec<AacFrame>) -> Result<()> {
        loop {
            // SAFETY: voir H264Encoder::pull (mêmes règles pour les ManuallyDrop).
            unsafe {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(self.out_size)?)?;
                let mut db = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(s)),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0;
                let r = self.transform.ProcessOutput(0, &mut db, &mut status);
                let sample = std::mem::ManuallyDrop::take(&mut db[0].pSample);
                drop(std::mem::ManuallyDrop::take(&mut db[0].pEvents));
                match r {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(e).context("AAC ProcessOutput"),
                }
                if let Some(s) = sample {
                    let data = sample_bytes(&s)?;
                    if !data.is_empty() {
                        out.push(AacFrame {
                            data,
                            pts: s.GetSampleTime().unwrap_or(0),
                            duration: s.GetSampleDuration().unwrap_or(1024 * crate::clock::TICKS_PER_SEC / RATE),
                        });
                    }
                }
            }
        }
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        // SAFETY: fin de flux.
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) };
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn asc_48k_stereo() {
        assert_eq!(super::AacEncoder::audio_specific_config(), vec![0x11, 0x90]);
    }
}
