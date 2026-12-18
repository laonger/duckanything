//! Wave 2 Lane A: security (path validation, readonly check, layered config).
//!
//! This module is a public API surface consumed by later waves (engine, CLI);
//! until then the items are intentionally unused, so dead-code warnings are
//! suppressed at module scope.

#![allow(dead_code)]

use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::DuckAnythingError;

/// Environment variable names for layered configuration.
pub const ENV_MAX_ROWS: &str = "DUCKANYTHING_MAX_ROWS";
pub const ENV_TIMEOUT_SECS: &str = "DUCKANYTHING_TIMEOUT_SECS";
pub const ENV_ALLOW_DIR: &str = "DUCKANYTHING_ALLOW_DIR";
pub const ENV_EXPORT_DIR: &str = "DUCKANYTHING_EXPORT_DIR";

/// Read-only SQL prefixes (ASCII, case-insensitive).
const READONLY_PREFIXES: [&str; 3] = ["SELECT", "WITH", "FROM"];

/// Returns `true` if `sql` is a read-only statement.
///
/// Rules (design final):
/// - Leading/trailing whitespace and trailing semicolons are trimmed first.
/// - The statement must start with `SELECT`, `WITH`, or `FROM`
///   (ASCII, case-insensitive).
/// - No string-level semicolon inspection: multi-statement safety is enforced
///   by the engine layer's `prepare()`; this only checks the prefix.
pub fn is_readonly_sql(sql: &str) -> bool {
    let trimmed = sql.trim().trim_end_matches(';').trim_end();
    if trimmed.is_empty() {
        return false;
    }
    let upper = trimmed.to_ascii_uppercase();
    READONLY_PREFIXES.iter().any(|p| upper.starts_with(p))
}

/// Returns `true` when `path` is a remote URL (`s3://`, `http://`, or
/// `https://`, matched case-insensitively).
///
/// Remote paths bypass [`validate_path`] (no local filesystem access) and are
/// read through DuckDB's `httpfs` extension.
pub fn is_remote_path(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    lower.starts_with("s3://") || lower.starts_with("http://") || lower.starts_with("https://")
}

/// Validates that `path` exists, is a regular file, and is readable.
///
/// When `allow_dir` is `Some`, the canonicalized path must be inside the
/// canonicalized allow directory; `..` traversal is rejected naturally after
/// canonicalization. When `allow_dir` is `None`, no directory restriction is
/// applied (design final).
pub fn validate_path(path: &Path, allow_dir: Option<&Path>) -> Result<(), DuckAnythingError> {
    let meta = fs::metadata(path).map_err(|e| {
        DuckAnythingError::PathValidation(format!("cannot access '{}': {e}", path.display()))
    })?;
    if !meta.is_file() {
        return Err(DuckAnythingError::PathValidation(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    fs::File::open(path).map_err(|e| {
        DuckAnythingError::PathValidation(format!("'{}' is not readable: {e}", path.display()))
    })?;

    if let Some(dir) = allow_dir {
        let canonical_path = path.canonicalize().map_err(|e| {
            DuckAnythingError::PathValidation(format!(
                "cannot canonicalize '{}': {e}",
                path.display()
            ))
        })?;
        let canonical_dir = dir.canonicalize().map_err(|e| {
            DuckAnythingError::PathValidation(format!(
                "cannot canonicalize allow_dir '{}': {e}",
                dir.display()
            ))
        })?;
        if !canonical_path.starts_with(&canonical_dir) {
            return Err(DuckAnythingError::PathValidation(format!(
                "'{}' is outside the allowed directory '{}'",
                path.display(),
                dir.display()
            )));
        }
    }
    Ok(())
}

/// Returns the default export directory: `<system temp>/duckanything`,
/// creating it if it does not exist.
///
/// Used when `DUCKANYTHING_EXPORT_DIR` / `Config::export_dir` is not set, so
/// exports are constrained to a safe, writable location by default.
pub fn default_export_dir() -> Result<PathBuf, DuckAnythingError> {
    let dir = env::temp_dir().join("duckanything");
    fs::create_dir_all(&dir).map_err(|e| {
        DuckAnythingError::PathValidation(format!(
            "cannot create default export directory '{}': {e}",
            dir.display()
        ))
    })?;
    Ok(dir)
}

/// Lexically normalizes a path: drops `.` components and resolves `..`
/// against the preceding normal component. Purely textual (no filesystem
/// access, no symlink resolution) — symlinks in the surviving prefix are
/// resolved later by `canonicalize`.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let poppable = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if !(poppable && out.pop()) {
                    out.push(Component::ParentDir);
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolves the canonical form of an export target that may not exist yet.
///
/// If the target exists, it is canonicalized directly (resolving symlinks).
/// Otherwise the path is lexically normalized (`./` / `..`), its parent is
/// canonicalized, and the file name is appended. A missing (or non-directory)
/// parent yields a `PathValidation` error.
fn resolve_export_target(target: &Path) -> Result<PathBuf, DuckAnythingError> {
    let normalized = lexical_normalize(target);
    if let Ok(canonical) = normalized.canonicalize() {
        return Ok(canonical);
    }
    let parent = match normalized.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let file_name = normalized.file_name().ok_or_else(|| {
        DuckAnythingError::PathValidation(format!(
            "export target '{}' has no file name",
            target.display()
        ))
    })?;
    let canonical_parent = parent.canonicalize().map_err(|e| {
        DuckAnythingError::PathValidation(format!(
            "export target parent directory '{}' does not exist: {e}",
            parent.display()
        ))
    })?;
    Ok(canonical_parent.join(file_name))
}

/// Validates the parts of an export target check that do not depend on the
/// export-directory whitelist.
///
/// Checks, in order:
/// 1. `target` names a file.
/// 2. The target's parent directory exists.
/// 3. The target does not collide with any mounted data source.
/// 4. A pre-existing target is a file and is only replaced when `overwrite`.
///
/// Shared by [`validate_export_path`] and `allow_any_path` exports (a target
/// explicitly chosen by the user in a native file dialog).
pub fn validate_export_target_common(
    target: &Path,
    overwrite: bool,
    mounted_paths: &[PathBuf],
) -> Result<(), DuckAnythingError> {
    if target.file_name().is_none() {
        return Err(DuckAnythingError::PathValidation(format!(
            "export target '{}' has no file name",
            target.display()
        )));
    }

    let canonical_target = resolve_export_target(target)?;

    for mounted in mounted_paths {
        let Ok(canonical_mounted) = mounted.canonicalize() else {
            continue;
        };
        if canonical_mounted == canonical_target {
            return Err(DuckAnythingError::PathValidation(format!(
                "export target '{}' collides with a mounted data source",
                target.display()
            )));
        }
    }

    if let Ok(meta) = fs::metadata(&canonical_target) {
        if meta.is_dir() {
            return Err(DuckAnythingError::PathValidation(format!(
                "export target '{}' is a directory",
                target.display()
            )));
        }
        if !overwrite {
            return Err(DuckAnythingError::PathValidation(format!(
                "export target '{}' already exists (pass overwrite to replace it)",
                target.display()
            )));
        }
    }

    Ok(())
}

/// Validates that `target` is a legal export destination.
///
/// Runs [`validate_export_target_common`] (file name, parent dir, mounted
/// collision, overwrite gate), then checks the export directory (`export_dir`,
/// or the auto-created default) exists and the resolved target is inside it.
pub fn validate_export_path(
    target: &Path,
    export_dir: Option<&Path>,
    overwrite: bool,
    mounted_paths: &[PathBuf],
) -> Result<(), DuckAnythingError> {
    validate_export_target_common(target, overwrite, mounted_paths)?;

    let export_dir = match export_dir {
        Some(dir) => dir.to_path_buf(),
        None => default_export_dir()?,
    };
    let canonical_export_dir = export_dir.canonicalize().map_err(|e| {
        DuckAnythingError::PathValidation(format!(
            "cannot access export directory '{}': {e}",
            export_dir.display()
        ))
    })?;

    let canonical_target = resolve_export_target(target)?;

    if canonical_target == canonical_export_dir {
        return Err(DuckAnythingError::PathValidation(format!(
            "export target '{}' is the export directory itself, expected a file inside it",
            target.display()
        )));
    }
    if !canonical_target.starts_with(&canonical_export_dir) {
        return Err(DuckAnythingError::PathValidation(format!(
            "export target '{}' is outside the allowed export directory '{}'",
            target.display(),
            export_dir.display()
        )));
    }

    Ok(())
}

/// Validates an SQL identifier / view name: non-empty, `[a-z0-9_]+`, and not
/// starting with an ASCII digit.
pub fn validate_identifier(name: &str) -> Result<(), DuckAnythingError> {
    let valid = !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if valid {
        Ok(())
    } else {
        Err(DuckAnythingError::PathValidation(format!(
            "identifier '{name}' is not valid (must match [a-z0-9_]+ and not start with a digit)"
        )))
    }
}

/// Layered runtime configuration.
///
/// Precedence: built-in defaults < environment variables < CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Maximum rows returned by a query. Default: 100.
    pub max_rows: usize,
    /// Query timeout in seconds. Default: 30.
    pub timeout_secs: u64,
    /// Optional directory restriction for data files. Default: None.
    pub allow_dir: Option<PathBuf>,
    /// Optional directory restriction for exported files. Default: None
    /// (which means `<system temp>/duckanything`).
    pub export_dir: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_rows: 100,
            timeout_secs: 30,
            allow_dir: None,
            export_dir: None,
        }
    }
}

/// Partial configuration: only fields explicitly set are applied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigPartial {
    pub max_rows: Option<usize>,
    pub timeout_secs: Option<u64>,
    pub allow_dir: Option<PathBuf>,
    pub export_dir: Option<PathBuf>,
}

impl Config {
    /// Combines configuration layers: built-in defaults, then `env_override`,
    /// then `cli` (highest precedence).
    pub fn from_layers(env_override: Option<ConfigPartial>, cli: Option<ConfigPartial>) -> Config {
        let mut cfg = Config::default();
        if let Some(env) = env_override {
            cfg.apply(env);
        }
        if let Some(cli) = cli {
            cfg.apply(cli);
        }
        cfg
    }

    /// Loads configuration from the `DUCKANYTHING_*` environment variables,
    /// then applies optional CLI overrides.
    ///
    /// Invalid environment values (e.g. non-numeric) yield a `Config` error.
    pub fn from_env(cli: Option<ConfigPartial>) -> Result<Config, DuckAnythingError> {
        let env_partial = read_env_partial()?;
        Ok(Config::from_layers(Some(env_partial), cli))
    }

    fn apply(&mut self, partial: ConfigPartial) {
        if let Some(v) = partial.max_rows {
            self.max_rows = v;
        }
        if let Some(v) = partial.timeout_secs {
            self.timeout_secs = v;
        }
        if let Some(v) = partial.allow_dir {
            self.allow_dir = Some(v);
        }
        if let Some(v) = partial.export_dir {
            self.export_dir = Some(v);
        }
    }
}

/// Reads the four `DUCKANYTHING_*` environment variables into a partial
/// config. Missing variables are skipped; empty paths are treated as unset;
/// invalid numeric values are a `Config` error.
fn read_env_partial() -> Result<ConfigPartial, DuckAnythingError> {
    let mut partial = ConfigPartial::default();
    if let Ok(raw) = env::var(ENV_MAX_ROWS) {
        partial.max_rows = Some(raw.parse::<usize>().map_err(|e| {
            DuckAnythingError::Config(format!("{ENV_MAX_ROWS}='{raw}' is not a valid usize: {e}"))
        })?);
    }
    if let Ok(raw) = env::var(ENV_TIMEOUT_SECS) {
        partial.timeout_secs = Some(raw.parse::<u64>().map_err(|e| {
            DuckAnythingError::Config(format!(
                "{ENV_TIMEOUT_SECS}='{raw}' is not a valid u64: {e}"
            ))
        })?);
    }
    if let Ok(raw) = env::var(ENV_ALLOW_DIR)
        && !raw.trim().is_empty()
    {
        partial.allow_dir = Some(PathBuf::from(raw));
    }
    if let Ok(raw) = env::var(ENV_EXPORT_DIR)
        && !raw.trim().is_empty()
    {
        partial.export_dir = Some(PathBuf::from(raw));
    }
    Ok(partial)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, MutexGuard};
    use tempfile::tempdir;

    /// Serializes tests that touch process-global environment variables.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn env_lock() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Unique file name so tests sharing the default export dir don't collide.
    fn unique_name(prefix: &str) -> String {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{}-{n}.csv", std::process::id())
    }

    #[test]
    fn readonly_prefixes_pass() {
        for sql in [
            "select 1;",
            "  select 1;  ",
            "with x as (select 1) select * from x",
            "from t",
            "SELECT 1",
            "select 1",
            "  select 1",
            "SeLeCt 1",
            "select 1;;",
        ] {
            assert!(is_readonly_sql(sql), "expected read-only: {sql:?}");
        }
    }

    #[test]
    fn write_statements_rejected() {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1",
            "DROP TABLE t",
            "CREATE TABLE t (a int)",
            "PRAGMA table_info(t)",
            "CALL pragma_version()",
            "ATTACH 'x.db'",
        ] {
            assert!(!is_readonly_sql(sql), "expected rejected: {sql:?}");
        }
    }

    #[test]
    fn empty_or_whitespace_rejected() {
        assert!(!is_readonly_sql(""));
        assert!(!is_readonly_sql("   "));
        assert!(!is_readonly_sql(";"));
    }

    #[test]
    fn validate_path_rejects_dir_and_missing() {
        let dir = tempdir().unwrap();
        // Directory is rejected.
        let err = validate_path(dir.path(), None).unwrap_err();
        assert!(matches!(err, DuckAnythingError::PathValidation(_)));
        // Nonexistent path is rejected.
        let missing = dir.path().join("nope.csv");
        let err = validate_path(&missing, None).unwrap_err();
        assert!(matches!(err, DuckAnythingError::PathValidation(_)));
        // A real file passes.
        let file = dir.path().join("data.csv");
        fs::write(&file, "a,b\n1,2\n").unwrap();
        validate_path(&file, None).unwrap();
    }

    #[test]
    fn allow_dir_whitelist() {
        let root = tempdir().unwrap();
        let allowed = root.path().join("allowed");
        fs::create_dir_all(&allowed).unwrap();
        let sub = allowed.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let inside = sub.join("data.csv");
        fs::write(&inside, "x\n1\n").unwrap();
        let outside = root.path().join("outside.csv");
        fs::write(&outside, "x\n1\n").unwrap();

        // Nested file inside the whitelist passes.
        validate_path(&inside, Some(&allowed)).unwrap();
        // File outside the whitelist is rejected.
        let err = validate_path(&outside, Some(&allowed)).unwrap_err();
        assert!(matches!(err, DuckAnythingError::PathValidation(_)));
        // The whitelist dir itself is a directory → rejected.
        let err = validate_path(&allowed, Some(&allowed)).unwrap_err();
        assert!(matches!(err, DuckAnythingError::PathValidation(_)));
    }

    #[test]
    fn no_allow_dir_accepts_any_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("data.csv");
        fs::write(&file, "x\n1\n").unwrap();
        validate_path(&file, None).unwrap();
    }

    #[test]
    fn config_from_layers_priority() {
        let env = ConfigPartial {
            max_rows: Some(200),
            ..Default::default()
        };
        let cli = ConfigPartial {
            max_rows: Some(300),
            timeout_secs: Some(5),
            ..Default::default()
        };
        let cfg = Config::from_layers(Some(env), Some(cli));
        assert_eq!(cfg.max_rows, 300);
        assert_eq!(cfg.timeout_secs, 5);
        assert_eq!(cfg.allow_dir, None);

        // No layers → built-in defaults.
        let cfg = Config::from_layers(None, None);
        assert_eq!(cfg.max_rows, 100);
        assert_eq!(cfg.timeout_secs, 30);
        assert_eq!(cfg.allow_dir, None);
    }

    /// Env-var manipulation is serialized via `ENV_LOCK`
    /// (edition 2024: `set_var`/`remove_var` are unsafe).
    #[test]
    fn config_layers_default_env_cli() {
        let _guard = env_lock();
        unsafe {
            std::env::set_var(ENV_MAX_ROWS, "500");
            std::env::set_var(ENV_TIMEOUT_SECS, "7");
            std::env::set_var(ENV_ALLOW_DIR, "/tmp/duckanything-test");
        }

        // Env alone overrides defaults.
        let cfg = Config::from_env(None).unwrap();
        assert_eq!(cfg.max_rows, 500);
        assert_eq!(cfg.timeout_secs, 7);
        assert_eq!(
            cfg.allow_dir.as_deref(),
            Some(Path::new("/tmp/duckanything-test"))
        );

        // CLI overrides env.
        let cli = ConfigPartial {
            max_rows: Some(42),
            timeout_secs: Some(9),
            allow_dir: Some(PathBuf::from("/tmp/other")),
            export_dir: None,
        };
        let cfg = Config::from_env(Some(cli)).unwrap();
        assert_eq!(cfg.max_rows, 42);
        assert_eq!(cfg.timeout_secs, 9);
        assert_eq!(cfg.allow_dir.as_deref(), Some(Path::new("/tmp/other")));

        // Partial CLI override: only max_rows overridden, env keeps the rest.
        let cli = ConfigPartial {
            max_rows: Some(1),
            ..Default::default()
        };
        let cfg = Config::from_env(Some(cli)).unwrap();
        assert_eq!(cfg.max_rows, 1);
        assert_eq!(cfg.timeout_secs, 7);
        assert_eq!(
            cfg.allow_dir.as_deref(),
            Some(Path::new("/tmp/duckanything-test"))
        );

        // Invalid env value → Config error.
        unsafe {
            std::env::set_var(ENV_MAX_ROWS, "not-a-number");
        }
        let err = Config::from_env(None).unwrap_err();
        assert!(matches!(err, DuckAnythingError::Config(_)));

        // Cleanup so no other test sees these vars.
        unsafe {
            std::env::remove_var(ENV_MAX_ROWS);
            std::env::remove_var(ENV_TIMEOUT_SECS);
            std::env::remove_var(ENV_ALLOW_DIR);
        }
    }

    #[test]
    fn config_env_export_dir() {
        let _guard = env_lock();
        let previous = std::env::var_os(ENV_EXPORT_DIR);

        unsafe {
            std::env::set_var(ENV_EXPORT_DIR, "/tmp/duckanything-exports");
        }
        let cfg = Config::from_env(None).unwrap();
        assert_eq!(
            cfg.export_dir.as_deref(),
            Some(Path::new("/tmp/duckanything-exports"))
        );

        // CLI overrides env.
        let cli = ConfigPartial {
            export_dir: Some(PathBuf::from("/tmp/cli-exports")),
            ..Default::default()
        };
        let cfg = Config::from_env(Some(cli)).unwrap();
        assert_eq!(
            cfg.export_dir.as_deref(),
            Some(Path::new("/tmp/cli-exports"))
        );

        // Empty / whitespace-only value is treated as unset.
        unsafe {
            std::env::set_var(ENV_EXPORT_DIR, "   ");
        }
        let cfg = Config::from_env(None).unwrap();
        assert_eq!(cfg.export_dir, None);

        // Restore so no other test sees the var.
        unsafe {
            match previous {
                Some(value) => std::env::set_var(ENV_EXPORT_DIR, value),
                None => std::env::remove_var(ENV_EXPORT_DIR),
            }
        }
    }

    #[test]
    fn export_dir_inside_ok() {
        let root = tempdir().unwrap();
        let export = root.path().join("exports");
        fs::create_dir_all(&export).unwrap();
        let target = export.join("out.csv");
        validate_export_path(&target, Some(&export), false, &[]).unwrap();
    }

    #[test]
    fn export_dir_outside_rejected() {
        let root = tempdir().unwrap();
        let export = root.path().join("exports");
        fs::create_dir_all(&export).unwrap();
        let target = root.path().join("outside.csv");
        let err = validate_export_path(&target, Some(&export), false, &[]).unwrap_err();
        assert!(matches!(err, DuckAnythingError::PathValidation(_)));
        assert!(err.to_string().contains("outside"), "unexpected: {err}");
    }

    #[test]
    fn default_dir_when_unset() {
        let export = default_export_dir().unwrap();
        assert!(export.is_dir(), "default export dir was not created");
        let target = export.join(unique_name("default-dir"));
        validate_export_path(&target, None, false, &[]).unwrap();
    }

    #[test]
    fn default_dir_traversal_rejected() {
        // A temp dir that is *not* `<temp>/duckanything`.
        let other = tempfile::Builder::new()
            .prefix("duckanything-other")
            .tempdir_in(std::env::temp_dir())
            .unwrap();
        let target = other.path().join("escaped.csv");
        let err = validate_export_path(&target, None, false, &[]).unwrap_err();
        assert!(matches!(err, DuckAnythingError::PathValidation(_)));
        assert!(err.to_string().contains("outside"), "unexpected: {err}");
    }

    #[test]
    fn parent_missing_rejected() {
        let root = tempdir().unwrap();
        let export = root.path().join("exports");
        fs::create_dir_all(&export).unwrap();
        let target = export.join("missing-dir").join("out.csv");
        let err = validate_export_path(&target, Some(&export), false, &[]).unwrap_err();
        assert!(matches!(err, DuckAnythingError::PathValidation(_)));
        assert!(
            err.to_string().contains("does not exist"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn overwrite_default_rejected() {
        let root = tempdir().unwrap();
        let export = root.path().join("exports");
        fs::create_dir_all(&export).unwrap();
        let target = export.join("exists.csv");
        fs::write(&target, "a\n1\n").unwrap();
        let err = validate_export_path(&target, Some(&export), false, &[]).unwrap_err();
        assert!(matches!(err, DuckAnythingError::PathValidation(_)));
        assert!(
            err.to_string().contains("already exists"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn overwrite_allowed() {
        let root = tempdir().unwrap();
        let export = root.path().join("exports");
        fs::create_dir_all(&export).unwrap();
        let target = export.join("exists.csv");
        fs::write(&target, "a\n1\n").unwrap();
        validate_export_path(&target, Some(&export), true, &[]).unwrap();
    }

    #[test]
    fn existing_directory_rejected() {
        let root = tempdir().unwrap();
        let export = root.path().join("exports");
        fs::create_dir_all(&export).unwrap();
        let target = export.join("a-directory");
        fs::create_dir(&target).unwrap();
        let err = validate_export_path(&target, Some(&export), true, &[]).unwrap_err();
        assert!(matches!(err, DuckAnythingError::PathValidation(_)));
    }

    #[test]
    fn mounted_collision_rejected() {
        let root = tempdir().unwrap();
        let export = root.path().join("exports");
        fs::create_dir_all(&export).unwrap();
        let target = export.join("input.csv");
        fs::write(&target, "a\n1\n").unwrap();
        let mounted = vec![target.clone()];
        let err = validate_export_path(&target, Some(&export), true, &mounted).unwrap_err();
        assert!(matches!(err, DuckAnythingError::PathValidation(_)));
        assert!(err.to_string().contains("collides"), "unexpected: {err}");

        // A different mounted path does not block the export.
        let other = export.join("other.csv");
        fs::write(&other, "a\n1\n").unwrap();
        validate_export_path(&target, Some(&export), true, &[other]).unwrap();
    }

    #[test]
    fn non_canonical_target_ok() {
        let root = tempdir().unwrap();
        let export = root.path().join("exports");
        let sub = export.join("sub");
        fs::create_dir_all(&sub).unwrap();
        // `<export>/./sub/../x.csv` resolves to `<export>/x.csv`.
        let target = export.join(".").join("sub").join("..").join("x.csv");
        validate_export_path(&target, Some(&export), false, &[]).unwrap();
    }

    #[test]
    fn remote_paths_are_detected() {
        for p in [
            "s3://bucket/data.csv",
            "http://example.com/data.csv",
            "https://example.com/data.csv",
            "S3://bucket/data.csv",
            "HTTPS://example.com/data.csv",
        ] {
            assert!(is_remote_path(Path::new(p)), "{p}");
        }
        for p in [
            "/tmp/s3://data.csv",
            "data.csv",
            "./http.csv",
            "s3:/bucket/data.csv",
            "",
        ] {
            assert!(!is_remote_path(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn empty_filename_rejected() {
        let root = tempdir().unwrap();
        let export = root.path().join("exports");
        fs::create_dir_all(&export).unwrap();
        // The export dir itself is not a valid file target.
        let err = validate_export_path(&export, Some(&export), true, &[]).unwrap_err();
        assert!(matches!(err, DuckAnythingError::PathValidation(_)));
        // A path with no file name at all is rejected too.
        let err = validate_export_path(Path::new("/"), None, true, &[]).unwrap_err();
        assert!(matches!(err, DuckAnythingError::PathValidation(_)));
    }
}
