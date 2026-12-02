//! Journalisation `tracing` dans %APPDATA%\Clipr\clipr.log (+ stderr si console).
//!
//! Niveau : variable d'environnement `CLIPR_LOG` (error|warn|info|debug|trace),
//! `info` par défaut. Le fichier est tronqué au-delà de 5 Mo au démarrage.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use tracing::level_filters::LevelFilter;

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// Écrit dans le fichier et, optionnellement, sur stderr.
struct Tee {
    file: Mutex<std::fs::File>,
    stderr: bool,
}

struct TeeWriter<'a>(&'a Tee);

impl Write for TeeWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut f) = self.0.file.lock() {
            let _ = f.write_all(buf);
        }
        if self.0.stderr {
            let _ = std::io::stderr().write_all(buf);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if let Ok(mut f) = self.0.file.lock() {
            let _ = f.flush();
        }
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Tee {
    type Writer = TeeWriter<'a>;
    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter(self)
    }
}

pub fn init(dir: &Path, also_stderr: bool) -> Result<()> {
    let path = dir.join("clipr.log");
    let too_big = std::fs::metadata(&path).map(|m| m.len() > MAX_LOG_BYTES).unwrap_or(false);
    let file = OpenOptions::new()
        .create(true)
        .append(!too_big)
        .write(true)
        .truncate(too_big)
        .open(&path)?;
    let level = match std::env::var("CLIPR_LOG").unwrap_or_default().to_ascii_lowercase().as_str() {
        "error" => LevelFilter::ERROR,
        "warn" => LevelFilter::WARN,
        "debug" => LevelFilter::DEBUG,
        "trace" => LevelFilter::TRACE,
        _ => LevelFilter::INFO,
    };
    tracing_subscriber::fmt()
        .with_writer(Tee { file: Mutex::new(file), stderr: also_stderr })
        .with_ansi(false)
        .with_max_level(level)
        .with_thread_names(true)
        .init();
    install_panic_hook();
    Ok(())
}

/// Sans console (`windows_subsystem`) et avec `panic = "abort"`, une panique
/// disparaîtrait sans laisser de trace : on la journalise avant l'arrêt.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "?".into());
        let loc = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        tracing::error!(thread = thread.name().unwrap_or("?"), location = %loc, "PANIQUE : {msg}");
        default(info);
    }));
}
