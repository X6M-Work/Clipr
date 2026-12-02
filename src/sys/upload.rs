//! Upload de clip/image par lien via WinHTTP natif (TLS 1.3 Windows, proxy
//! système respecté, streaming par blocs de 64 Ko avec progression et annulation,
//! zéro dépendance externe).
//!
//! Fournisseurs supportés :
//! - **Litterbox** (temporaire 1h/12h/24h/72h, sans compte, jusqu'à 1 Go)
//! - **Catbox** (permanent, sans compte, jusqu'à 200 Mo)
//! - **Discord Webhook** (compresse automatiquement sous 9,5 Mo si besoin)
//! - **Custom** (endpoint HTTP POST multipart renvoyant une URL en texte ou JSON)

use std::ffi::c_void;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{bail, Context, Result};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::*;

use crate::config::UploadProvider;

const DISCORD_MAX_BYTES: u64 = 9_500_000;

#[derive(Clone, Debug)]
pub struct UploadConfig {
    pub provider: UploadProvider,
    pub expiry: String,
    pub url: String,
    pub userhash: String,
}

#[derive(Clone, Debug)]
pub struct UploadResult {
    /// Lien retourné par l'hébergeur (copié dans le presse-papiers).
    pub url: Option<String>,
    /// Message court pour le toast.
    pub summary: String,
}

/// Envoie `path` vers le fournisseur configuré, avec suivi d'avancement (0..1)
/// et annulation (`progress` renvoie `false`).
pub fn upload(path: &Path, cfg: &UploadConfig, progress: &dyn Fn(f32) -> bool) -> Result<UploadResult> {
    let mut temp_file: Option<std::path::PathBuf> = None;
    let mut effective_path = path.to_path_buf();
    let mut progress_offset = 0.0f32;
    let mut progress_scale = 1.0f32;

    if cfg.provider == UploadProvider::Discord {
        let u = cfg.url.trim();
        anyhow::ensure!(
            u.starts_with("https://discord.com/api/webhooks/")
                || u.starts_with("https://discordapp.com/api/webhooks/")
                || u.starts_with("https://ptb.discord.com/api/webhooks/")
                || u.starts_with("https://canary.discord.com/api/webhooks/"),
            "Set a valid Discord Webhook URL in Settings → Storage & Share"
        );
        let size = std::fs::metadata(path).context("lecture du fichier")?.len();
        let is_mp4 = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
        if is_mp4 && size > DISCORD_MAX_BYTES {
            let tmp = std::env::temp_dir().join(format!(
                "clipr-discord-{}.mp4",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis())
            ));
            let _com = super::com::ComGuard::init_mta()?;
            let _mf = super::com::MfGuard::start()?;
            let r = super::transcode::compress(path, &tmp, 0.0, 0.0, DISCORD_MAX_BYTES, &|f| {
                progress(f * 0.5)
            });
            if let Err(e) = r {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
            effective_path = tmp.clone();
            temp_file = Some(tmp);
            progress_offset = 0.5;
            progress_scale = 0.5;
        }
    }

    let result = (|| -> Result<UploadResult> {
        let (target_url, fields, file_field): (&str, Vec<(&str, String)>, &str) = match cfg.provider {
            UploadProvider::Litterbox => {
                let time = match cfg.expiry.as_str() {
                    "1h" | "12h" | "24h" | "72h" => cfg.expiry.clone(),
                    _ => "24h".into(),
                };
                (
                    "https://litterbox.catbox.moe/resources/internals/api.php",
                    vec![("reqtype", "fileupload".into()), ("time", time)],
                    "fileToUpload",
                )
            }
            UploadProvider::Catbox => {
                let mut f = vec![("reqtype", "fileupload".into())];
                if !cfg.userhash.trim().is_empty() {
                    f.push(("userhash", cfg.userhash.trim().to_string()));
                }
                ("https://catbox.moe/user/api.php", f, "fileToUpload")
            }
            UploadProvider::Discord => (cfg.url.trim(), Vec::new(), "files[0]"),
            UploadProvider::Custom => {
                let u = cfg.url.trim();
                anyhow::ensure!(
                    u.starts_with("http://") || u.starts_with("https://"),
                    "Set a custom upload URL in Settings → Storage & Share"
                );
                (u, Vec::new(), "file")
            }
        };

        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "clip.mp4".into());
        let body = post_multipart(target_url, &fields, file_field, &filename, &effective_path, &|f| {
            progress((progress_offset + f * progress_scale).clamp(0.0, 1.0))
        })?;
        let url = extract_url_from_response(&body);
        let summary = match (cfg.provider, &url) {
            (UploadProvider::Discord, Some(_)) => "Sent to Discord — CDN link copied".into(),
            (UploadProvider::Discord, None) => "Sent to Discord".into(),
            (_, Some(u)) => format!("Uploaded — link copied ({u})"),
            (_, None) => {
                let snippet: String = body.trim().chars().take(120).collect();
                bail!("upload succeeded but server returned no URL: {snippet}");
            }
        };
        Ok(UploadResult { url, summary })
    })();

    if let Some(tmp) = temp_file {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

/// Extrait l'URL renvoyée (texte brut ou JSON `"url"` / `"link"`).
fn extract_url_from_response(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if (trimmed.starts_with("https://") || trimmed.starts_with("http://")) && !trimmed.contains(char::is_whitespace) {
        return Some(trimmed.to_string());
    }
    for key in ["\"url\"", "\"link\""] {
        if let Some(pos) = trimmed.find(key) {
            let rest = &trimmed[pos + key.len()..];
            if let Some(colon) = rest.find(':') {
                let after = rest[colon + 1..].trim_start();
                if let Some(quoted) = after.strip_prefix('"') {
                    if let Some(end) = quoted.find('"') {
                        let candidate = quoted[..end].replace("\\/", "/");
                        if candidate.starts_with("https://") || candidate.starts_with("http://") {
                            return Some(candidate);
                        }
                    }
                }
            }
        }
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse_url(url: &str) -> Result<ParsedUrl> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("URL must start with http:// or https://");
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) && !p.is_empty() => {
            (h.to_string(), p.parse::<u16>().context("invalid port")?)
        }
        _ => (authority.to_string(), if https { 443 } else { 80 }),
    };
    anyhow::ensure!(!host.is_empty(), "empty host in URL");
    Ok(ParsedUrl { https, host, port, path })
}

struct WinHttpHandle(*mut c_void);
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: fermeture d'un handle WinHTTP valide ouvert par notre code.
            let _ = unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn build_multipart_framing(
    boundary: &str,
    fields: &[(&str, String)],
    file_field: &str,
    filename: &str,
) -> (Vec<u8>, Vec<u8>) {
    let safe_name: String = filename.chars().filter(|&c| c != '"' && c != '\r' && c != '\n').collect();
    let mime = match Path::new(&safe_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mp4") => "video/mp4",
        Some("gif") => "image/gif",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    };
    let mut prefix = Vec::new();
    for (k, v) in fields {
        prefix.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes(),
        );
    }
    prefix.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; filename=\"{safe_name}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    let suffix = format!("\r\n--{boundary}--\r\n").into_bytes();
    (prefix, suffix)
}

fn post_multipart(
    url: &str,
    fields: &[(&str, String)],
    file_field: &str,
    filename: &str,
    file_path: &Path,
    progress: &dyn Fn(f32) -> bool,
) -> Result<String> {
    let parsed = parse_url(url)?;
    let boundary = format!("----CliprBoundary{:016x}", crate::clock::now_100ns() as u64);
    let (prefix, suffix) = build_multipart_framing(&boundary, fields, file_field, filename);
    let mut file = File::open(file_path).with_context(|| format!("ouverture de {}", file_path.display()))?;
    let file_len = file.metadata()?.len();
    let total_len = prefix.len() as u64 + file_len + suffix.len() as u64;
    anyhow::ensure!(total_len <= u32::MAX as u64, "file too large for upload");

    // SAFETY: séquence standard WinHTTP ; tous les handles sont libérés par `WinHttpHandle::drop`.
    unsafe {
        let session = WinHttpHandle(WinHttpOpen(
            w!("Clipr/0.2"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        anyhow::ensure!(!session.0.is_null(), "WinHttpOpen failed");
        let _ = WinHttpSetTimeouts(session.0, 15_000, 15_000, 60_000, 60_000);

        let host_w = HSTRING::from(&parsed.host);
        let conn = WinHttpHandle(WinHttpConnect(session.0, &host_w, parsed.port, 0));
        anyhow::ensure!(!conn.0.is_null(), "WinHttpConnect failed");

        let path_w = HSTRING::from(&parsed.path);
        let flags = if parsed.https { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
        let req = WinHttpHandle(WinHttpOpenRequest(
            conn.0,
            w!("POST"),
            &path_w,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        ));
        anyhow::ensure!(!req.0.is_null(), "WinHttpOpenRequest failed");

        let ct: Vec<u16> = format!("Content-Type: multipart/form-data; boundary={boundary}\r\n")
            .encode_utf16()
            .collect();
        WinHttpAddRequestHeaders(req.0, &ct, WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE)
            .context("WinHttpAddRequestHeaders")?;

        WinHttpSendRequest(req.0, None, None, 0, total_len as u32, 0).context("WinHttpSendRequest")?;

        let write_all = |buf: &[u8]| -> Result<()> {
            let mut off = 0;
            while off < buf.len() {
                let mut written = 0u32;
                WinHttpWriteData(
                    req.0,
                    Some(buf[off..].as_ptr() as *const c_void),
                    (buf.len() - off) as u32,
                    &mut written,
                )
                .context("WinHttpWriteData")?;
                off += written as usize;
            }
            Ok(())
        };

        write_all(&prefix)?;
        let mut sent = prefix.len() as u64;
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = file.read(&mut chunk).context("lecture du fichier")?;
            if n == 0 {
                break;
            }
            write_all(&chunk[..n])?;
            sent += n as u64;
            if !progress((sent as f32 / total_len as f32).clamp(0.0, 0.98)) {
                bail!("upload cancelled");
            }
        }
        write_all(&suffix)?;

        WinHttpReceiveResponse(req.0, std::ptr::null_mut()).context("WinHttpReceiveResponse")?;
        let mut status = 0u32;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .context("WinHttpQueryHeaders")?;

        let mut resp = Vec::new();
        loop {
            let mut avail = 0u32;
            WinHttpQueryDataAvailable(req.0, &mut avail).context("WinHttpQueryDataAvailable")?;
            if avail == 0 {
                break;
            }
            let start = resp.len();
            resp.resize(start + avail as usize, 0);
            let mut read = 0u32;
            WinHttpReadData(req.0, resp[start..].as_mut_ptr() as *mut c_void, avail, &mut read)
                .context("WinHttpReadData")?;
            resp.truncate(start + read as usize);
        }
        let body = String::from_utf8_lossy(&resp).into_owned();
        if !(200..300).contains(&status) {
            let snippet: String = body.trim().chars().take(160).collect();
            bail!("HTTP {status}: {snippet}");
        }
        let _ = progress(1.0);
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_and_https_urls() {
        assert_eq!(
            parse_url("https://litterbox.catbox.moe/resources/internals/api.php").unwrap(),
            ParsedUrl {
                https: true,
                host: "litterbox.catbox.moe".into(),
                port: 443,
                path: "/resources/internals/api.php".into(),
            }
        );
        assert_eq!(
            parse_url("http://127.0.0.1:8080/upload?k=1").unwrap(),
            ParsedUrl {
                https: false,
                host: "127.0.0.1".into(),
                port: 8080,
                path: "/upload?k=1".into(),
            }
        );
        assert!(parse_url("ftp://example.com/a").is_err());
    }

    #[test]
    fn extracts_urls_from_plain_and_json() {
        assert_eq!(
            extract_url_from_response("https://litter.catbox.moe/ab12cd.mp4\n").as_deref(),
            Some("https://litter.catbox.moe/ab12cd.mp4")
        );
        assert_eq!(
            extract_url_from_response(r#"{"attachments":[{"url":"https://cdn.discordapp.com/attachments/1/2/clip.mp4"}]}"#).as_deref(),
            Some("https://cdn.discordapp.com/attachments/1/2/clip.mp4")
        );
        assert_eq!(
            extract_url_from_response(r#"{"ok":true,"link":"https:\/\/i.example.com\/x.gif"}"#).as_deref(),
            Some("https://i.example.com/x.gif")
        );
        assert_eq!(extract_url_from_response("error: file too large"), None);
    }

    #[test]
    fn formats_multipart_boundaries() {
        let (pre, suf) = build_multipart_framing("BOUND", &[("reqtype", "fileupload".into())], "fileToUpload", "clip.mp4");
        let s = String::from_utf8(pre).unwrap();
        assert!(s.contains("--BOUND\r\nContent-Disposition: form-data; name=\"reqtype\"\r\n\r\nfileupload\r\n"));
        assert!(s.contains("name=\"fileToUpload\"; filename=\"clip.mp4\"\r\nContent-Type: video/mp4\r\n\r\n"));
        assert_eq!(suf, b"\r\n--BOUND--\r\n");
    }
}
