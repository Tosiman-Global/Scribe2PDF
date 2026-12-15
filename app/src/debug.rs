use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

static DEBUG_ENABLED: AtomicBool = AtomicBool::new(false);
static START_TIME: OnceLock<Instant> = OnceLock::new();

/// Initializes terminal debug logging from CLI flags, environment (`SCRIBE2PDF_DEBUG`),
/// and whether stdout/stderr is attached to an interactive terminal.
/// Returns the remaining CLI arguments with `--debug` / `-v` / `--verbose` / `--quiet` / `-q` stripped.
pub fn init_debug_logging(raw_args: &[String]) -> Vec<String> {
    let _ = START_TIME.get_or_init(Instant::now);

    let mut force_on = std::env::var("SCRIBE2PDF_DEBUG")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false);
    let mut force_off = false;
    let mut cleaned = Vec::with_capacity(raw_args.len());

    for arg in raw_args {
        match arg.as_str() {
            "--debug" | "--verbose" | "-v" => force_on = true,
            "--quiet" | "-q" => force_off = true,
            _ => cleaned.push(arg.clone()),
        }
    }

    let enabled = if force_off {
        false
    } else if force_on {
        true
    } else {
        std::io::stderr().is_terminal() || std::io::stdout().is_terminal()
    };

    DEBUG_ENABLED.store(enabled, Ordering::Relaxed);
    if enabled {
        log_line(
            "INIT",
            &format!(
                "Terminal debugging enabled ({} v{}, os={}, arch={})",
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        );
    }

    cleaned
}

#[inline]
pub fn is_enabled() -> bool {
    DEBUG_ENABLED.load(Ordering::Relaxed)
}

pub fn set_enabled(enabled: bool) {
    let _ = START_TIME.get_or_init(Instant::now);
    DEBUG_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn log_line(tag: &str, msg: &str) {
    if !is_enabled() {
        return;
    }
    let start = START_TIME.get_or_init(Instant::now);
    let elapsed = start.elapsed().as_secs_f64();
    eprintln!("[DEBUG +{elapsed:7.3}s] [{tag}] {msg}");
}

#[macro_export]
macro_rules! debug_log {
    ($tag:expr, $($arg:tt)*) => {{
        if $crate::debug::is_enabled() {
            $crate::debug::log_line($tag, &format!($($arg)*));
        }
    }};
}
