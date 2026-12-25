//! Logging facade over the [`log`] crate. The macros keep the `include/log.h`
//! names so Rust call sites match C. The `silent` feature no-ops them, C's
//! `-DENABLE_LOG_SILENT` equivalent.
//!
//! `RUST_LOG` sets the level (`RUST_LOG=debug` enables `pr_debug!` in release).
//! Output is one JSON object per line, Loki-compatible.

use std::io::Write;

/// Install `env_logger` with JSON output. `try_init` no-ops after the first
/// success, so repeated calls are safe.
pub fn init() {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format(json_format)
        .try_init();
}

fn json_format(buf: &mut env_logger::fmt::Formatter, record: &log::Record) -> std::io::Result<()> {
    writeln!(
        buf,
        r#"{{"ts":"{}","level":"{}","target":"{}","msg":"{}"}}"#,
        buf.timestamp(),
        record.level(),
        record.target(),
        json_escape(&record.args().to_string()),
    )
}

/// ponytail: inline JSON escape. Stdlib has no equivalent without
/// pulling `serde_json`. Handles the chars that break JSON parsers:
/// quote, backslash, CR, LF, TAB. Upgrade to a single-pass loop if
/// log throughput ever matters.
fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

/// Log an informational message, initializing the logger on first use.
#[cfg(not(feature = "silent"))]
#[macro_export]
macro_rules! pr_info {
    ($($arg:tt)*) => {{
        $crate::log::init();
        log::info!($($arg)*);
    }};
}

/// No-op form of `pr_info` when the `silent` feature is enabled.
#[cfg(feature = "silent")]
#[macro_export]
macro_rules! pr_info { ($($arg:tt)*) => {{ let _ = format_args!($($arg)*); }}; }

/// Log a warning, initializing the logger on first use.
#[cfg(not(feature = "silent"))]
#[macro_export]
macro_rules! pr_warn {
    ($($arg:tt)*) => {{
        $crate::log::init();
        log::warn!($($arg)*);
    }};
}

/// No-op form of `pr_warn` when the `silent` feature is enabled.
#[cfg(feature = "silent")]
#[macro_export]
macro_rules! pr_warn { ($($arg:tt)*) => {{ let _ = format_args!($($arg)*); }}; }

/// Log an error, initializing the logger on first use.
#[cfg(not(feature = "silent"))]
#[macro_export]
macro_rules! pr_err {
    ($($arg:tt)*) => {{
        $crate::log::init();
        log::error!($($arg)*);
    }};
}

/// No-op form of `pr_err` when the `silent` feature is enabled.
#[cfg(feature = "silent")]
#[macro_export]
macro_rules! pr_err { ($($arg:tt)*) => {{ let _ = format_args!($($arg)*); }}; }

/// Filtered by the `log` crate via `RUST_LOG=debug`. Not gated by
/// `debug_assertions`, so a release build with the filter sees debug output.
#[macro_export]
macro_rules! pr_debug {
    ($($arg:tt)*) => {{
        $crate::log::init();
        log::debug!($($arg)*);
    }};
}

#[cfg(test)]
mod tests {
    /// All four macros must compile and run without panicking.
    /// JSON output is emitted to stderr (one object per line).
    #[test]
    fn all_macros_compile_and_run() {
        pr_info!("zero-arg info");
        pr_info!("with arg: {}", 42);
        pr_warn!("zero-arg warn");
        pr_warn!("with arg: {}", "x");
        pr_err!("zero-arg err");
        pr_err!("with arg: {}", -1i32);
        pr_debug!("zero-arg debug");
        pr_debug!("with arg: {}", 0.5_f32);
    }
}
