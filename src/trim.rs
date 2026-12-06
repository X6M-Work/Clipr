//! Découpe sans réencodage d'un clip MP4 (H.264 / HEVC / AV1 + AAC) :
//! - simple `[début, fin)` ou multi-segments (couper des temps morts au milieu) ;
//! - sélection des pistes audio (Tout, Jeu seul sans micro, Micro seul, Muet).

use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};

use crate::mux::demux::{demux, demux_window};
use crate::mux::mp4::{write_mp4_chaptered, AudioTrack, MuxStats, VideoTrack};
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
    // Lit seulement l'index et la portion couverte par les segments.
    let lo = segments.iter().map(|s| s.0).fold(f64::INFINITY, f64::min);
    let hi = segments.iter().map(|s| s.1).fold(f64::NEG_INFINITY, f64::max);
    let d = demux_window(src, Some(((lo * TICKS) as i64, (hi * TICKS) as i64)))?;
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
    let src_chapters = crate::mux::demux::chapters(src);
    let mut out_chapters: Vec<(i64, String)> = Vec::new();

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
        rebase_chapters(&src_chapters, seg_start, seg_end, cursor, &mut out_chapters);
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
    write_mp4_chaptered(
        dst,
        &Snapshot { video: out_video, audio, game, mic, pins: Vec::new() },
        &VideoTrack { width: d.width, height: d.height, skip: 0, codec: d.codec },
        at.as_ref(),
        &out_chapters,
    )
}

/// Taille cumulée maximale des clips à fusionner : ils sont lus en mémoire.
const MERGE_MAX_BYTES: u64 = 1_000_000_000;

/// Fusionne sans réencodage des clips bout à bout, dans l'ordre donné, dans
/// `dst`. Ils doivent avoir le même codec, la même définition et le même
/// format audio (clips Clipr, sans images B). Chaque clip devient un chapitre
/// à son nom ; les pistes jeu / micro séparées sont gardées si tous les clips
/// les ont.
pub fn merge(srcs: &[PathBuf], dst: &Path) -> Result<MuxStats> {
    ensure!(srcs.len() >= 2, "select at least two clips to merge");
    let total: u64 = srcs.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
    ensure!(
        total <= MERGE_MAX_BYTES,
        "clips too large to merge ({:.1} GB, at most {} GB)",
        total as f64 / 1e9,
        MERGE_MAX_BYTES / 1_000_000_000
    );
    let name = |p: &Path| p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut parts = Vec::with_capacity(srcs.len());
    for p in srcs {
        let d = demux(p).with_context(|| format!("“{}”", name(p)))?;
        ensure!(!d.video.is_empty(), "“{}” has no video", name(p));
        ensure!(!has_b_frames(&d.video), "“{}” has B-frames: only clips recorded by Clipr can be merged", name(p));
        // Chapitres propres au clip (session avec signets) : gardés dans le sien.
        let inner = crate::mux::demux::chapters(p);
        parts.push((name(p), d, inner));
    }
    let first = &parts[0].1;
    let has_audio = |d: &crate::mux::demux::Demuxed| !d.audio.is_empty() && !d.audio_asc.is_empty();
    for (n, d, _) in &parts[1..] {
        ensure!(
            d.codec == first.codec && (d.width, d.height) == (first.width, first.height),
            "“{n}” is {}x{} {:?}, not {}x{} {:?}: only clips with the same resolution and codec can be merged",
            d.width,
            d.height,
            d.codec,
            first.width,
            first.height,
            first.codec
        );
        // Le MP4 ne garde que les paramètres de décodage du 1er clip (SPS/PPS
        // retirés des images) : les autres doivent avoir exactement les mêmes.
        ensure!(
            decoder_config(d) == decoder_config(first),
            "“{n}” was recorded with different video settings (bitrate, frame rate or encoder): it can't be joined without re-encoding"
        );
        ensure!(
            has_audio(d) == has_audio(first)
                && (!has_audio(d) || (d.audio_rate, d.audio_channels, &d.audio_asc) == (first.audio_rate, first.audio_channels, &first.audio_asc)),
            "“{n}” has a different audio format"
        );
    }
    let separate = parts.iter().all(|(_, d, _)| !d.game.is_empty() && !d.mic.is_empty());

    let (mut video, mut audio, mut game, mut mic) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut chapters: Vec<(i64, String)> = Vec::new();
    let mut cursor: i64 = 0;
    for (n, d, inner) in &parts {
        // Une image-clé en tête, sinon les premières images ne se décodent pas.
        let Some(k) = d.video.iter().position(|p| p.key) else { continue };
        let start = d.video[k].pts;
        let last = &d.video[d.video.len() - 1];
        let span = (last.pts + last.duration - start).max(1);
        chapters.push((cursor, n.clone()));
        merged_inner_chapters(inner, start, start + span, cursor, n, &mut chapters);
        for p in &d.video[k..] {
            video.push(Packet { data: p.data.clone(), pts: cursor + (p.pts - start), duration: p.duration, key: p.key });
        }
        append_rebased_audio(&d.audio, start, start + span, cursor, &mut audio);
        if separate {
            append_rebased_audio(&d.game, start, start + span, cursor, &mut game);
            append_rebased_audio(&d.mic, start, start + span, cursor, &mut mic);
        }
        cursor += span;
    }
    ensure!(!video.is_empty(), "nothing to merge");
    let at = has_audio(first).then(|| AudioTrack {
        sample_rate: first.audio_rate,
        channels: first.audio_channels,
        asc: first.audio_asc.clone(),
        priming: 0,
        bitrate: 160_000,
    });
    write_mp4_chaptered(
        dst,
        &Snapshot { video, audio, game, mic, pins: Vec::new() },
        &VideoTrack { width: first.width, height: first.height, skip: 0, codec: first.codec },
        at.as_ref(),
        &chapters,
    )
}

/// Paramètres de décodage de la 1re image-clé : SPS + PPS (H.264), VPS + SPS +
/// PPS (HEVC) ou Sequence Header (AV1).
fn decoder_config(d: &crate::mux::demux::Demuxed) -> Option<Vec<u8>> {
    use crate::config::VideoCodec;
    use crate::mux::avc;
    let k = d.video.iter().find(|p| p.key)?;
    match d.codec {
        VideoCodec::H264 => avc::param_sets(&k.data).map(|(sps, pps)| [sps, pps].concat()),
        VideoCodec::Hevc => avc::hevc_param_sets(&k.data).map(|(vps, sps, pps)| [vps, sps, pps].concat()),
        VideoCodec::Av1 => avc::av1_sequence_header(&k.data),
    }
}

/// Reporte les chapitres de la source sur un segment conservé : le chapitre
/// en cours au début du segment y commence, les suivants gardent leur écart.
fn rebase_chapters(src: &[(f64, String)], seg_start: i64, seg_end: i64, cursor: i64, dst: &mut Vec<(i64, String)>) {
    let at = |t: f64| (t * TICKS) as i64;
    let current = src.iter().rposition(|c| at(c.0) <= seg_start);
    for (i, (t, name)) in src.iter().enumerate() {
        let t = at(*t);
        let pts = if Some(i) == current {
            cursor
        } else if t > seg_start && t < seg_end {
            cursor + (t - seg_start)
        } else {
            continue;
        };
        if dst.last().is_none_or(|l| l.1 != *name) {
            dst.push((pts, name.clone()));
        }
    }
}

/// Chapitres d'un clip fusionné qui commencent après son début : « clip · chapitre ».
fn merged_inner_chapters(src: &[(f64, String)], start: i64, end: i64, cursor: i64, clip: &str, dst: &mut Vec<(i64, String)>) {
    for (t, title) in src {
        let t = (*t * TICKS) as i64;
        if t > start && t < end {
            dst.push((cursor + (t - start), format!("{clip} · {title}")));
        }
    }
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

/// Exporte chaque chapitre (hors « Start » synthétique ; seulement les
/// « Bookmark N » avec `bookmarks_only`, les clips existant déjà en fichiers)
/// en clip sans perte : du début du chapitre au suivant. Renvoie les fichiers
/// créés, dans l'ordre.
pub fn export_chapters(src: &Path, chapters: &[(f64, String)], duration: f64, bookmarks_only: bool) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for (i, (start, name)) in chapters.iter().enumerate() {
        if i == 0 && *start <= 0.0 && name == "Start" || bookmarks_only && !name.starts_with("Bookmark ") {
            continue;
        }
        let end = chapters.get(i + 1).map_or(duration, |c| c.0.min(duration));
        if end - start < 0.5 {
            continue;
        }
        let suffix: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
        let dst = output_path_with_suffix(src, &suffix);
        match trim_segments(src, &dst, &[(*start, end)], AudioMode::All) {
            Ok(_) => out.push(dst),
            Err(e) => {
                // Les chapitres déjà exportés restent : on signale où ça a cassé.
                return Err(e.context(format!("chapter “{name}” ({} exported before it)", out.len())));
            }
        }
    }
    ensure!(!out.is_empty(), "no chapter to export");
    Ok(out)
}

/// « Clip.mp4 » → « Clip_<suffix>.mp4 » (puis _<suffix>_2, …) ; même
/// extension que la source (« Shot.png » → « Shot_crop.png »).
pub fn output_path_with_suffix(src: &Path, suffix: &str) -> PathBuf {
    let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "clip".into());
    let ext = src.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_else(|| "mp4".into());
    let dir = src.parent().unwrap_or(Path::new("."));
    let mut p = dir.join(format!("{stem}_{suffix}.{ext}"));
    let mut i = 2;
    while p.exists() {
        p = dir.join(format!("{stem}_{suffix}_{i}.{ext}"));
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
    fn trim_keeps_session_chapters() {
        let s = TICKS as i64;
        // 10 s à 30 fps, une image-clé par seconde ; repères à 2 s et 6 s.
        let video: Vec<Packet> = (0..300)
            .map(|i| {
                let mut d = Vec::new();
                if i % 30 == 0 {
                    d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
                }
                d.extend_from_slice(&[0, 0, 0, 1, if i % 30 == 0 { 0x65 } else { 0x41 }, 1, 0x80]);
                Packet { data: d.into(), pts: i * s / 30, duration: s / 30, key: i % 30 == 0 }
            })
            .collect();
        let src = crate::paths::test_output_dir().join(format!("clipr_ch_src_{}.mp4", std::process::id()));
        let dst = crate::paths::test_output_dir().join(format!("clipr_ch_dst_{}.mp4", std::process::id()));
        crate::mux::mp4::write_mp4_chaptered(
            &src,
            &Snapshot { video, ..Default::default() },
            &VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 },
            None,
            &[(2 * s, "Clip 1".into()), (6 * s, "Clip 2".into())],
        )
        .unwrap();
        let src_ch = crate::mux::demux::chapters(&src);
        // Garde 3–5 s (dans « Clip 1 ») puis 7–9 s (dans « Clip 2 »).
        trim_segments(&src, &dst, &[(3.0, 5.0), (7.0, 9.0)], AudioMode::All).unwrap();
        let ch = crate::mux::demux::chapters(&dst);
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);
        let names: Vec<&str> = src_ch.iter().map(|c| c.1.as_str()).collect();
        assert_eq!(names, ["Start", "Clip 1", "Clip 2"]);
        assert_eq!(ch.iter().map(|c| c.1.as_str()).collect::<Vec<_>>(), ["Clip 1", "Clip 2"]);
        assert!(ch[0].0.abs() < 1e-6 && (ch[1].0 - 2.0).abs() < 1e-6, "{ch:?}");
    }

    #[test]
    fn merges_clips_with_a_chapter_each() {
        let s = TICKS as i64;
        let clip = |secs: i64, level: u8| -> Snapshot {
            let video = (0..secs * 30)
                .map(|i| {
                    let mut d = Vec::new();
                    if i % 30 == 0 {
                        d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, level, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
                    }
                    d.extend_from_slice(&[0, 0, 0, 1, if i % 30 == 0 { 0x65 } else { 0x41 }, 1, 0x80]);
                    Packet { data: d.into(), pts: i * s / 30, duration: s / 30, key: i % 30 == 0 }
                })
                .collect();
            Snapshot { video, ..Default::default() }
        };
        let dir = crate::paths::test_output_dir().join(format!("merge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write_marked = |name: &str, secs: i64, w: u32, level: u8, marks: &[(i64, String)]| {
            let p = dir.join(name);
            write_mp4_chaptered(&p, &clip(secs, level), &VideoTrack { width: w, height: 360, skip: 0, codec: VideoCodec::H264 }, None, marks)
                .unwrap();
            p
        };
        let write = |name: &str, secs: i64, w: u32, level: u8| write_marked(name, secs, w, level, &[]);
        let a = write("VALORANT_2026-01-01_00-00-00.mp4", 2, 640, 40);
        let b = write_marked("ace.mp4", 3, 640, 40, &[(0, "Start".into()), (s * 3 / 2, "Bookmark 1".into())]);
        let odd = write("odd.mp4", 1, 1280, 40);
        let other_sps = write("other.mp4", 1, 640, 41);
        let dst = dir.join("merged.mp4");
        let st = merge(&[a.clone(), b.clone()], &dst).unwrap();
        let d = demux(&dst).unwrap();
        let ch = crate::mux::demux::chapters(&dst);
        let err = merge(&[a.clone(), odd], &dir.join("bad.mp4")).err().map(|e| e.to_string()).unwrap_or_default();
        let one = merge(std::slice::from_ref(&a), &dir.join("one.mp4")).is_err();
        let sps_err = merge(&[a.clone(), other_sps], &dir.join("bad2.mp4")).err().map(|e| e.to_string()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!((st.duration_s - 5.0).abs() < 0.05, "{}", st.duration_s);
        assert_eq!(d.video.len(), 150);
        assert!(d.video.windows(2).all(|w| w[1].pts > w[0].pts), "horodatages croissants");
        assert!(d.video[60].key && d.video[60].pts == 2 * s, "2e clip sur une image-clé à 2 s");
        assert_eq!(ch.iter().map(|c| c.1.as_str()).collect::<Vec<_>>(), ["VALORANT_2026-01-01_00-00-00", "ace", "ace · Bookmark 1"]);
        assert!((ch[1].0 - 2.0).abs() < 1e-6, "{ch:?}");
        assert!((ch[2].0 - 3.5).abs() < 1e-6, "signet du 2e clip décalé de 2 s : {ch:?}");
        assert!(err.contains("same resolution"), "{err}");
        assert!(one);
        assert!(sps_err.contains("different video settings"), "{sps_err}");
    }

    #[test]
    fn exports_each_chapter() {
        let s = TICKS as i64;
        let video: Vec<Packet> = (0..300)
            .map(|i| {
                let mut d = Vec::new();
                if i % 30 == 0 {
                    d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAB, 0, 0, 0, 1, 0x68, 0xCE, 0x3C]);
                }
                d.extend_from_slice(&[0, 0, 0, 1, if i % 30 == 0 { 0x65 } else { 0x41 }, 1, 0x80]);
                Packet { data: d.into(), pts: i * s / 30, duration: s / 30, key: i % 30 == 0 }
            })
            .collect();
        let dir = crate::paths::test_output_dir().join(format!("chapters-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("Clipr_Session.mp4");
        crate::mux::mp4::write_mp4(
            &src,
            &Snapshot { video, ..Default::default() },
            &VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 },
            None,
        )
        .unwrap();
        let ch: Vec<(f64, String)> =
            [(0.0, "Start"), (2.0, "Clip 1"), (6.0, "Bookmark 1")].iter().map(|&(t, n)| (t, n.to_string())).collect();
        let only = export_chapters(&src, &ch, 10.0, true).unwrap();
        let only_name = only[0].file_name().unwrap().to_string_lossy().into_owned();
        std::fs::remove_file(&only[0]).unwrap();
        assert_eq!((only.len(), only_name.as_str()), (1, "Clipr_Session_Bookmark_1.mp4"));
        let files = export_chapters(&src, &ch, 10.0, false).unwrap();
        let names: Vec<String> = files.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        let durs: Vec<f64> = files.iter().map(|p| crate::mux::demux::video_duration_s(p).unwrap()).collect();
        let inner: Vec<usize> = files.iter().map(|p| crate::mux::demux::chapters(p).len()).collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(names, ["Clipr_Session_Clip_1.mp4", "Clipr_Session_Bookmark_1.mp4"]);
        assert!((durs[0] - 4.0).abs() < 0.05 && (durs[1] - 4.0).abs() < 0.05, "{durs:?}");
        assert_eq!(inner, [0, 0], "un seul chapitre à 0 : pas de chapitres dans l'extrait");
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
        crate::mux::mp4::write_mp4(
            &src,
            &Snapshot { video, audio, ..Default::default() },
            &VideoTrack { width: 640, height: 360, skip: 0, codec: VideoCodec::H264 },
            Some(&at),
        )
        .unwrap();

        let segs = kept_segments(0.0, 3.0, &[(1.0, 2.0)]);
        assert_eq!(segs, vec![(0.0, 1.0), (2.0, 3.0)]);
        let st = trim_segments(&src, &dst, &segs, AudioMode::All).unwrap();
        let out = crate::mux::demux::demux(&dst).unwrap();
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
