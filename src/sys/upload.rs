//! Upload de clip/image par lien via WinHTTP natif (TLS 1.3 Windows, proxy
//! système respecté, streaming par blocs de 64 Ko avec progression et annulation,
//! zéro dépendance externe).
//!
//! Fournisseurs supportés :
//! - **Litterbox** (temporaire 1h/12h/24h/72h, sans compte, jusqu'à 1 Go)
//! - **Catbox** (permanent, sans compte, jusqu'à 200 Mo)
//! - **Discord Webhook** (compresse automatiquement sous 9,5 Mo si besoin)
//! - **YouTube** (OAuth 2.0 boucle locale + YouTube Data API v3 Resumable Upload)
//! - **Custom** (endpoint HTTP POST multipart renvoyant une URL en texte ou JSON)

use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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
    pub youtube_client_id: String,
    pub youtube_client_secret: String,
    pub youtube_refresh_token: String,
    pub youtube_privacy: String,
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
/// Si ce fichier a déjà été publié sur ce service (et que le lien n'a pas expiré),
/// renvoie immédiatement le lien mémorisé sans ré-uploader.
pub fn upload(path: &Path, cfg: &UploadConfig, progress: &dyn Fn(f32) -> bool) -> Result<UploadResult> {
    if let Some(url) = cached_link(path, cfg.provider) {
        let _ = progress(1.0);
        return Ok(UploadResult {
            url: Some(url),
            summary: format!("{} link copied (already uploaded)", cfg.provider.short_name()),
        });
    }

    let res = if cfg.provider == UploadProvider::Youtube {
        upload_youtube(path, cfg, progress)
    } else {
        upload_multipart(path, cfg, progress)
    }?;

    if let Some(ref url) = res.url {
        save_cached_link(path, cfg.provider, url, &cfg.expiry);
    }
    Ok(res)
}

fn upload_multipart(path: &Path, cfg: &UploadConfig, progress: &dyn Fn(f32) -> bool) -> Result<UploadResult> {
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
        // Version déjà compressée sous la limite (Compress for Discord) : envoyée telle quelle.
        let reuse = (is_mp4 && size > DISCORD_MAX_BYTES)
            .then(|| super::transcode::reusable_output(path, DISCORD_MAX_BYTES, None))
            .flatten();
        if let Some((done, _)) = reuse {
            tracing::info!(path = %done.display(), "Discord : version compressée existante réutilisée");
            effective_path = done;
        } else if is_mp4 && size > DISCORD_MAX_BYTES {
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
            UploadProvider::Youtube => unreachable!("handled above"),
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

// ---------------------------------------------------------------------------
// Cache de liens uploadés par fichier (flux NTFS secondaire `:clipr.links`)
// ---------------------------------------------------------------------------

const LINKS: &str = "clipr.links";

fn links_stream(path: &Path) -> std::path::PathBuf {
    crate::favorites::stream(path, LINKS)
}

fn provider_key(p: UploadProvider) -> &'static str {
    match p {
        UploadProvider::Litterbox => "litterbox",
        UploadProvider::Catbox => "catbox",
        UploadProvider::Discord => "discord",
        UploadProvider::Youtube => "youtube",
        UploadProvider::Custom => "custom",
    }
}

fn now_unix_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn litterbox_ttl_s(expiry: &str) -> u64 {
    let hours = match expiry {
        "1h" => 1,
        "12h" => 12,
        "72h" => 72,
        _ => 24,
    };
    // Marge de 60 s pour éviter de copier un lien sur le point d'expirer.
    hours * 3600 - 60
}

fn read_link_entries(path: &Path) -> Vec<(String, u64, String)> {
    let Ok(text) = std::fs::read_to_string(links_stream(path)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let mut it = line.splitn(3, '|');
            let k = it.next()?.trim();
            let exp: u64 = it.next()?.trim().parse().ok()?;
            let url = it.next()?.trim();
            if k.is_empty() || url.is_empty() {
                return None;
            }
            Some((k.to_string(), exp, url.to_string()))
        })
        .collect()
}

/// Renvoie le lien déjà uploadé pour `(path, provider)` s'il existe et n'a pas expiré.
pub fn cached_link(path: &Path, provider: UploadProvider) -> Option<String> {
    let key = provider_key(provider);
    let now = now_unix_s();
    read_link_entries(path)
        .into_iter()
        .find(|(k, exp, _)| k == key && (*exp == 0 || now < *exp))
        .map(|(_, _, url)| url)
}

/// Vrai si au moins un lien actif est mémorisé sur ce fichier.
pub fn has_any_cached_link(path: &Path) -> bool {
    let now = now_unix_s();
    read_link_entries(path).into_iter().any(|(_, exp, _)| exp == 0 || now < exp)
}

/// Mémorise le lien uploadé dans le flux NTFS secondaire du fichier (sans changer sa date).
pub fn save_cached_link(path: &Path, provider: UploadProvider, url: &str, expiry: &str) {
    let key = provider_key(provider);
    let now = now_unix_s();
    let exp = if provider == UploadProvider::Litterbox {
        now.saturating_add(litterbox_ttl_s(expiry))
    } else {
        0
    };
    let mut entries: Vec<(String, u64, String)> = read_link_entries(path)
        .into_iter()
        .filter(|(k, e, _)| k != key && (*e == 0 || now < *e))
        .collect();
    entries.push((key.to_string(), exp, url.to_string()));
    let body: String = entries.iter().map(|(k, e, u)| format!("{k}|{e}|{u}\n")).collect();
    // Date du clip gardée, même s'il est ouvert dans le lecteur.
    let _ = crate::favorites::write_stream(path, LINKS, Some(body.as_bytes()));
}

/// Efface les liens mémorisés sur ce fichier (permet de forcer un nouvel upload).
pub fn clear_cached_links(path: &Path) {
    if links_stream(path).exists() {
        let _ = crate::favorites::write_stream(path, LINKS, None);
    }
}

/// Formate une erreur HTTP proprement (sans afficher de HTML brut dans le toast).
fn format_http_error(status: u32, body: &str) -> String {
    let trimmed = body.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("<html") || lower.contains("<!doctype") {
        if let (Some(a), Some(b)) = (lower.find("<title>"), lower.find("</title>")) {
            if a + 7 < b {
                let title = trimmed[a + 7..b].trim();
                if !title.is_empty() {
                    return format!("HTTP {status} ({title}) — remote server error, try another provider");
                }
            }
        }
        return format!("HTTP {status} — remote server error, try another provider");
    }
    let snippet: String = trimmed.chars().take(160).collect();
    if snippet.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {snippet}")
    }
}

/// Extrait l'URL renvoyée (texte brut ou JSON `"url"` / `"link"`).
fn extract_url_from_response(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if (trimmed.starts_with("https://") || trimmed.starts_with("http://")) && !trimmed.contains(char::is_whitespace) {
        return Some(trimmed.to_string());
    }
    for key in ["\"url\"", "\"link\""] {
        let mut rest = trimmed;
        while let Some(pos) = rest.find(key) {
            let after_key = &rest[pos + key.len()..];
            if let Some(after_colon) = after_key.trim_start().strip_prefix(':') {
                if let Some(quoted) = after_colon.trim_start().strip_prefix('"') {
                    if let Some(end) = quoted.find('"') {
                        let candidate = quoted[..end].replace("\\/", "/");
                        if candidate.starts_with("https://") || candidate.starts_with("http://") {
                            return Some(candidate);
                        }
                    }
                }
            }
            rest = after_key;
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
    let (authority, path) = match rest.find(['/', '?']) {
        Some(i) if rest.as_bytes()[i] == b'?' => (&rest[..i], format!("/{}", &rest[i..])),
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
        Some("jpg" | "jpeg") => "image/jpeg",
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
            // Certains hébergeurs (ex. Catbox) renvoient parfois un code 500 tout en
            // ayant bien enregistré le fichier et renvoyé son URL dans le corps.
            if extract_url_from_response(&body).is_some() {
                let _ = progress(1.0);
                return Ok(body);
            }
            bail!("{}", format_http_error(status, &body));
        }
        let _ = progress(1.0);
        Ok(body)
    }
}

// ---------------------------------------------------------------------------
// YouTube OAuth 2.0 (boucle locale Desktop) + Resumable Upload API v3
// ---------------------------------------------------------------------------

const YT_SCOPE: &str = "https://www.googleapis.com/auth/youtube.upload";
const YT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const YT_UPLOAD_URL: &str = "https://www.googleapis.com/upload/youtube/v3/videos?uploadType=resumable&part=snippet,status";

/// Lance la connexion Google OAuth 2.0 via un serveur temporaire `127.0.0.1`
/// (flux officiel Desktop / Installed App) et renvoie le `refresh_token`.
pub fn youtube_sign_in(client_id: &str, client_secret: &str, cancel: &AtomicBool) -> Result<String> {
    let cid = client_id.trim();
    let csec = client_secret.trim();
    anyhow::ensure!(
        !cid.is_empty() && !csec.is_empty(),
        "Enter your Google OAuth Desktop Client ID and Client Secret first"
    );

    let listener = TcpListener::bind("127.0.0.1:0").context("binding local OAuth callback port")?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let redirect_uri = format!("http://127.0.0.1:{port}");
    let state = format!(
        "{:016x}",
        (crate::clock::now_100ns() as u64) ^ (std::process::id() as u64).rotate_left(17)
    );

    let auth_url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&state={}",
        percent_encode(cid),
        percent_encode(&redirect_uri),
        percent_encode(YT_SCOPE),
        percent_encode(&state),
    );
    super::shell::open_url(&auth_url);

    let deadline = Instant::now() + Duration::from_secs(180);
    let code = loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("YouTube sign-in cancelled");
        }
        if Instant::now() >= deadline {
            bail!("YouTube sign-in timed out (3 min)");
        }
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(e) => return Err(e).context("accepting OAuth callback"),
        };

        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = [0u8; 8192];
        let n = stream.read(&mut buf).unwrap_or(0);
        if n == 0 {
            continue; // préconnexion vide du navigateur
        }
        let req_str = String::from_utf8_lossy(&buf[..n]);
        let target = req_str.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
        if !target.contains("code=") && !target.contains("error=") {
            // Requête annexe (ex. /favicon.ico) : répondre 404 et continuer d'attendre le vrai callback.
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = stream.flush();
            continue;
        }
        let cb = parse_oauth_callback(&req_str);

        let (ok_html, code) = match cb {
            Ok((c, st)) if st == state => (
                "<h2>Signed in to YouTube!</h2><p>You can close this tab and return to Clipr.</p>".to_string(),
                Ok(c),
            ),
            Ok(_) => (
                "<h2>Sign-in failed</h2><p>OAuth state mismatch. Please try again in Clipr.</p>".to_string(),
                Err(anyhow::anyhow!("OAuth state mismatch")),
            ),
            Err(e) => (format!("<h2>Sign-in failed</h2><p>{e}</p>"), Err(e)),
        };
        let html = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>Clipr — YouTube</title>\
             <style>body{{font-family:system-ui,sans-serif;background:#111;color:#eee;display:flex;align-items:center;justify-content:center;height:100vh;margin:0;text-align:center}}</style>\
             </head><body><div>{ok_html}</div></body></html>"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
        drop(stream);
        break code?;
    };
    let form = format!(
        "code={}&client_id={}&client_secret={}&redirect_uri={}&grant_type=authorization_code",
        percent_encode(&code),
        percent_encode(cid),
        percent_encode(csec),
        percent_encode(&redirect_uri),
    );
    let (body, _) = winhttp_send_bytes(
        "POST",
        YT_TOKEN_URL,
        &[("Content-Type", "application/x-www-form-urlencoded")],
        form.as_bytes(),
    )?;
    let refresh = extract_json_string(&body, "refresh_token")
        .context("Google did not return a refresh_token (try removing Clipr from your Google Account permissions and signing in again)")?;
    Ok(refresh)
}

fn youtube_refresh_access_token(client_id: &str, client_secret: &str, refresh_token: &str) -> Result<String> {
    let form = format!(
        "client_id={}&client_secret={}&refresh_token={}&grant_type=refresh_token",
        percent_encode(client_id.trim()),
        percent_encode(client_secret.trim()),
        percent_encode(refresh_token.trim()),
    );
    let (body, _) = winhttp_send_bytes(
        "POST",
        YT_TOKEN_URL,
        &[("Content-Type", "application/x-www-form-urlencoded")],
        form.as_bytes(),
    )
    .context("refreshing YouTube access token")?;
    extract_json_string(&body, "access_token").context("missing access_token in OAuth response")
}

fn upload_youtube(path: &Path, cfg: &UploadConfig, progress: &dyn Fn(f32) -> bool) -> Result<UploadResult> {
    let is_video = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4") || e.eq_ignore_ascii_case("mov") || e.eq_ignore_ascii_case("mkv"));
    anyhow::ensure!(is_video, "YouTube only accepts video files (MP4)");
    anyhow::ensure!(
        !cfg.youtube_client_id.trim().is_empty() && !cfg.youtube_client_secret.trim().is_empty(),
        "Set your YouTube OAuth Client ID & Secret in Settings → Storage & Share"
    );
    anyhow::ensure!(
        !cfg.youtube_refresh_token.trim().is_empty(),
        "Sign in to YouTube first in Settings → Storage & Share"
    );

    if !progress(0.01) {
        bail!("upload cancelled");
    }
    let access_token = youtube_refresh_access_token(
        &cfg.youtube_client_id,
        &cfg.youtube_client_secret,
        &cfg.youtube_refresh_token,
    )?;
    if !progress(0.04) {
        bail!("upload cancelled");
    }

    let file_len = std::fs::metadata(path).context("reading video file")?.len();
    let title = youtube_title_from_path(path);
    let privacy = match cfg.youtube_privacy.as_str() {
        "public" | "private" | "unlisted" => cfg.youtube_privacy.as_str(),
        _ => "unlisted",
    };
    let meta_json = format!(
        "{{\"snippet\":{{\"title\":\"{}\",\"description\":\"{}\",\"categoryId\":\"20\"}},\"status\":{{\"privacyStatus\":\"{}\"}}}}",
        json_escape(&title),
        json_escape(&youtube_description(&crate::mux::demux::chapters(path))),
        privacy,
    );
    let auth_header = format!("Bearer {access_token}");
    let len_str = file_len.to_string();
    let (_, location) = winhttp_send_bytes(
        "POST",
        YT_UPLOAD_URL,
        &[
            ("Authorization", auth_header.as_str()),
            ("Content-Type", "application/json; charset=UTF-8"),
            ("X-Upload-Content-Length", len_str.as_str()),
            ("X-Upload-Content-Type", "video/mp4"),
        ],
        meta_json.as_bytes(),
    )
    .context("initiating YouTube resumable upload")?;

    let upload_url = location.context("YouTube did not return an upload Location header")?;
    let body = put_file_resumable(&upload_url, &auth_header, path, file_len, &|f| {
        progress((0.05 + f * 0.95).clamp(0.05, 1.0))
    })?;

    let video_id = extract_json_string(&body, "id").context("YouTube upload succeeded but returned no video ID")?;
    let url = format!("https://youtu.be/{video_id}");
    let summary = format!("Uploaded to YouTube ({privacy}) — link copied");
    Ok(UploadResult { url: Some(url), summary })
}

/// Requête HTTP courte (POST JSON ou form-urlencoded) via WinHTTP.
/// Renvoie `(corps, en-tête Location éventuel)`.
fn winhttp_send_bytes(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<(String, Option<String>)> {
    let parsed = parse_url(url)?;
    // SAFETY: séquence WinHTTP standard, handles libérés par `WinHttpHandle::drop`.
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

        let method_w = HSTRING::from(method);
        let path_w = HSTRING::from(&parsed.path);
        let flags = if parsed.https { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
        let req = WinHttpHandle(WinHttpOpenRequest(
            conn.0,
            &method_w,
            &path_w,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        ));
        anyhow::ensure!(!req.0.is_null(), "WinHttpOpenRequest failed");

        for (k, v) in headers {
            let line: Vec<u16> = format!("{k}: {v}\r\n").encode_utf16().collect();
            WinHttpAddRequestHeaders(req.0, &line, WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE)
                .context("WinHttpAddRequestHeaders")?;
        }

        let opt_ptr = if body.is_empty() { None } else { Some(body.as_ptr() as *const c_void) };
        WinHttpSendRequest(req.0, None, opt_ptr, body.len() as u32, body.len() as u32, 0)
            .context("WinHttpSendRequest")?;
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

        // Lire l'en-tête Location si présent (URL de session resumable YouTube).
        let mut loc_buf = [0u16; 2048];
        let mut loc_bytes = (loc_buf.len() * 2) as u32;
        let location = if WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_LOCATION,
            PCWSTR::null(),
            Some(loc_buf.as_mut_ptr() as *mut c_void),
            &mut loc_bytes,
            std::ptr::null_mut(),
        )
        .is_ok()
        {
            let chars = (loc_bytes as usize) / 2;
            let s = String::from_utf16_lossy(&loc_buf[..chars]).trim().to_string();
            (!s.is_empty()).then_some(s)
        } else {
            None
        };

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
        let resp_body = String::from_utf8_lossy(&resp).into_owned();
        if !(200..300).contains(&status) {
            let snippet: String = resp_body.trim().chars().take(200).collect();
            bail!("HTTP {status}: {snippet}");
        }
        Ok((resp_body, location))
    }
}

/// Envoie un fichier vidéo en streaming (PUT 64 Ko) sur une URL de session resumable YouTube.
fn put_file_resumable(
    url: &str,
    auth_header: &str,
    file_path: &Path,
    file_len: u64,
    progress: &dyn Fn(f32) -> bool,
) -> Result<String> {
    let parsed = parse_url(url)?;
    let mut file = File::open(file_path).with_context(|| format!("opening {}", file_path.display()))?;
    // SAFETY: séquence WinHTTP standard, handles libérés par `WinHttpHandle::drop`.
    unsafe {
        let session = WinHttpHandle(WinHttpOpen(
            w!("Clipr/0.2"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        anyhow::ensure!(!session.0.is_null(), "WinHttpOpen failed");
        let _ = WinHttpSetTimeouts(session.0, 15_000, 15_000, 120_000, 120_000);

        let host_w = HSTRING::from(&parsed.host);
        let conn = WinHttpHandle(WinHttpConnect(session.0, &host_w, parsed.port, 0));
        anyhow::ensure!(!conn.0.is_null(), "WinHttpConnect failed");

        let path_w = HSTRING::from(&parsed.path);
        let flags = if parsed.https { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
        let req = WinHttpHandle(WinHttpOpenRequest(
            conn.0,
            w!("PUT"),
            &path_w,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        ));
        anyhow::ensure!(!req.0.is_null(), "WinHttpOpenRequest failed");

        for (k, v) in [
            ("Authorization", auth_header),
            ("Content-Type", "video/mp4"),
            ("Content-Length", &file_len.to_string()),
        ] {
            let line: Vec<u16> = format!("{k}: {v}\r\n").encode_utf16().collect();
            WinHttpAddRequestHeaders(req.0, &line, WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE)
                .context("WinHttpAddRequestHeaders")?;
        }

        let total_hdr = if file_len <= u32::MAX as u64 {
            file_len as u32
        } else {
            WINHTTP_IGNORE_REQUEST_TOTAL_LENGTH
        };
        WinHttpSendRequest(req.0, None, None, 0, total_hdr, 0).context("WinHttpSendRequest")?;

        let mut sent = 0u64;
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = file.read(&mut chunk).context("reading video file")?;
            if n == 0 {
                break;
            }
            let mut off = 0;
            while off < n {
                let mut written = 0u32;
                WinHttpWriteData(
                    req.0,
                    Some(chunk[off..n].as_ptr() as *const c_void),
                    (n - off) as u32,
                    &mut written,
                )
                .context("WinHttpWriteData")?;
                off += written as usize;
            }
            sent += n as u64;
            let frac = if file_len > 0 { sent as f32 / file_len as f32 } else { 1.0 };
            if !progress(frac.clamp(0.0, 0.98)) {
                bail!("upload cancelled");
            }
        }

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
            let snippet: String = body.trim().chars().take(200).collect();
            bail!("HTTP {status}: {snippet}");
        }
        let _ = progress(1.0);
        Ok(body)
    }
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Description YouTube : les chapitres de session deviennent des horodatages
/// (YouTube en fait des chapitres s'il y en a au moins 3, le premier à 0:00,
/// chacun d'au moins 10 s ; sinon la liste est omise).
fn youtube_description(chapters: &[(f64, String)]) -> String {
    let mut list: Vec<(f64, &str)> = Vec::new();
    for (t, name) in chapters {
        let t = t.max(0.0).floor();
        match list.last() {
            None if t >= 10.0 => {
                list.push((0.0, "Start"));
                list.push((t, name));
            }
            None => list.push((0.0, name)),
            Some(&(prev, _)) if t - prev >= 10.0 => list.push((t, name)),
            Some(_) => {} // trop proche du précédent : fusionné
        }
    }
    let mut out = String::from("Recorded with Clipr");
    if list.len() >= 3 {
        out.push('\n');
        for (t, name) in list {
            let t = t as u64;
            let stamp = if t >= 3600 {
                format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
            } else {
                format!("{}:{:02}", t / 60, t % 60)
            };
            out.push_str(&format!("\n{stamp} {name}"));
        }
    }
    out
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

/// Extrait la valeur d'une clé JSON chaîne `"key": "value"` (gère `\"` et `\/`).
fn extract_json_string(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut rest = body;
    while let Some(pos) = rest.find(&needle) {
        let after_key = &rest[pos + needle.len()..];
        let trimmed = after_key.trim_start();
        if let Some(after_colon) = trimmed.strip_prefix(':') {
            let val = after_colon.trim_start();
            if let Some(quoted) = val.strip_prefix('"') {
                let mut out = String::new();
                let mut chars = quoted.chars();
                while let Some(c) = chars.next() {
                    if c == '\\' {
                        match chars.next()? {
                            '"' => out.push('"'),
                            '\\' => out.push('\\'),
                            '/' => out.push('/'),
                            'n' => out.push('\n'),
                            'r' => out.push('\r'),
                            't' => out.push('\t'),
                            other => out.push(other),
                        }
                    } else if c == '"' {
                        return Some(out);
                    } else {
                        out.push(c);
                    }
                }
            }
        }
        rest = after_key;
    }
    None
}

fn youtube_title_from_path(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Clipr Clip".into());
    let cleaned = stem.replace('_', " ").trim().to_string();
    let title: String = cleaned.chars().take(100).collect();
    if title.is_empty() { "Clipr Clip".into() } else { title }
}

/// Parse `GET /?code=...&state=... HTTP/1.1` reçu par le serveur de boucle locale.
fn parse_oauth_callback(request: &str) -> Result<(String, String)> {
    let line = request.lines().next().unwrap_or("");
    let target = line.split_whitespace().nth(1).unwrap_or("");
    let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "code" => code = Some(percent_decode(v)),
                "state" => state = Some(percent_decode(v)),
                "error" => error = Some(percent_decode(v)),
                _ => {}
            }
        }
    }
    if let Some(err) = error {
        bail!("Google OAuth denied: {err}");
    }
    let code = code.filter(|s| !s.is_empty()).context("missing OAuth authorization code")?;
    let state = state.unwrap_or_default();
    Ok((code, state))
}

#[cfg(test)]
mod tests {
    #[test]
    fn youtube_description_lists_valid_chapters() {
        let ch = |v: &[(f64, &str)]| v.iter().map(|&(t, n)| (t, n.to_string())).collect::<Vec<_>>();
        assert_eq!(super::youtube_description(&[]), "Recorded with Clipr");
        // Trop peu de chapitres pour YouTube : liste omise.
        assert_eq!(super::youtube_description(&ch(&[(0.0, "Clip 1"), (40.0, "Clip 2")])), "Recorded with Clipr");
        assert_eq!(
            super::youtube_description(&ch(&[(12.5, "Clip 1"), (15.0, "Bookmark 1"), (95.0, "Clip 2"), (3725.0, "Clip 3")])),
            "Recorded with Clipr\n\n0:00 Start\n0:12 Clip 1\n1:35 Clip 2\n1:02:05 Clip 3"
        );
    }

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

    #[test]
    fn parses_oauth_callback_and_json_fields() {
        let req = "GET /?state=abc123&code=4%2F0AQlEd8_test%2Bcode HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        let (code, state) = parse_oauth_callback(req).unwrap();
        assert_eq!(code, "4/0AQlEd8_test+code");
        assert_eq!(state, "abc123");

        let denied = "GET /?error=access_denied HTTP/1.1\r\n\r\n";
        assert!(parse_oauth_callback(denied).is_err());

        let token_json = r#"{"access_token": "ya29.abc", "refresh_token": "1//03xyz", "expires_in": 3599}"#;
        assert_eq!(extract_json_string(token_json, "access_token").as_deref(), Some("ya29.abc"));
        assert_eq!(extract_json_string(token_json, "refresh_token").as_deref(), Some("1//03xyz"));

        let yt_json = r#"{"kind":"youtube#video","id":"dQw4w9WgXcQ"}"#;
        assert_eq!(extract_json_string(yt_json, "id").as_deref(), Some("dQw4w9WgXcQ"));

        assert_eq!(
            youtube_title_from_path(Path::new("C:\\Videos\\Valorant_2026-12-03_21-00-00.mp4")),
            "Valorant 2026-12-03 21-00-00"
        );
    }

    #[test]
    fn caches_links_in_ntfs_ads_and_preserves_mtime() {
        let dir = std::env::temp_dir().join(format!("clipr-links-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("clip.mp4");
        std::fs::write(&p, b"fake-mp4").unwrap();
        let before = std::fs::metadata(&p).unwrap().modified().unwrap();

        assert_eq!(cached_link(&p, UploadProvider::Catbox), None);
        assert!(!has_any_cached_link(&p));

        save_cached_link(&p, UploadProvider::Catbox, "https://files.catbox.moe/abc.mp4", "24h");
        save_cached_link(&p, UploadProvider::Youtube, "https://youtu.be/dQw4w9WgXcQ", "24h");
        assert_eq!(
            cached_link(&p, UploadProvider::Catbox).as_deref(),
            Some("https://files.catbox.moe/abc.mp4")
        );
        assert_eq!(
            cached_link(&p, UploadProvider::Youtube).as_deref(),
            Some("https://youtu.be/dQw4w9WgXcQ")
        );
        assert_eq!(cached_link(&p, UploadProvider::Discord), None);
        assert!(has_any_cached_link(&p));
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), before);

        // Un lien expiré n'est pas renvoyé.
        std::fs::write(links_stream(&p), b"litterbox|1|https://litter.catbox.moe/old.mp4\n").unwrap();
        assert_eq!(cached_link(&p, UploadProvider::Litterbox), None);
        assert!(!has_any_cached_link(&p));

        let before_clear = std::fs::metadata(&p).unwrap().modified().unwrap();
        clear_cached_links(&p);
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), before_clear);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_url_extract_url_and_youtube_chapters_edge_cases() {
        let p = parse_url("http://127.0.0.1:8080?key=1").unwrap();
        assert_eq!((p.host.as_str(), p.port, p.path.as_str()), ("127.0.0.1", 8080, "/?key=1"));
        let p2 = parse_url("https://example.com?next=https://other.com/x").unwrap();
        assert_eq!((p2.host.as_str(), p2.port, p2.path.as_str()), ("example.com", 443, "/?next=https://other.com/x"));

        let body = r#"{"url":null,"attachments":[{"url":"https://cdn.discordapp.com/attachments/1/2/clip.mp4"}]}"#;
        assert_eq!(
            extract_url_from_response(body).as_deref(),
            Some("https://cdn.discordapp.com/attachments/1/2/clip.mp4")
        );

        let desc = youtube_description(&[(5.0, "Clip 1".into()), (30.0, "Clip 2".into()), (60.0, "Clip 3".into())]);
        assert!(desc.contains("0:00 Clip 1\n0:30 Clip 2\n1:00 Clip 3"), "{desc}");
        assert!(!desc.contains("0:05"));
    }
}
