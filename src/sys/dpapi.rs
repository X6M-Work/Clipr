//! Chiffrement des secrets au repos avec DPAPI : seule la session Windows de
//! l'utilisateur (sur cette machine) peut les relire.

use anyhow::{Context, Result};
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

fn take(blob: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    // SAFETY: tampon alloué par DPAPI (LocalAlloc), copié puis libéré une fois.
    unsafe {
        let v = std::slice::from_raw_parts(blob.pbData, blob.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(blob.pbData as _)));
        v
    }
}

fn input(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
}

pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: entrée valide le temps de l'appel (lue seulement), sortie locale.
    unsafe { CryptProtectData(&input(data), None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out) }
        .context("CryptProtectData")?;
    Ok(take(out))
}

pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: idem.
    unsafe { CryptUnprotectData(&input(data), None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out) }
        .context("CryptUnprotectData")?;
    Ok(take(out))
}

#[cfg(test)]
mod tests {
    #[test]
    fn roundtrip() {
        let enc = super::protect(b"secret-token").unwrap();
        assert!(!enc.windows(6).any(|w| w == b"secret"));
        assert_eq!(super::unprotect(&enc).unwrap(), b"secret-token");
        assert!(super::unprotect(b"garbage").is_err());
    }
}
