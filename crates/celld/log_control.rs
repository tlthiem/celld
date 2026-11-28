// Fork addition (tlthiem/celld). Apache-2.0 license.

//! Log levels an operator can change while the node runs.
//!
//! Two settings, both read once at startup and both replaceable through
//! `POST /log-level` on the internal listener:
//!
//! - The tracing filter (`RUST_LOG`) decides which of celld's own events are
//!   written. The subscriber holds it in a reload layer, and
//!   [`set_filter`] swaps it.
//! - The console level (`CELLD_CONSOLE_LEVEL`) decides which `console.*`
//!   calls of a Worker become a `cell_console` line. It is a separate
//!   setting because every console line is an INFO event, whatever method
//!   wrote it: the tracing filter cannot tell `console.debug` from
//!   `console.error`.
//!
//! Neither setting affects a decision of the node. A console call below the
//! level still reaches tail Workers and telemetry.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::{anyhow, bail};
use tracing_subscriber::EnvFilter;

/// The longest filter `POST /log-level` accepts. A filter names a handful
/// of targets.
pub const MAX_FILTER_BYTES: usize = 1024;

/// Which `console.*` calls are written, from nothing to everything.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[repr(u8)]
pub enum ConsoleLevel {
    Off = 0,
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
}

impl ConsoleLevel {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "error" => Some(Self::Error),
            "warn" => Some(Self::Warn),
            "info" => Some(Self::Info),
            "debug" => Some(Self::Debug),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }

    /// The level of one console method. `console.log` is an info line.
    fn of_method(method: &str) -> Self {
        match method {
            "error" => Self::Error,
            "warn" => Self::Warn,
            "debug" => Self::Debug,
            _ => Self::Info,
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Off,
            1 => Self::Error,
            2 => Self::Warn,
            3 => Self::Info,
            _ => Self::Debug,
        }
    }
}

/// Everything is written by default, as before this setting existed.
static CONSOLE_LEVEL: AtomicU8 = AtomicU8::new(ConsoleLevel::Debug as u8);

pub fn console_level() -> ConsoleLevel {
    ConsoleLevel::from_u8(CONSOLE_LEVEL.load(Ordering::Relaxed))
}

pub fn set_console_level(level: ConsoleLevel) {
    CONSOLE_LEVEL.store(level as u8, Ordering::Relaxed);
}

/// Whether a call of `console.<method>` is written at the current level.
/// One atomic load: the check runs on every console call of every isolate.
pub fn console_enabled(method: &str) -> bool {
    ConsoleLevel::of_method(method) as u8 <= CONSOLE_LEVEL.load(Ordering::Relaxed)
}

/// Parse `CELLD_CONSOLE_LEVEL`. Unset selects `debug`.
pub fn console_level_from_env() -> anyhow::Result<ConsoleLevel> {
    parse_console_level(crate::env_vars::value("CELLD_CONSOLE_LEVEL")?.as_deref())
}

#[doc(hidden)]
pub fn parse_console_level(value: Option<&str>) -> anyhow::Result<ConsoleLevel> {
    match value {
        None => Ok(ConsoleLevel::Debug),
        Some(value) => ConsoleLevel::parse(value).ok_or_else(|| {
            anyhow!("CELLD_CONSOLE_LEVEL must be off, error, warn, info or debug, not {value:?}")
        }),
    }
}

type Reload = Box<dyn Fn(EnvFilter) -> Result<(), String> + Send + Sync>;

struct FilterControl {
    reload: Reload,
    current: Mutex<String>,
}

static FILTER: OnceLock<FilterControl> = OnceLock::new();

/// Called once by the process that installed the subscriber. `reload`
/// replaces the subscriber's filter; `initial` is the filter it started
/// with. A second call changes nothing.
pub fn install_filter(reload: Reload, initial: String) {
    let _ = FILTER.set(FilterControl {
        reload,
        current: Mutex::new(initial),
    });
}

/// The filter in force, as it was given. `None` in a process that installed
/// no reloadable subscriber.
pub fn filter() -> Option<String> {
    FILTER
        .get()
        .map(|control| control.current.lock().unwrap().clone())
}

/// Check a filter without applying it. `EnvFilter::try_new` accepts some
/// strings that select nothing, so an empty filter is refused here: an
/// operator who sends one would silence the node without an error.
pub fn parse_filter(filter: &str) -> anyhow::Result<EnvFilter> {
    let filter = filter.trim();
    if filter.is_empty() {
        bail!("the filter is empty");
    }
    if filter.len() > MAX_FILTER_BYTES {
        bail!("the filter is longer than {MAX_FILTER_BYTES} bytes");
    }
    EnvFilter::try_new(filter).map_err(|error| anyhow!("invalid filter {filter:?}: {error}"))
}

/// Replace the tracing filter of the running process.
pub fn set_filter(filter: &str) -> anyhow::Result<()> {
    let parsed = parse_filter(filter)?;
    let control = FILTER
        .get()
        .ok_or_else(|| anyhow!("this process has no reloadable log filter"))?;
    // Held across the reload, so two callers cannot leave `current` naming
    // the filter that lost.
    let mut current = control.current.lock().unwrap();
    (control.reload)(parsed).map_err(|error| anyhow!("the log filter did not reload: {error}"))?;
    *current = filter.trim().to_string();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_levels_order_from_off_to_debug() {
        assert_eq!(ConsoleLevel::parse("warn"), Some(ConsoleLevel::Warn));
        assert_eq!(ConsoleLevel::parse("WARN"), None);
        assert_eq!(ConsoleLevel::parse("trace"), None);
        for level in ["off", "error", "warn", "info", "debug"] {
            assert_eq!(ConsoleLevel::parse(level).unwrap().as_str(), level);
        }
        assert!(ConsoleLevel::Off < ConsoleLevel::Error);
        assert!(ConsoleLevel::Info < ConsoleLevel::Debug);
    }

    #[test]
    fn console_method_maps_to_a_level() {
        assert_eq!(ConsoleLevel::of_method("log"), ConsoleLevel::Info);
        assert_eq!(ConsoleLevel::of_method("info"), ConsoleLevel::Info);
        assert_eq!(ConsoleLevel::of_method("debug"), ConsoleLevel::Debug);
        assert_eq!(ConsoleLevel::of_method("warn"), ConsoleLevel::Warn);
        assert_eq!(ConsoleLevel::of_method("error"), ConsoleLevel::Error);
    }

    #[test]
    fn console_level_setting_is_strict() {
        assert_eq!(parse_console_level(None).unwrap(), ConsoleLevel::Debug);
        assert_eq!(parse_console_level(Some("off")).unwrap(), ConsoleLevel::Off);
        let error = parse_console_level(Some("verbose"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("CELLD_CONSOLE_LEVEL"), "{error}");
    }

    // One test owns the process-wide level, so no other test races it.
    #[test]
    fn console_gate_follows_the_level() {
        let before = console_level();
        set_console_level(ConsoleLevel::Warn);
        assert!(console_enabled("error"));
        assert!(console_enabled("warn"));
        assert!(!console_enabled("log"));
        assert!(!console_enabled("info"));
        assert!(!console_enabled("debug"));
        set_console_level(ConsoleLevel::Off);
        assert!(!console_enabled("error"));
        set_console_level(ConsoleLevel::Debug);
        assert!(console_enabled("debug"));
        set_console_level(before);
    }

    #[test]
    fn filters_are_checked_before_they_apply() {
        assert!(parse_filter("info").is_ok());
        assert!(parse_filter("warn,celld::pool=debug,store=trace").is_ok());
        assert!(parse_filter(" info ").is_ok());
        assert!(parse_filter("").is_err());
        assert!(parse_filter("   ").is_err());
        assert!(parse_filter("celld=loud").is_err());
        assert!(parse_filter(&"a".repeat(MAX_FILTER_BYTES + 1)).is_err());
    }
}
