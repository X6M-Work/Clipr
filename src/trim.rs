//! Découpe sans réencodage d'un clip MP4 (H.264 / HEVC / AV1 + AAC) :
//! - simple `[début, fin)` ou multi-segments (couper des temps morts au milieu) ;
//! - sélection des pistes audio (Tout, Jeu seul sans micro, Micro seul, Muet).

use std::path::{Path, PathBuf};

use anyhow::{ensure, Result};

use crate::mux::demux::demux;
use crate::mux::mp4::{write_mp4, AudioTrack, MuxStats, VideoTrack};
use crate::packet::Packet;
use crate::ringbuf::Snapshot;

const TICKS: f64 = 10_000_000.0;

/// Choix des pistes audio lors d'un export sans réencodage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioMode {
    /// Conserve toutes les pistes audio telles qu'enregistrées.
    All,
    /// Garde uniquement le son du jeu / système (retire complètement le micro).
    GameOnly,
    /// Garde uniquement la piste « micro seul ».
    MicOnly,
    /// Supprime toutes les pistes audio (clip muet).
    Mute,
}

/// Calcule les segments conservés dans `[start_s, end_s)` après retrait des zones
/// coupées `cuts` (triées et fusionnées automatiquement).
pub fn kept_segments(start_s: f64, end_s: f64, cuts: &[(f64, f64)]) -> Vec<(f64, f64)> {
    if end_s <= start_s + 0.05 {
        return Vec::new();
    }
    let mut clamped: Vec<(f64, f64)> = cuts
        .iter()
        .map(|&(a, b)| (a.min(b).clamp(start_s, end_s), a.max(b).clamp(start_s, end_s)))
        .filter(|&(a, b)| b - a > 0.05)
        .collect();
    clamped.sort_by(|x, y| x.0.total_cmp(&y.0));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (a, b) in clamped {
        if let Some(last) = merged.last_mut() {
            if a <= last.1 + 0.02 {
                last.1 = last.1.max(b);
                continue;
            }
        }
        merged.push((a, b));
    }
    let mut out = Vec::new();
    let mut cur = start_s;
    for (ca, cb) in merged {
        if ca > cur + 0.05 {
            out.push((cur, ca));
        }
        cur = cur.max(cb);
    }
    if end_s > cur + 0.05 {
        out.push((cur, end_s));
    }
    out
}

/// Écrit l'extrait [start_s, end_s) de `src` dans `dst` en gardant l'audio d'origine.
pub fn trim(src: &Path, dst: &Path, start_s: f64, end_s: f64) -> Result<MuxStats> {
    trim_with_audio(src, dst, start_s, end_s, AudioMode::All)
}

/// Écrit l'extrait [start_s, end_s) de `src` dans `dst` selon `audio_mode`.
pub fn trim_with_audio(src: &Path, dst: &Path, start_s: f64, end_s: f64, audio_mode: AudioMode) -> Result<MuxStats> {
    trim_segments(src, dst, &[(start_s, end_s)], audio_mode)
}

/// Assemble sans réencodage un ou plusieurs segments `[start_s, end_s)` de `src`
/// bout à bout dans `dst` (couper au milieu / multi-trim).
pub fn trim_segments(
    src: &Path,
    dst: &Path,
    segments: &[(f64, f64)],
    audio_mode: AudioMode,
) -> Result<MuxStats> {
    ensure!(!segments.is_empty(), "nothing left to export");
    for &(a, b) in segments {
        ensure!(b > a, "end must be after start");
    }
    let d = demux(src)?;
    if has_b_frames(&d.video) {
        ensure!(
            segments.len() == 1,
            "multi-segment cut requires a clip without B-frames (native Clipr clip)"
        );
        return reencode(src, dst, segments[0].0, segments[0].1, d.duration);
    }

    let mut out_video: Vec<Packet> = Vec::new();
    let mut out_audio: Vec<Packet> = Vec::new();
    let mut out_game: Vec<Packet> = Vec::new();
    let mut out_mic: Vec<Packet> = Vec::new();
    let mut cursor: i64 = 0;

    for &(seg_start_s, seg_end_s) in segments {
        let (start, end) = ((seg_start_s * TICKS) as i64, (seg_end_s * TICKS) as i64);
        let first_key = d.video.iter().rposition(|p| p.key && p.pts <= start).unwrap_or(0);
        let seg_v: Vec<&Packet> = d.video[first_key..].iter().take_while(|p| p.pts < end).collect();
        if seg_v.is_empty() {
            continue;
        }
        let seg_start = seg_v[0].pts;
        let last = seg_v[seg_v.len() - 1];
        let seg_span = (last.pts + last.duration - seg_start).max(1);
        let seg_end = seg_start + seg_span;

        for p in seg_v {
            out_video.push(Packet {
                data: p.data.clone(),
                pts: cursor + (p.pts - seg_start),
                duration: p.duration,
                key: p.key,
            });
        }
        append_rebased_audio(&d.audio, seg_start, seg_end, cursor, &mut out_audio);
        append_rebased_audio(&d.game, seg_start, seg_end, cursor, &mut out_game);
        append_rebased_audio(&d.mic, seg_start, seg_end, cursor, &mut out_mic);
        cursor += seg_span;
    }

    ensure!(!out_video.is_empty(), "empty trim");
    let (audio, game, mic) = select_audio_tracks(&out_audio, &out_game, &out_mic, audio_mode)?;
    let at = (!audio.is_empty() && !d.audio_asc.is_empty()).then(|| AudioTrack {
        sample_rate: d.audio_rate,
        channels: d.audio_channels,
        asc: d.audio_asc.clone(),
        priming: 0,
        bitrate: 160_000,
    });
    write_mp4(
        dst,
        &Snapshot { video: out_video, audio, game, mic },
        &VideoTrack { width: d.width, height: d.height, skip: 0, codec: d.codec },
        at.as_ref(),
    )
}

fn append_rebased_audio(src: &[Packet], seg_start: i64, seg_end: i64, cursor: i64, dst: &mut Vec<Packet>) {
    let min_pts = dst.last().map_or(i64::MIN, |p| p.pts + p.duration / 2);
    for a in src.iter().filter(|a| a.pts + a.duration > seg_start && a.pts < seg_end) {
        let pts = cursor + (a.pts - seg_start);
        if pts >= min_pts {
            dst.push(Packet { data: a.data.clone(), pts, duration: a.duration, key: true });
        }
    }
}

fn select_audio_tracks(
    audio: &[Packet],
    game: &[Packet],
    mic: &[Packet],
    mode: AudioMode,
) -> Result<(Vec<Packet>, Vec<Packet>, Vec<Packet>)> {
    match mode {
        AudioMode::All => Ok((audio.to_vec(), game.to_vec(), mic.to_vec())),
        AudioMode::GameOnly => {
            ensure!(!game.is_empty(), "this clip has no separate game audio track");
            Ok((game.to_vec(), Vec::new(), Vec::new()))
        }
        AudioMode::MicOnly => {
            ensure!(!mic.is_empty(), "this clip has no separate microphone track");
            Ok((mic.to_vec(), Vec::new(), Vec::new()))
        }
        AudioMode::Mute => Ok((Vec::new(), Vec::new(), Vec::new())),
    }
}

/// Images B : horodatages de présentation non croissants dans l'ordre de décodage.
fn has_b_frames(video: &[Packet]) -> bool {
    video.windows(2).any(|w| w[1].pts < w[0].pts)
}

fn reencode(src: &Path, dst: &Path, start_s: f64, end_s: f64, duration: i64) -> Result<MuxStats> {
    let total_s = (duration as f64 / TICKS).max(0.1);
    let end_s = end_s.min(total_s);
    ensure!(end_s > start_s, "empty trim");
    let src_bytes = std::fs::metadata(src)?.len();
    let target = (src_bytes as f64 * (end_s - start_s) / total_s * 1.15) as u64;
    tracing::info!(start_s, end_s, target, "extrait avec images B : réencodage");
    let _com = crate::sys::com::ComGuard::init_mta()?;
    let _mf = crate::sys::com::MfGuard::start()?;
    let st = crate::sys::transcode::compress(src, dst, start_s, end_s, target.max(200_000), &|_| true)?;
    let frames = ((end_s - start_s) * st.fps as f64).round() as usize;
    Ok(MuxStats { video_frames: frames, audio_frames: 0, duration_s: end_s - start_s, bytes: st.bytes })
}

/// « Clip.mp4 » → « Clip_trim.mp4 » (puis _trim_2, …) dans le même dossier.
pub fn output_path(src: &Path) -> PathBuf {
    output_path_with_suffix(src, "trim")
}

/// « Clip.mp4 » → « Clip_<suffix>.mp4 » (puis _<suffix>_2, …).
pub fn output_path_with_suffix(src: &Path, suffix: &str) -> PathBuf {
    let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "clip".into());
    let dir = src.parent().unwrap_or(Path::new("."));
    let mut p = dir.join(format!("{stem}_{suffix}.mp4"));
    let mut i = 2;
    while p.exists() {
        p = dir.join(format!("{stem}_{suffix}_{i}.mp4"));
        i += 1;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VideoCodec;

    #[test]
    fn detects_b_frames() {
        let p = |pts| Packet { data: vec![0].into(), pts, duration: 1, key: false };
        assert!(!has_b_frames(&[p(0), p(1), p(2)]));
        assert!(has_b_frames(&[p(0), p(3), p(1), p(2)]));
    }

    #[test]
    fn kept_segments_subtracts_and_merges_cuts() {
        assert_eq!(kept_segments(0.0, 10.0, &[]), vec![(0.0, 10.0)]);
        assert_eq!(kept_segments(0.0, 10.0, &[(3.0, 6.0)]), vec![(0.0, 3.0), (6.0, 10.0)]);
        // Coupes qui se chevauchent + ordre inversé
        assert_eq!(kept_segments(1.0, 10.0, &[(5.0, 7.0), (4.0, 6.0)]), vec![(1.0, 4.0), (7.0, 10.0)]);
        // Coupe recouvrant tout le segment
        assert!(kept_segments(2.0, 5.0, &[(0.0, 8.0)]).is_empty());
    }

    #[test]
    fn multi_segment_stitch_cuts_middle_cleanly() {
        let s = TICKS as i64;
        // 3 secondes à 30 fps (images-clés à 0s, 1s, 2s)
        let video: Vec<Packet> = (0..90)
            .map(|i| {
                let mut d = Vec::new();
                if i % 30 == 0 {
                    d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
                }
                d.extend_from_slice(&[0, 0, 0, 1, if i % 30 == 0 { 0x65 } else { 0x41 }, i as u8 | 1, 0x80]);
                Packet { data: d.into(), pts: i * s / 30, duration: s / 30, key: i % 30 == 0 }
            })
            .collect();
        let ad = 1024 * s / 48_000;
        let audio: Vec<Packet> = (0..140)
            .map(|i| Packet { data: vec![0x21, i as u8].into(), pts: i * ad, duration: ad, key: true })
            .collect();
        let src = std::env::temp_dir().join(format!("clipr_multi_src_{}.mp4", std::process::id()));
        let dst = std::env::temp_dir().join(format!("clipr_multi_dst_{}.mp4", std::process::id()));
        let at = AudioTrack { sample_rate: 48_000, channels: 2, asc: vec![0x11, 0x90], priming: 0, bitrate: 160_000 };
        write_mp4(
            &src,
            &Snapshot { video, audio, ..Default::default() },
            &VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 },
            Some(&at),
        )
        .unwrap();

        let segs = kept_segments(0.0, 3.0, &[(1.0, 2.0)]);
        assert_eq!(segs, vec![(0.0, 1.0), (2.0, 3.0)]);
        let st = trim_segments(&src, &dst, &segs, AudioMode::All).unwrap();
        let out = demux(&dst).unwrap();
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);

        assert_eq!(st.video_frames, 60);
        assert!((st.duration_s - 2.0).abs() < 0.05);
        assert!(out.video.windows(2).all(|w| w[1].pts > w[0].pts), "PTS vidéo strictement croissants");
        assert!(out.audio.windows(2).all(|w| w[1].pts > w[0].pts), "PTS audio strictement croissants");
    }

    #[test]
    fn audio_mode_selects_tracks() {
        let a = vec![Packet { data: vec![1].into(), pts: 0, duration: 1, key: true }];
        let g = vec![Packet { data: vec![2].into(), pts: 0, duration: 1, key: true }];
        let m = vec![Packet { data: vec![3].into(), pts: 0, duration: 1, key: true }];
        let (o1, o2, o3) = select_audio_tracks(&a, &g, &m, AudioMode::All).unwrap();
        assert_eq!((o1.len(), o2.len(), o3.len()), (1, 1, 1));
        let (o1, o2, o3) = select_audio_tracks(&a, &g, &m, AudioMode::GameOnly).unwrap();
        assert_eq!(o1[0].data[0], 2);
        assert!(o2.is_empty() && o3.is_empty());
        assert!(select_audio_tracks(&a, &[], &m, AudioMode::GameOnly).is_err());
        let (o1, o2, o3) = select_audio_tracks(&a, &g, &m, AudioMode::MicOnly).unwrap();
        assert_eq!(o1[0].data[0], 3);
        assert!(o2.is_empty() && o3.is_empty());
        assert!(select_audio_tracks(&a, &g, &[], AudioMode::MicOnly).is_err());
        let (o1, o2, o3) = select_audio_tracks(&a, &g, &m, AudioMode::Mute).unwrap();
        assert!(o1.is_empty() && o2.is_empty() && o3.is_empty());
    }
}
