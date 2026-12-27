//! Persistence of the `[agent]` section in
//! `~/.config/duckanything/duckanything.toml`.
//!
//! The file is shared with future global settings (e.g. `[ui]`), so reads and
//! writes go through a `toml::Table` round-trip that only touches the
//! `[agent]` table and preserves every other section. The base directory is
//! injectable so tests use a temporary directory instead of the real home.
//!
//! Consumed by the GUI Agent panel (step 2); not wired up yet.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use duckanything_agent::types::AgentConfig;
use serde::Deserialize;

/// The fixed file name used for GUI-side persistence.
const FILE_NAME: &str = "duckanything.toml";
const SECTION: &str = "agent";

/// Production base directory: `~/.config/duckanything`.
pub fn default_base() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("duckanything")
}

/// Full path of the config file under `base`.
pub fn config_path(base: &Path) -> PathBuf {
    base.join(FILE_NAME)
}

/// Deserialization view of `[agent]` with per-field defaults so a partial
/// section (missing keys) never fails.
#[derive(Deserialize, Default)]
#[serde(default)]
struct AgentSection {
    base_url: String,
    api_key: String,
    model: String,
    send_samples: bool,
    // Iteration order becomes the order displayed in the settings dialog.
    headers: std::collections::BTreeMap<String, String>,
}

/// Loads the `[agent]` section from `base/duckanything.toml`. A missing file
/// (or missing section) yields the default (unconfigured) config; a malformed
/// file is an error.
pub fn load(base: &Path) -> Result<AgentConfig, std::io::Error> {
    let path = config_path(base);
    if !path.exists() {
        return Ok(AgentConfig::default());
    }
    let text = fs::read_to_string(&path)?;
    let root: toml::Table = toml::from_str(&text)
        .map_err(|e| std::io::Error::other(format!("parsing {}: {e}", path.display())))?;
    let Some(section) = root.get(SECTION) else {
        return Ok(AgentConfig::default());
    };
    let parsed: AgentSection = section.clone().try_into().map_err(|e| {
        std::io::Error::other(format!("parsing [agent] in {}: {e}", path.display()))
    })?;
    Ok(AgentConfig {
        base_url: parsed.base_url,
        api_key: parsed.api_key,
        model: parsed.model,
        send_samples: parsed.send_samples,
        custom_headers: parsed.headers.into_iter().collect(),
    })
}

/// Writes the `[agent]` section to `base/duckanything.toml`, creating the
/// directory if needed. Other sections of the existing file are preserved.
pub fn save(base: &Path, cfg: &AgentConfig) -> Result<(), std::io::Error> {
    let path = config_path(base);
    let mut root: toml::Table = if path.exists() {
        let text = fs::read_to_string(&path)?;
        toml::from_str(&text)
            .map_err(|e| std::io::Error::other(format!("parsing {}: {e}", path.display())))?
    } else {
        toml::Table::new()
    };

    let mut section = toml::Table::new();
    section.insert(
        "base_url".to_string(),
        toml::Value::String(cfg.base_url.clone()),
    );
    section.insert(
        "api_key".to_string(),
        toml::Value::String(cfg.api_key.clone()),
    );
    section.insert("model".to_string(), toml::Value::String(cfg.model.clone()));
    section.insert(
        "send_samples".to_string(),
        toml::Value::Boolean(cfg.send_samples),
    );
    if !cfg.custom_headers.is_empty() {
        let mut headers = toml::Table::new();
        for (key, value) in &cfg.custom_headers {
            headers.insert(key.clone(), toml::Value::String(value.clone()));
        }
        section.insert("headers".to_string(), toml::Value::Table(headers));
    }
    root.insert(SECTION.to_string(), toml::Value::Table(section));

    fs::create_dir_all(base)?;
    let text = toml::to_string_pretty(&root)
        .map_err(|e| std::io::Error::other(format!("serializing config: {e}")))?;
    fs::write(&path, text)
}

/// Whether the agent is configured enough to be used: both `base_url` and
/// `model` must be non-blank. Otherwise the GUI shows the guide state.
pub fn is_configured(cfg: &AgentConfig) -> bool {
    !cfg.base_url.trim().is_empty() && !cfg.model.trim().is_empty()
}

/// Reads the optional `[ui] language` setting from `base/duckanything.toml`.
/// Only that key is inspected; malformed files and missing sections/keys
/// yield `None`.
pub fn load_language(base: &Path) -> Option<String> {
    let text = fs::read_to_string(config_path(base)).ok()?;
    let root: toml::Table = toml::from_str(&text).ok()?;
    let language = root
        .get("ui")?
        .as_table()?
        .get("language")?
        .as_str()?
        .trim();
    if language.is_empty() {
        None
    } else {
        Some(language.to_string())
    }
}

/// Normalizes a language tag (`zh`, `zh-CN`, `zh_CN`, `zh-Hans-CN`, `en`,
/// `en-US`, …) to one of the shipped locale identifiers (`zh-CN` / `en`).
/// Unsupported values yield `None` so callers can fall back.
pub fn normalize_language(tag: &str) -> Option<&'static str> {
    let normalized = tag.trim().replace('_', "-").to_ascii_lowercase();
    if normalized == "zh" || normalized.starts_with("zh-") {
        Some("zh-CN")
    } else if normalized == "en" || normalized.starts_with("en-") {
        Some("en")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample() -> AgentConfig {
        AgentConfig {
            base_url: "https://api.deepseek.com/v1".to_string(),
            api_key: "sk-test".to_string(),
            model: "deepseek-chat".to_string(),
            send_samples: true,
            custom_headers: vec![("x-opencode-session".to_string(), "sess-123".to_string())],
        }
    }

    #[test]
    fn load_missing_file() {
        let dir = tempdir().unwrap();
        let cfg = load(dir.path()).unwrap();
        assert_eq!(cfg, AgentConfig::default());
    }

    #[test]
    fn load_parse() {
        let dir = tempdir().unwrap();
        fs::write(
            config_path(dir.path()),
            r#"
[agent]
base_url = "https://api.deepseek.com/v1"
api_key = "sk-test"
model = "deepseek-chat"
send_samples = true

[agent.headers]
x-opencode-session = "sess-123"
"#,
        )
        .unwrap();
        let cfg = load(dir.path()).unwrap();
        assert_eq!(cfg, sample());
    }

    #[test]
    fn load_partial() {
        let dir = tempdir().unwrap();
        fs::write(
            config_path(dir.path()),
            r#"
[agent]
model = "deepseek-chat"
"#,
        )
        .unwrap();
        let cfg = load(dir.path()).unwrap();
        assert_eq!(cfg.model, "deepseek-chat");
        assert_eq!(cfg.base_url, "");
        assert_eq!(cfg.api_key, "");
        assert!(!cfg.send_samples);
    }

    #[test]
    fn load_preserves_other_sections() {
        let dir = tempdir().unwrap();
        fs::write(
            config_path(dir.path()),
            r#"
[ui]
theme = "dark"
font_size = 14

[agent]
base_url = "https://example.test/v1"
api_key = "sk-other"
model = "m1"
send_samples = false

[other]
flag = true
"#,
        )
        .unwrap();
        let cfg = load(dir.path()).unwrap();
        assert_eq!(cfg.base_url, "https://example.test/v1");
        assert_eq!(cfg.api_key, "sk-other");
        assert_eq!(cfg.model, "m1");
        assert!(!cfg.send_samples);
    }

    #[test]
    fn save_roundtrip() {
        let dir = tempdir().unwrap();
        fs::write(
            config_path(dir.path()),
            r#"
[ui]
theme = "dark"
"#,
        )
        .unwrap();
        save(dir.path(), &sample()).unwrap();
        let cfg = load(dir.path()).unwrap();
        assert_eq!(cfg, sample());

        // Other sections survive the write.
        let text = fs::read_to_string(config_path(dir.path())).unwrap();
        let root: toml::Table = toml::from_str(&text).unwrap();
        let ui = root.get("ui").and_then(|v| v.as_table()).unwrap();
        assert_eq!(ui.get("theme").and_then(|v| v.as_str()), Some("dark"));
    }

    #[test]
    fn save_creates_dir() {
        let dir = tempdir().unwrap();
        let base = dir.path().join("nested").join("duckanything");
        assert!(!base.exists());
        save(&base, &sample()).unwrap();
        assert!(config_path(&base).exists());
        assert_eq!(load(&base).unwrap(), sample());
    }

    #[test]
    fn save_io_error() {
        let dir = tempdir().unwrap();
        // Point `base` at a regular file so directory creation fails.
        let base = dir.path().join("not-a-dir");
        fs::write(&base, "x").unwrap();
        let err = save(&base, &sample()).unwrap_err();
        assert!(matches!(
            err.kind(),
            std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotADirectory
        ));
    }

    #[test]
    fn is_configured() {
        let mut cfg = AgentConfig::default();
        assert!(!super::is_configured(&cfg));

        cfg.base_url = "   ".to_string();
        cfg.model = "m".to_string();
        assert!(!super::is_configured(&cfg));

        cfg.base_url = "https://example.test/v1".to_string();
        cfg.model = "  ".to_string();
        assert!(!super::is_configured(&cfg));

        cfg.model = "deepseek-chat".to_string();
        assert!(super::is_configured(&cfg));
    }

    #[test]
    fn load_language_reads_ui_section() {
        let dir = tempdir().unwrap();
        assert_eq!(load_language(dir.path()), None);

        fs::write(
            config_path(dir.path()),
            r#"
[ui]
language = "zh_CN"
theme = "dark"
"#,
        )
        .unwrap();
        assert_eq!(load_language(dir.path()).as_deref(), Some("zh_CN"));
    }

    #[test]
    fn load_language_missing_or_invalid_is_none() {
        let dir = tempdir().unwrap();
        fs::write(config_path(dir.path()), "[agent]\nmodel = \"m\"\n").unwrap();
        assert_eq!(load_language(dir.path()), None);

        fs::write(config_path(dir.path()), "[ui]\nlanguage = \"  \"\n").unwrap();
        assert_eq!(load_language(dir.path()), None);

        fs::write(config_path(dir.path()), "not = [valid toml").unwrap();
        assert_eq!(load_language(dir.path()), None);
    }

    #[test]
    fn normalize_language_tags() {
        assert_eq!(normalize_language("zh"), Some("zh-CN"));
        assert_eq!(normalize_language("zh-CN"), Some("zh-CN"));
        assert_eq!(normalize_language("zh_CN"), Some("zh-CN"));
        assert_eq!(normalize_language("zh-Hans-CN"), Some("zh-CN"));
        assert_eq!(normalize_language("en"), Some("en"));
        assert_eq!(normalize_language("EN_us"), Some("en"));
        assert_eq!(normalize_language("fr-FR"), None);
        assert_eq!(normalize_language(""), None);
    }
}
