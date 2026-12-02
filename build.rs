//! Icône de l'exécutable, sans dépendance ni outil externe (rc.exe) :
//! l'icône est dessinée ici, encodée en ressources Windows (.res, format
//! binaire documenté) et passée telle quelle à l'éditeur de liens MSVC.
//! Tailles 16 à 64 px en DIB 32 bits, 256 px en PNG (non compressé).

use std::io::Write;

#[path = "src/icon.rs"]
mod icon;

const SIZES: [u32; 6] = [16, 24, 32, 48, 64, 256];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/icon.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("clipr_icon.res");
    std::fs::write(&out, res()).unwrap();
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

/// DIB d'icône : BITMAPINFOHEADER (hauteur × 2), pixels BGRA de bas en haut,
/// masque AND 1 bit (ignoré pour 32 bits mais requis).
fn dib(s: u32) -> Vec<u8> {
    let px = icon::image(s, true);
    let mut b = Vec::new();
    for v in [40u32, s, s * 2] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&32u16.to_le_bytes());
    b.extend_from_slice(&[0u8; 24]);
    for y in (0..s).rev() {
        for x in 0..s {
            let [r, g, bl, a] = px[(y * s + x) as usize];
            b.extend_from_slice(&[bl, g, r, a]);
        }
    }
    let mask_row = s.div_ceil(32) * 4;
    b.extend(std::iter::repeat_n(0u8, (mask_row * s) as usize));
    b
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &byte in data {
        c ^= byte as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

/// PNG RGBA 8 bits, flux zlib en blocs « stockés » (sans compression).
fn png(s: u32) -> Vec<u8> {
    let px = icon::image(s, true);
    let mut raw = Vec::new();
    for y in 0..s {
        raw.push(0); // filtre « aucun »
        for x in 0..s {
            raw.extend_from_slice(&px[(y * s + x) as usize]);
        }
    }
    let mut z = vec![0x78, 0x01];
    let chunks: Vec<&[u8]> = raw.chunks(65_535).collect();
    for (i, c) in chunks.iter().enumerate() {
        z.push((i + 1 == chunks.len()) as u8);
        z.extend_from_slice(&(c.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
        z.extend_from_slice(c);
    }
    let (mut a, mut b2) = (1u32, 0u32);
    for &x in &raw {
        a = (a + x as u32) % 65_521;
        b2 = (b2 + a) % 65_521;
    }
    z.extend_from_slice(&((b2 << 16) | a).to_be_bytes());

    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut chunk = |kind: &[u8; 4], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend_from_slice(data);
        out.extend_from_slice(&body);
        out.extend_from_slice(&crc32(&body).to_be_bytes());
    };
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&s.to_be_bytes());
    ihdr.extend_from_slice(&s.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8 bits, RGBA
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    out
}

/// Une entrée de fichier .res (type et nom numériques).
fn entry(out: &mut Vec<u8>, kind: u16, name: u16, flags: u16, data: &[u8]) {
    out.write_all(&(data.len() as u32).to_le_bytes()).unwrap();
    out.write_all(&32u32.to_le_bytes()).unwrap();
    for v in [0xFFFF, kind, 0xFFFF, name] {
        out.write_all(&v.to_le_bytes()).unwrap();
    }
    out.write_all(&0u32.to_le_bytes()).unwrap(); // DataVersion
    out.write_all(&flags.to_le_bytes()).unwrap();
    out.write_all(&0x0409u16.to_le_bytes()).unwrap(); // langue
    out.write_all(&[0u8; 8]).unwrap(); // Version, Characteristics
    out.write_all(data).unwrap();
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn res() -> Vec<u8> {
    let mut out = Vec::new();
    // En-tête obligatoire : entrée vide (type 0, nom 0).
    out.extend_from_slice(&[0, 0, 0, 0, 32, 0, 0, 0, 0xFF, 0xFF, 0, 0, 0xFF, 0xFF, 0, 0]);
    out.extend_from_slice(&[0u8; 16]);

    let mut group = Vec::new();
    group.extend_from_slice(&[0, 0, 1, 0]);
    group.extend_from_slice(&(SIZES.len() as u16).to_le_bytes());
    for (i, &s) in SIZES.iter().enumerate() {
        let data = if s >= 256 { png(s) } else { dib(s) };
        let id = i as u16 + 1;
        entry(&mut out, 3, id, 0x1010, &data); // RT_ICON
        let dim = if s >= 256 { 0 } else { s as u8 };
        group.extend_from_slice(&[dim, dim, 0, 0]);
        group.extend_from_slice(&1u16.to_le_bytes());
        group.extend_from_slice(&32u16.to_le_bytes());
        group.extend_from_slice(&(data.len() as u32).to_le_bytes());
        group.extend_from_slice(&id.to_le_bytes());
    }
    entry(&mut out, 14, 1, 0x1030, &group); // RT_GROUP_ICON, nom 1
    entry(&mut out, 16, 1, 0x0030, &version_info()); // RT_VERSION
    entry(&mut out, 24, 1, 0x0030, MANIFEST.as_bytes()); // RT_MANIFEST
    out
}

/// Manifeste d'application : conscience DPI par écran (tailles d'écran en
/// pixels physiques partout, interface nette à 125/150 %), Windows 10/11,
/// chemins longs.
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="Clipr" version="1.0.0.0"/>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>
"#;

fn utf16z(s: &str) -> Vec<u8> {
    s.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes).collect()
}

fn pad4(b: &mut Vec<u8>) {
    while !b.len().is_multiple_of(4) {
        b.push(0);
    }
}

/// Nœud de la structure VS_VERSIONINFO : longueur, longueur de la valeur,
/// type (1 = texte), clé UTF-16, valeur et enfants alignés sur 4 octets.
fn node(key: &str, value: &[u8], value_len: u16, text: bool, children: &[Vec<u8>]) -> Vec<u8> {
    let mut b = vec![0, 0];
    b.extend_from_slice(&value_len.to_le_bytes());
    b.extend_from_slice(&(text as u16).to_le_bytes());
    b.extend_from_slice(&utf16z(key));
    pad4(&mut b);
    b.extend_from_slice(value);
    for c in children {
        pad4(&mut b);
        b.extend_from_slice(c);
    }
    let len = b.len() as u16;
    b[..2].copy_from_slice(&len.to_le_bytes());
    b
}

/// Ressource de version (Propriétés du fichier, Gestionnaire des tâches).
fn version_info() -> Vec<u8> {
    let ver = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let n: Vec<u32> = ver.split(['.', '-']).take(3).map(|p| p.parse().unwrap_or(0)).collect();
    let (ma, mi, pa) = (n.first().copied().unwrap_or(0), n.get(1).copied().unwrap_or(0), n.get(2).copied().unwrap_or(0));
    let mut fixed = Vec::new();
    for v in [
        0xFEEF_04BDu32, // signature
        0x0001_0000,    // version de la structure
        ma << 16 | mi,
        pa << 16,
        ma << 16 | mi,
        pa << 16,
        0x3F,      // masque des drapeaux
        0,         // drapeaux
        0x0004_0004, // VOS_NT_WINDOWS32
        1,         // VFT_APP
        0,
        0,
        0,
    ] {
        fixed.extend_from_slice(&v.to_le_bytes());
    }
    let text = |k: &str, v: &str| node(k, &utf16z(v), (v.encode_utf16().count() + 1) as u16, true, &[]);
    let strings = [
        text("CompanyName", "Clipr"),
        text("FileDescription", "Clipr"),
        text("FileVersion", &ver),
        text("InternalName", "clipr"),
        text("OriginalFilename", "clipr.exe"),
        text("ProductName", "Clipr"),
        text("ProductVersion", &ver),
    ];
    let table = node("040904B0", &[], 0, true, &strings); // English (US), Unicode
    let sfi = node("StringFileInfo", &[], 0, true, &[table]);
    let translation: Vec<u8> = [0x0409u16, 0x04B0].iter().flat_map(|v| v.to_le_bytes()).collect();
    let var = node("Translation", &translation, 4, false, &[]);
    let vfi = node("VarFileInfo", &[], 0, true, &[var]);
    node("VS_VERSION_INFO", &fixed, fixed.len() as u16, false, &[sfi, vfi])
}
