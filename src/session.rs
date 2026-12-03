//! Enregistrement de session complète (sans limite de RAM du replay buffer) :
//! les paquets déjà encodés (vidéo + audio) sont écrits au fil de l'eau dans
//! un fichier spool temporaire sur disque, puis muxés en MP4 faststart en deux
//! passes sans charger la session en mémoire.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::VideoCodec;
use crate::mux::avc;
use crate::mux::mp4::{AudioTrack, MuxStats, VideoTrack};
use crate::packet::Packet;

pub const TRACK_VIDEO: u8 = 0;
pub const TRACK_AUDIO: u8 = 1;
pub const TRACK_GAME: u8 = 2;
pub const TRACK_MIC: u8 = 3;

/// Écrit les paquets encodés directement sur disque pendant une session longue.
pub struct SessionSpool {
    path: PathBuf,
    writer: BufWriter<File>,
    started_video: bool,
    first_video_pts: i64,
    pub video_frames: usize,
}

impl SessionSpool {
    pub fn create(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let path = dir.join(format!(".clipr-session-{}-{ts}.part", std::process::id()));
        let file = File::create(&path).with_context(|| format!("création du spool {}", path.display()))?;
        Ok(Self {
            path,
            writer: BufWriter::with_capacity(512 << 10, file),
            started_video: false,
            first_video_pts: 0,
            video_frames: 0,
        })
    }

    pub fn push_video(&mut self, p: &Packet) {
        if !self.started_video {
            if !p.key {
                return;
            }
            self.started_video = true;
            self.first_video_pts = p.pts;
        }
        if self.write_record(TRACK_VIDEO, p).is_ok() {
            self.video_frames += 1;
        }
    }

    pub fn push_audio(&mut self, track: u8, p: &Packet) {
        if !self.started_video || p.pts + p.duration <= self.first_video_pts {
            return;
        }
        let _ = self.write_record(track, p);
    }

    fn write_record(&mut self, track: u8, p: &Packet) -> std::io::Result<()> {
        let mut hdr = [0u8; 22];
        hdr[0] = track;
        hdr[1] = u8::from(p.key);
        hdr[2..10].copy_from_slice(&p.pts.to_le_bytes());
        hdr[10..18].copy_from_slice(&p.duration.to_le_bytes());
        hdr[18..22].copy_from_slice(&(p.data.len() as u32).to_le_bytes());
        self.writer.write_all(&hdr)?;
        self.writer.write_all(&p.data)
    }

    pub fn finish(mut self) -> Result<PathBuf> {
        self.writer.flush().context("flush du spool de session")?;
        Ok(self.path)
    }
}

/// Index compact d'un paquet sur disque (32 octets/trame → < 8 Mo RAM pour 1 h à 60 fps).
pub struct SpoolEntry {
    pub file_offset: u64,
    pub raw_len: u32,
    pub mp4_size: u32,
    pub pts: i64,
    pub duration: i64,
    pub key: bool,
}

/// Muxe un fichier spool en MP4 faststart en deux passes, puis supprime le spool.
pub fn mux_spool_to_mp4(
    spool_path: &Path,
    dst: &Path,
    vt: &VideoTrack,
    at: Option<&AudioTrack>,
) -> Result<MuxStats> {
    let result = mux_spool_inner(spool_path, dst, vt, at);
    let _ = std::fs::remove_file(spool_path);
    result
}

fn mux_spool_inner(
    spool_path: &Path,
    dst: &Path,
    vt: &VideoTrack,
    at: Option<&AudioTrack>,
) -> Result<MuxStats> {
    let mut reader = BufReader::with_capacity(512 << 10, File::open(spool_path).context("ouverture du spool")?);
    let mut video: Vec<SpoolEntry> = Vec::new();
    let mut audio: Vec<SpoolEntry> = Vec::new();
    let mut game: Vec<SpoolEntry> = Vec::new();
    let mut mic: Vec<SpoolEntry> = Vec::new();
    let mut first_key_data: Option<Vec<u8>> = None;
    let mut scratch: Vec<u8> = Vec::new();
    let mut pos: u64 = 0;

    // Passe 1 : lecture séquentielle des en-têtes (et calcul des tailles AVCC/HVCC).
    loop {
        let mut hdr = [0u8; 22];
        match reader.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e).context("lecture du spool"),
        }
        let track = hdr[0];
        let key = hdr[1] != 0;
        let pts = i64::from_le_bytes(hdr[2..10].try_into().unwrap());
        let duration = i64::from_le_bytes(hdr[10..18].try_into().unwrap());
        let raw_len = u32::from_le_bytes(hdr[18..22].try_into().unwrap());
        let payload_offset = pos + 22;

        let mp4_size = if track == TRACK_VIDEO {
            scratch.resize(raw_len as usize, 0);
            if reader.read_exact(&mut scratch).is_err() {
                break;
            }
            if first_key_data.is_none() && key {
                first_key_data = Some(scratch.clone());
            }
            match vt.codec {
                VideoCodec::H264 => avc::avcc_size(&scratch) as u32,
                VideoCodec::Hevc => avc::hvcc_size(&scratch) as u32,
                VideoCodec::Av1 => raw_len,
            }
        } else {
            if reader.seek(SeekFrom::Current(raw_len as i64)).is_err() {
                break;
            }
            raw_len
        };
        pos = payload_offset + raw_len as u64;

        let entry = SpoolEntry { file_offset: payload_offset, raw_len, mp4_size, pts, duration, key };
        match track {
            TRACK_VIDEO => video.push(entry),
            TRACK_AUDIO => audio.push(entry),
            TRACK_GAME => game.push(entry),
            TRACK_MIC => mic.push(entry),
            _ => {}
        }
    }

    let first_key = first_key_data.context("aucune image-clé enregistrée dans la session")?;
    crate::mux::mp4::write_mp4_from_spool(spool_path, dst, &first_key, &video, &audio, &game, &mic, vt, at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mux::demux::demux;

    #[test]
    fn spool_roundtrip_to_valid_mp4() {
        let dir = std::env::temp_dir().join(format!("clipr-spool-test-{}", std::process::id()));
        let mut spool = SessionSpool::create(&dir).unwrap();
        let s = 10_000_000i64;
        for i in 0..60i64 {
            let mut d = Vec::new();
            if i % 30 == 0 {
                d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
            }
            d.extend_from_slice(&[0, 0, 0, 1, if i % 30 == 0 { 0x65 } else { 0x41 }, i as u8 | 1, 0x80]);
            spool.push_video(&Packet { data: d.into(), pts: i * s / 30, duration: s / 30, key: i % 30 == 0 });
        }
        let ad = 1024 * s / 48_000;
        for i in 0..90i64 {
            spool.push_audio(TRACK_AUDIO, &Packet { data: vec![0x21, i as u8].into(), pts: i * ad, duration: ad, key: true });
        }
        let spool_path = spool.finish().unwrap();
        let dst = dir.join("session.mp4");
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 160_000 };
        let st = mux_spool_to_mp4(
            &spool_path,
            &dst,
            &VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 },
            Some(&at),
        )
        .unwrap();
        assert!(!spool_path.exists(), "spool supprimé après muxage");
        let d = demux(&dst).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(st.video_frames, 60);
        assert_eq!(d.video.len(), 60);
        assert_eq!(d.audio.len(), 90);
    }
}
