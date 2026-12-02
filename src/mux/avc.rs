//! Outils bitstream vidéo pour le muxage MP4 :
//! - H.264 (AVC) : Annex B → AVCC (`avcC`)
//! - HEVC (H.265) : Annex B → HVCC (`hvcC`)
//! - AV1 : OBU brut → `av1C`

use std::io::{self, Write};

pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;
pub const NAL_AUD: u8 = 9;

pub const HEVC_VPS: u8 = 32;
pub const HEVC_SPS: u8 = 33;
pub const HEVC_PPS: u8 = 34;
pub const HEVC_AUD: u8 = 35;

/// Itère sur les NAL d'un flux Annex B (H.264 ou HEVC, sans code de démarrage).
pub fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut pos = find_start(data, 0).map(|(_, end)| end);
    std::iter::from_fn(move || {
        let start = pos?;
        let (nal_end, next) = match find_start(data, start) {
            Some((s, e)) => (s, Some(e)),
            None => (data.len(), None),
        };
        pos = next;
        // Les zéros finaux appartiennent au code de démarrage suivant (00 00 00 01).
        let mut end = nal_end;
        while end > start && data[end - 1] == 0 {
            end -= 1;
        }
        Some(&data[start..end])
    })
    .filter(|n| !n.is_empty())
}

/// Cherche `00 00 01` à partir de `from` ; renvoie (début, fin) du code.
fn find_start(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i + 2] > 1 {
            i += 3; // saut rapide : aucun code ne peut finir avant
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            return Some((i, i + 3));
        } else {
            i += 1;
        }
    }
    None
}

// ---------------------------------------------------------------------------
// H.264 (AVC)

pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| b & 0x1f)
}

/// NAL conservés dans les échantillons MP4 H.264.
fn keep(nal: &[u8]) -> bool {
    !matches!(nal_type(nal), NAL_SPS | NAL_PPS | NAL_AUD)
}

/// Taille de l'échantillon H.264 une fois converti en AVCC.
pub fn avcc_size(annexb: &[u8]) -> usize {
    nal_units(annexb).filter(|n| keep(n)).map(|n| 4 + n.len()).sum()
}

/// Écrit l'échantillon H.264 converti en AVCC (préfixes de longueur 32 bits).
pub fn write_avcc<W: Write>(annexb: &[u8], w: &mut W) -> io::Result<()> {
    for n in nal_units(annexb).filter(|n| keep(n)) {
        w.write_all(&(n.len() as u32).to_be_bytes())?;
        w.write_all(n)?;
    }
    Ok(())
}

/// Premier couple SPS/PPS H.264 trouvé.
pub fn param_sets(annexb: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut sps = None;
    let mut pps = None;
    for n in nal_units(annexb) {
        match nal_type(n) {
            NAL_SPS if sps.is_none() => sps = Some(n.to_vec()),
            NAL_PPS if pps.is_none() => pps = Some(n.to_vec()),
            _ => {}
        }
    }
    Some((sps?, pps?))
}

/// Contenu de la boîte `avcC` (AVCDecoderConfigurationRecord, ISO 14496-15).
pub fn avcc_record(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let profile = sps.get(1).copied().unwrap_or(100);
    let mut v = vec![
        1,
        profile,
        sps.get(2).copied().unwrap_or(0),
        sps.get(3).copied().unwrap_or(40),
        0xFF, // longueurs de NAL sur 4 octets
        0xE1, // 1 SPS
    ];
    v.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    v.extend_from_slice(sps);
    v.push(1);
    v.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    v.extend_from_slice(pps);
    if matches!(profile, 100 | 110 | 122 | 144) {
        // Extension High : 4:2:0, 8 bits, aucun SPS étendu.
        v.extend_from_slice(&[0xFC | 1, 0xF8, 0xF8, 0]);
    }
    v
}

// ---------------------------------------------------------------------------
// HEVC (H.265)

pub fn hevc_nal_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| (b >> 1) & 0x3f)
}

fn hevc_keep(nal: &[u8]) -> bool {
    !matches!(hevc_nal_type(nal), HEVC_VPS | HEVC_SPS | HEVC_PPS | HEVC_AUD)
}

/// Taille de l'échantillon HEVC une fois converti en HVCC (longueurs 32 bits).
pub fn hvcc_size(annexb: &[u8]) -> usize {
    nal_units(annexb).filter(|n| hevc_keep(n)).map(|n| 4 + n.len()).sum()
}

/// Écrit l'échantillon HEVC converti en HVCC (longueurs 32 bits).
pub fn write_hvcc<W: Write>(annexb: &[u8], w: &mut W) -> io::Result<()> {
    for n in nal_units(annexb).filter(|n| hevc_keep(n)) {
        w.write_all(&(n.len() as u32).to_be_bytes())?;
        w.write_all(n)?;
    }
    Ok(())
}

/// Premier triplet VPS/SPS/PPS HEVC trouvé.
pub fn hevc_param_sets(annexb: &[u8]) -> Option<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let mut vps = None;
    let mut sps = None;
    let mut pps = None;
    for n in nal_units(annexb) {
        match hevc_nal_type(n) {
            HEVC_VPS if vps.is_none() => vps = Some(n.to_vec()),
            HEVC_SPS if sps.is_none() => sps = Some(n.to_vec()),
            HEVC_PPS if pps.is_none() => pps = Some(n.to_vec()),
            _ => {}
        }
    }
    Some((vps?, sps?, pps?))
}

/// Retire les octets d'anti-émulation (`00 00 03` → `00 00`) d'une NAL HEVC.
fn strip_epb(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0u8;
    for &b in nal {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
    }
    out
}

/// Contenu de la boîte `hvcC` (HEVCDecoderConfigurationRecord, ISO 14496-15).
pub fn hvcc_record(vps: &[u8], sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let rbsp = strip_epb(sps);
    // Dans le SPS HEVC : 2 octets d'en-tête NAL, 1 octet (vps_id:4 | max_sub_layers-1:3 | nesting:1),
    // puis 12 octets de profile_tier_level général (profile/tier, compat[4], constraint[6], level).
    let (max_sub_layers_m1, temporal_nesting) = rbsp
        .get(2)
        .map_or((0u8, 1u8), |&b| ((b >> 1) & 0x07, b & 0x01));
    let mut ptl = [0u8; 12];
    if rbsp.len() >= 15 {
        ptl.copy_from_slice(&rbsp[3..15]);
    } else {
        ptl[0] = 1; // Main profile
        ptl[1] = 0x60; // compat Main
        ptl[11] = 120; // Level 4.0
    }

    let mut v = Vec::with_capacity(23 + 15 + vps.len() + sps.len() + pps.len());
    v.push(1); // configurationVersion
    v.extend_from_slice(&ptl);
    v.extend_from_slice(&[0xF0, 0x00]); // min_spatial_segmentation_idc = 0
    v.push(0xFC); // parallelismType = 0
    v.push(0xFC | 1); // chromaFormat = 1 (4:2:0)
    v.push(0xF8); // bitDepthLumaMinus8 = 0 (8-bit)
    v.push(0xF8); // bitDepthChromaMinus8 = 0 (8-bit)
    v.extend_from_slice(&[0x00, 0x00]); // avgFrameRate = 0
    // constantFrameRate=0, numTemporalLayers=max_sub_layers_m1+1, temporalIdNested, lengthSizeMinusOne=3
    let num_layers = (max_sub_layers_m1 + 1).min(7);
    v.push((num_layers << 3) | ((temporal_nesting & 1) << 2) | 3);
    v.push(3); // numOfArrays (VPS, SPS, PPS)
    for (nt, data) in [(HEVC_VPS, vps), (HEVC_SPS, sps), (HEVC_PPS, pps)] {
        v.push(0x80 | nt); // array_completeness=1 | nal_unit_type
        v.extend_from_slice(&1u16.to_be_bytes());
        v.extend_from_slice(&(data.len() as u16).to_be_bytes());
        v.extend_from_slice(data);
    }
    v
}

// ---------------------------------------------------------------------------
// AV1 (OBU / av1C)

/// Extrait le premier OBU Sequence Header (`obu_type == 1`) d'une frame clé AV1.
pub fn av1_sequence_header(data: &[u8]) -> Option<Vec<u8>> {
    let mut p = 0usize;
    while p < data.len() {
        let start = p;
        let hdr = data[p];
        let obu_type = (hdr >> 3) & 0x0F;
        let has_ext = (hdr & 0x04) != 0;
        let has_size = (hdr & 0x02) != 0;
        p += 1 + usize::from(has_ext);
        if p > data.len() {
            break;
        }
        let payload_len = if has_size {
            let mut size = 0usize;
            let mut shift = 0u32;
            let mut done = false;
            for _ in 0..8 {
                let &b = data.get(p)?;
                p += 1;
                size |= ((b & 0x7F) as usize) << shift;
                if (b & 0x80) == 0 {
                    done = true;
                    break;
                }
                shift += 7;
            }
            if !done {
                break;
            }
            size
        } else {
            data.len() - p
        };
        let end = p.checked_add(payload_len)?;
        if end > data.len() {
            break;
        }
        if obu_type == 1 {
            return Some(data[start..end].to_vec());
        }
        p = end;
    }
    None
}

/// Contenu de la boîte `av1C` (AV1CodecConfigurationRecord, spec AV1-ISOBMFF).
pub fn av1c_record(seq_hdr_obu: &[u8]) -> Vec<u8> {
    // Localise le début du payload du Sequence Header OBU.
    let payload = if let Some(&hdr) = seq_hdr_obu.first() {
        let mut p = 1 + usize::from((hdr & 0x04) != 0);
        if (hdr & 0x02) != 0 {
            while p < seq_hdr_obu.len() {
                let b = seq_hdr_obu[p];
                p += 1;
                if (b & 0x80) == 0 {
                    break;
                }
            }
        }
        seq_hdr_obu.get(p..).unwrap_or(&[])
    } else {
        &[]
    };

    let read_bits = |bit_off: usize, count: usize| -> Option<u32> {
        let mut val = 0u32;
        for i in 0..count {
            let bi = bit_off + i;
            let byte = *payload.get(bi / 8)?;
            let bit = (byte >> (7 - (bi % 8))) & 1;
            val = (val << 1) | bit as u32;
        }
        Some(val)
    };

    let seq_profile = read_bits(0, 3).unwrap_or(0) as u8;
    let reduced = read_bits(4, 1).unwrap_or(0) == 1;
    let (seq_level_idx_0, seq_tier_0) = if reduced {
        (read_bits(5, 5).unwrap_or(9) as u8, 0u8)
    } else {
        let timing_info = read_bits(5, 1).unwrap_or(1);
        let init_delay = read_bits(6, 1).unwrap_or(1);
        if timing_info == 0 && init_delay == 0 {
            // bits 7..12 = operating_points_cnt_minus_1 (5), bits 12..24 = operating_point_idc[0] (12)
            let lvl = read_bits(24, 5).unwrap_or(9) as u8;
            let tier = if lvl > 7 { read_bits(29, 1).unwrap_or(0) as u8 } else { 0 };
            (lvl, tier)
        } else {
            (9, 0) // Level 4.1 Main
        }
    };

    let mut v = Vec::with_capacity(4 + seq_hdr_obu.len());
    v.push(0x81); // marker=1, version=1
    v.push((seq_profile << 5) | (seq_level_idx_0 & 0x1F));
    // high_bitdepth=0, twelve_bit=0, monochrome=0, chroma_subsampling_x=1, chroma_subsampling_y=1, chroma_sample_pos=0
    v.push(((seq_tier_0 & 1) << 7) | 0x0C);
    v.push(0x00); // initial_presentation_delay_present=0
    v.extend_from_slice(seq_hdr_obu);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_and_converts() {
        let s = [0, 0, 0, 1, 9, 0xF0, 0, 0, 0, 1, 7, 100, 0, 40, 0, 0, 1, 8, 0xCE, 0, 0, 1, 5, 0x88, 0x84];
        let types: Vec<u8> = nal_units(&s).map(nal_type).collect();
        assert_eq!(types, vec![9, 7, 8, 5]);
        let (sps, pps) = param_sets(&s).unwrap();
        assert_eq!(sps, vec![7, 100, 0, 40]);
        assert_eq!(pps, vec![8, 0xCE]);
        let mut out = Vec::new();
        write_avcc(&s, &mut out).unwrap();
        assert_eq!(out, vec![0, 0, 0, 3, 5, 0x88, 0x84]);
        assert_eq!(avcc_size(&s), out.len());
    }

    #[test]
    fn hevc_splits_and_builds_hvcc() {
        // VPS=32 (0x40), SPS=33 (0x42), PPS=34 (0x44), IDR_W_RADL=19 (0x26)
        let mut s = vec![0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01];
        s.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x78]);
        s.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72]);
        s.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x11]);
        let (vps, sps, pps) = hevc_param_sets(&s).unwrap();
        assert_eq!(hevc_nal_type(&vps), HEVC_VPS);
        assert_eq!(hevc_nal_type(&sps), HEVC_SPS);
        assert_eq!(hevc_nal_type(&pps), HEVC_PPS);
        let rec = hvcc_record(&vps, &sps, &pps);
        assert_eq!(rec[0], 1); // version
        assert_eq!(rec[1], 1); // Main profile
        assert_eq!(rec[12], 0x78); // Level 4.0 (120)
        assert_eq!(rec[22], 3); // 3 arrays
        let mut out = Vec::new();
        write_hvcc(&s, &mut out).unwrap();
        assert_eq!(out, vec![0, 0, 0, 4, 0x26, 0x01, 0xAF, 0x11]);
        assert_eq!(hvcc_size(&s), out.len());
    }

    #[test]
    fn av1_extracts_seq_header_and_builds_av1c() {
        // OBU_TEMPORAL_DELIMITER (type=2, has_size=1, len=0) + OBU_SEQUENCE_HEADER (type=1, has_size=1, len=4)
        let td = [0x12u8, 0x00];
        let sh = [0x0Au8, 0x04, 0x08, 0x00, 0x00, 0x48]; // reduced=1, seq_profile=0, seq_level_idx=0
        let frame = [0x32u8, 0x02, 0xAA, 0xBB];
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&td);
        pkt.extend_from_slice(&sh);
        pkt.extend_from_slice(&frame);
        let found = av1_sequence_header(&pkt).unwrap();
        assert_eq!(found, sh);
        let rec = av1c_record(&found);
        assert_eq!(rec[0], 0x81);
        assert_eq!(&rec[4..], &sh);
    }
}
