//! Env-driven configuration, read once and cached.
//!
//! The data home is **env-driven** (`WYLDE_ORGANIZE_DATA_DIR`, injected by the
//! lifecycle daemon from Core-owned `service_paths.json`) — the undo journal
//! lives there, never inside the service folder. With no daemon (standalone /
//! tests) it falls back to `$WYLDE_ROOT/data/organize`, then `./data/organize`.

use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct Config {
    /// Where the append-only undo journal (and optional hash cache) live.
    pub data_dir: PathBuf,
    /// Whether the brokered LLM grouping pass may run at all.
    /// `WYLDE_ORGANIZE_LLM_ENABLED`, default `true`. Even when enabled it is
    /// only spent on files the deterministic categoriser can't place, and
    /// ALWAYS through the `wylde-ollama` broker — never direct Ollama.
    pub llm_enabled: bool,
    /// Model handed to `ollama.chat`. `None` => let the broker reuse the
    /// resident model. `WYLDE_ORGANIZE_LLM_MODEL`.
    pub llm_model: Option<String>,
    /// "Unused" threshold in days (mtime-based). `WYLDE_ORGANIZE_STALE_DAYS`,
    /// default 180.
    pub stale_days: u64,
    /// Additive-only user "never touch" paths, appended to the hard denylist
    /// (`;`-separated `WYLDE_ORGANIZE_PROTECT_EXTRA`). Users may extend the
    /// denylist, never shrink it.
    pub protect_extra: Vec<PathBuf>,
}

impl Config {
    fn load() -> Self {
        Self {
            data_dir: resolve_data_dir(),
            llm_enabled: env_bool("WYLDE_ORGANIZE_LLM_ENABLED", true),
            llm_model: std::env::var("WYLDE_ORGANIZE_LLM_MODEL")
                .ok()
                .filter(|s| !s.is_empty()),
            stale_days: env_parse("WYLDE_ORGANIZE_STALE_DAYS", 180),
            protect_extra: std::env::var("WYLDE_ORGANIZE_PROTECT_EXTRA")
                .ok()
                .map(|s| {
                    s.split(';')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    pub fn get() -> &'static Self {
        static CFG: OnceLock<Config> = OnceLock::new();
        CFG.get_or_init(Self::load)
    }
}

fn resolve_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("WYLDE_ORGANIZE_DATA_DIR") {
        let p = PathBuf::from(dir);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    let root = std::env::var_os("WYLDE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    root.join("data").join("organize")
}

fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(s) => matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        Err(_) => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let cfg = Config::load();
        assert!(cfg.data_dir.ends_with("organize"));
        assert_eq!(cfg.stale_days, 180);
    }
}
