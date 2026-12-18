//! Export format types and result/option structs.
//!
//! This module is the type-level foundation of the export feature: it knows
//! about formats and options but performs no I/O. The actual export logic
//! lives in the engine layer (later step), so currently-unused items are
//! intentionally allowed at module scope.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use crate::error::DuckAnythingError;

/// Target format for an export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportFormat {
    #[default]
    Csv,
    Json,
    Parquet,
    Duckdb,
    Markdown,
}

impl ExportFormat {
    /// Parses a format name (ASCII case-insensitive).
    pub fn parse(s: &str) -> Result<ExportFormat, DuckAnythingError> {
        if s.eq_ignore_ascii_case("csv") {
            Ok(ExportFormat::Csv)
        } else if s.eq_ignore_ascii_case("json") {
            Ok(ExportFormat::Json)
        } else if s.eq_ignore_ascii_case("parquet") {
            Ok(ExportFormat::Parquet)
        } else if s.eq_ignore_ascii_case("duckdb") {
            Ok(ExportFormat::Duckdb)
        } else if s.eq_ignore_ascii_case("markdown") {
            Ok(ExportFormat::Markdown)
        } else {
            Err(DuckAnythingError::UnsupportedFormat(s.to_string()))
        }
    }

    /// Infers the export format from a file extension (ASCII
    /// case-insensitive). `.db` maps to Duckdb for export targets only.
    pub fn infer_from_extension(path: &Path) -> Option<ExportFormat> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())?
            .to_ascii_lowercase();
        match ext.as_str() {
            "csv" => Some(ExportFormat::Csv),
            "json" => Some(ExportFormat::Json),
            "parquet" => Some(ExportFormat::Parquet),
            "duckdb" | "db" => Some(ExportFormat::Duckdb),
            "md" | "markdown" => Some(ExportFormat::Markdown),
            _ => None,
        }
    }

    /// Canonical lowercase name, for logging and result display.
    pub fn as_str(&self) -> &'static str {
        match self {
            ExportFormat::Csv => "csv",
            ExportFormat::Json => "json",
            ExportFormat::Parquet => "parquet",
            ExportFormat::Duckdb => "duckdb",
            ExportFormat::Markdown => "markdown",
        }
    }
}

/// Outcome of a successful export.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportResult {
    pub rows_exported: usize,
    pub bytes_written: u64,
    pub format: ExportFormat,
    pub path: PathBuf,
}

/// Options controlling an export. Plain Rust struct: tool parameter structs in
/// `src/mcp/tools.rs` are separate serde types, so no serde dependency is
/// introduced here.
#[derive(Debug, Clone, Default)]
pub struct ExportOptions {
    pub overwrite: bool,
    /// Target was explicitly chosen by the user through a native file dialog:
    /// skip the export-directory whitelist (the DuckDB-level `allow_dir`
    /// lockdown, when configured, still applies).
    pub allow_any_path: bool,
    pub table_name: Option<String>,
    pub max_rows: Option<usize>,
    pub timeout_secs: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::validate_identifier;

    #[test]
    fn parse_accepts_all_formats_case_insensitively() {
        let cases = [
            ("csv", ExportFormat::Csv),
            ("CSV", ExportFormat::Csv),
            ("Json", ExportFormat::Json),
            ("JSON", ExportFormat::Json),
            ("parquet", ExportFormat::Parquet),
            ("Parquet", ExportFormat::Parquet),
            ("duckdb", ExportFormat::Duckdb),
            ("DuckDB", ExportFormat::Duckdb),
            ("markdown", ExportFormat::Markdown),
            ("Markdown", ExportFormat::Markdown),
            ("MARKDOWN", ExportFormat::Markdown),
        ];
        for (input, expected) in cases {
            assert_eq!(ExportFormat::parse(input).unwrap(), expected, "{input}");
        }
    }

    #[test]
    fn parse_rejects_unknown_format_with_all_supported_names() {
        let err = ExportFormat::parse("xlsx").unwrap_err();
        assert!(matches!(err, DuckAnythingError::UnsupportedFormat(ref s) if s == "xlsx"));
        let msg = err.to_string();
        for name in ["csv", "json", "parquet", "duckdb", "markdown"] {
            assert!(msg.contains(name), "{msg} should contain '{name}'");
        }
    }

    #[test]
    fn infer_from_extension_maps_known_extensions() {
        let cases = [
            ("out.csv", ExportFormat::Csv),
            ("out.json", ExportFormat::Json),
            ("out.parquet", ExportFormat::Parquet),
            ("out.duckdb", ExportFormat::Duckdb),
            ("out.db", ExportFormat::Duckdb),
            ("out.md", ExportFormat::Markdown),
            ("out.markdown", ExportFormat::Markdown),
            ("out.CSV", ExportFormat::Csv),
            ("out.Parquet", ExportFormat::Parquet),
            ("out.DB", ExportFormat::Duckdb),
            ("out.MD", ExportFormat::Markdown),
        ];
        for (path, expected) in cases {
            assert_eq!(
                ExportFormat::infer_from_extension(Path::new(path)),
                Some(expected),
                "{path}"
            );
        }
    }

    #[test]
    fn infer_from_extension_unknown_is_none() {
        assert_eq!(
            ExportFormat::infer_from_extension(Path::new("out.txt")),
            None
        );
        assert_eq!(
            ExportFormat::infer_from_extension(Path::new("no_extension")),
            None
        );
    }

    #[test]
    fn infer_from_extension_falls_back_to_default_csv() {
        let format = ExportFormat::infer_from_extension(Path::new("out.txt")).unwrap_or_default();
        assert_eq!(format, ExportFormat::Csv);
        assert_eq!(ExportFormat::default(), ExportFormat::Csv);
    }

    #[test]
    fn validate_identifier_accepts_legal_names() {
        for name in ["a", "abc", "a_b", "view_1", "x9"] {
            validate_identifier(name).unwrap_or_else(|e| panic!("{name} should pass: {e}"));
        }
    }

    #[test]
    fn validate_identifier_rejects_illegal_names() {
        for name in ["", "9abc", "abc-def", "Abc", "abc def"] {
            let err = validate_identifier(name).unwrap_err();
            assert!(
                matches!(err, DuckAnythingError::PathValidation(_)),
                "{name}: {err:?}"
            );
        }
    }

    #[test]
    fn export_result_and_options_shapes() {
        let result = ExportResult {
            rows_exported: 3,
            bytes_written: 42,
            format: ExportFormat::Json,
            path: PathBuf::from("/tmp/out.json"),
        };
        assert_eq!(result.rows_exported, 3);
        assert_eq!(result.format.as_str(), "json");
        assert!(!ExportOptions::default().overwrite);
        assert!(ExportOptions::default().table_name.is_none());
    }
}
