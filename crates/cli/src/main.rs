mod cli;

use std::path::Path;
use std::sync::Arc;

use clap::Parser as _;

use duckanything_core::error::DuckAnythingError;
use duckanything_core::export::{ExportFormat, ExportOptions, ExportResult};
use duckanything_core::format::Format as OutFormat;
use duckanything_core::security::Config;
use duckanything_core::{engine::Engine, format};

fn main() {
    duckanything_core::logging::init();
    let cli = cli::Cli::parse();
    let exit_code = match cli.command {
        cli::Command::Serve {
            http,
            ref host,
            port,
        } => cmd_serve(http, host, port),
        cli::Command::Query {
            ref file,
            ref sql,
            format,
        } => cmd_query(file, sql, format),
        cli::Command::Describe { ref file } => cmd_describe(file),
        cli::Command::Export {
            ref file,
            ref sql,
            ref target,
            ref format,
            overwrite,
            ref table_name,
            max_rows,
            timeout,
        } => cmd_export(
            file,
            sql,
            Path::new(target),
            format.as_deref(),
            ExportOptions {
                overwrite,
                allow_any_path: false,
                table_name: table_name.clone(),
                max_rows,
                timeout_secs: timeout,
            },
        ),
    };
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

fn cmd_serve(http: bool, host: &str, port: u16) -> i32 {
    let config = match Config::from_env(None) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => return fail(&DuckAnythingError::Io(std::io::Error::other(e))),
    };
    let result = if http {
        runtime.block_on(duckanything_mcp::server::run_http_server(
            &config, host, port,
        ))
    } else {
        runtime.block_on(duckanything_mcp::server::run_server(&config))
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn cli_format_to_out(f: cli::Format) -> OutFormat {
    match f {
        cli::Format::Json => OutFormat::Json,
        cli::Format::Table => OutFormat::Table,
        cli::Format::Markdown => OutFormat::Markdown,
        cli::Format::Csv => OutFormat::Csv,
    }
}

fn cmd_query(file: &str, sql: &str, out_format: cli::Format) -> i32 {
    let config = match Config::from_env(None) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    let engine = match Engine::new(&config) {
        Ok(e) => Arc::new(e),
        Err(e) => return fail(&e),
    };
    if let Err(e) = engine.mount_file(Path::new(file), None) {
        return fail(&e);
    }
    let mut result = match engine.run_query(sql) {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    match format::format_result(&mut result, cli_format_to_out(out_format), config.max_rows) {
        Ok(text) => {
            println!("{text}");
            if let Some(rl) = &result.truncated {
                eprintln!("[truncated] showing {} of {} rows", rl.returned, rl.total);
            }
            0
        }
        Err(e) => fail(&e),
    }
}

fn cmd_describe(file: &str) -> i32 {
    let config = match Config::from_env(None) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    let engine = match Engine::new(&config) {
        Ok(e) => e,
        Err(e) => return fail(&e),
    };
    let mount = match engine.mount_file(Path::new(file), None) {
        Ok(m) => m,
        Err(e) => return fail(&e),
    };
    // Database files (SQLite/DuckDB) expose one view per table; the stem
    // itself (`mount.view_name`) is not queryable, so describe every view.
    let mut exit = 0;
    for view in &mount.views {
        match engine.describe_view(view) {
            Ok(desc) => {
                println!("view: {}", desc.view_name);
                for col in &desc.columns {
                    let samples: Vec<String> =
                        col.samples.iter().map(format::cell_to_string).collect();
                    println!("{}\t{}\t{}", col.name, col.type_name, samples.join(","));
                }
            }
            Err(e) => {
                fail(&e);
                exit = 1;
            }
        }
    }
    exit
}

/// Resolves the export format: an explicit `--format` wins, otherwise it is
/// inferred from the target extension. An uninferrable extension is an error
/// (rather than silently defaulting to csv) so a typo cannot produce a file
/// in the wrong format.
fn resolve_export_format(
    explicit: Option<&str>,
    target: &Path,
) -> Result<ExportFormat, DuckAnythingError> {
    match explicit {
        Some(raw) => ExportFormat::parse(raw),
        None => ExportFormat::infer_from_extension(target).ok_or_else(|| {
            DuckAnythingError::Export(format!(
                "cannot infer export format from target '{}': pass --format \
                 (csv, json, parquet, duckdb, markdown) or use a supported extension",
                target.display()
            ))
        }),
    }
}

/// Mounts `file` and exports `sql` to `target`, sharing the engine export path
/// with the MCP `export_data` tool (format/option/path validation included).
fn run_export(
    engine: &Engine,
    file: &str,
    sql: &str,
    target: &Path,
    format: ExportFormat,
    opts: ExportOptions,
) -> Result<ExportResult, DuckAnythingError> {
    engine.mount_file(Path::new(file), None)?;
    engine.export_query(sql, target, format, opts)
}

fn export_summary(result: &ExportResult) -> String {
    format!(
        "exported {} rows ({} bytes) to {} as {}",
        result.rows_exported,
        result.bytes_written,
        result.path.display(),
        result.format.as_str()
    )
}

fn cmd_export(
    file: &str,
    sql: &str,
    target: &Path,
    format_arg: Option<&str>,
    opts: ExportOptions,
) -> i32 {
    let config = match Config::from_env(None) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    let engine = match Engine::new(&config) {
        Ok(e) => e,
        Err(e) => return fail(&e),
    };
    let format = match resolve_export_format(format_arg, target) {
        Ok(f) => f,
        Err(e) => return fail(&e),
    };
    match run_export(&engine, file, sql, target, format, opts) {
        Ok(result) => {
            println!("{}", export_summary(&result));
            0
        }
        Err(e) => fail(&e),
    }
}

fn fail(e: &DuckAnythingError) -> i32 {
    eprintln!("error: {e}");
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use tempfile::tempdir;

    /// Writes a 3-row `data.csv` fixture (`a,b`) and builds an engine whose
    /// export directory is the fixture directory. The test file is mounted by
    /// [`run_export`] itself, matching the CLI behavior.
    fn engine_with_fixture(dir: &Path) -> Engine {
        fs::write(dir.join("data.csv"), "a,b\n1,x\n2,y\n3,z\n").unwrap();
        let config = Config {
            export_dir: Some(dir.to_path_buf()),
            ..Default::default()
        };
        Engine::new(&config).unwrap()
    }

    fn fixture_path(dir: &Path) -> String {
        dir.join("data.csv").to_str().unwrap().to_string()
    }

    #[test]
    fn export_csv_roundtrip() {
        let dir = tempdir().unwrap();
        let engine = engine_with_fixture(dir.path());
        let target = dir.path().join("out.csv");

        let result = run_export(
            &engine,
            &fixture_path(dir.path()),
            "SELECT * FROM data ORDER BY a",
            &target,
            ExportFormat::Csv,
            ExportOptions::default(),
        )
        .unwrap();

        assert_eq!(result.rows_exported, 3);
        assert_eq!(result.format, ExportFormat::Csv);
        assert_eq!(result.path, target);
        assert_eq!(fs::read_to_string(&target).unwrap(), "a,b\n1,x\n2,y\n3,z\n");

        let summary = export_summary(&result);
        assert!(summary.contains("exported 3 rows"), "{summary}");
        assert!(summary.contains(&target.display().to_string()), "{summary}");
        assert!(summary.contains("as csv"), "{summary}");
    }

    #[test]
    fn export_format_inferred() {
        let dir = tempdir().unwrap();
        let engine = engine_with_fixture(dir.path());
        let target = dir.path().join("out.json");

        let format = resolve_export_format(None, &target).unwrap();
        assert_eq!(format, ExportFormat::Json);

        let result = run_export(
            &engine,
            &fixture_path(dir.path()),
            "SELECT * FROM data ORDER BY a",
            &target,
            format,
            ExportOptions::default(),
        )
        .unwrap();

        assert_eq!(result.format, ExportFormat::Json);
        assert_eq!(result.rows_exported, 3);
        let content = fs::read_to_string(&target).unwrap();
        assert!(content.trim_start().starts_with('['), "{content}");
        assert!(content.contains("\"a\""), "{content}");
        assert!(content.contains("\"z\""), "{content}");
    }

    #[test]
    fn export_format_uninferrable() {
        let err = resolve_export_format(None, Path::new("out.txt")).unwrap_err();
        assert!(matches!(err, DuckAnythingError::Export(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("--format"), "{msg}");
        assert!(msg.contains("out.txt"), "{msg}");
    }

    #[test]
    fn export_format_explicit_overrides() {
        let dir = tempdir().unwrap();
        let engine = engine_with_fixture(dir.path());
        let target = dir.path().join("out.txt");

        let format = resolve_export_format(Some("csv"), &target).unwrap();
        assert_eq!(format, ExportFormat::Csv);

        let result = run_export(
            &engine,
            &fixture_path(dir.path()),
            "SELECT * FROM data ORDER BY a",
            &target,
            format,
            ExportOptions::default(),
        )
        .unwrap();

        assert_eq!(result.format, ExportFormat::Csv);
        assert!(target.exists());
        assert!(fs::read_to_string(&target).unwrap().contains("1,x"));
    }

    #[test]
    fn export_nonreadonly_sql() {
        let dir = tempdir().unwrap();
        let engine = engine_with_fixture(dir.path());
        let target = dir.path().join("out.csv");

        let err = run_export(
            &engine,
            &fixture_path(dir.path()),
            "INSERT INTO data VALUES (4, 'w')",
            &target,
            ExportFormat::Csv,
            ExportOptions::default(),
        )
        .unwrap_err();

        assert!(
            matches!(err, DuckAnythingError::ReadOnlyViolation(_)),
            "{err:?}"
        );
        assert!(!target.exists(), "failed export must leave no target file");
    }

    #[test]
    fn export_overwrite_flag() {
        let dir = tempdir().unwrap();
        let engine = engine_with_fixture(dir.path());
        let target = dir.path().join("out.csv");
        let file = fixture_path(dir.path());

        run_export(
            &engine,
            &file,
            "SELECT * FROM data",
            &target,
            ExportFormat::Csv,
            ExportOptions::default(),
        )
        .unwrap();

        let err = run_export(
            &engine,
            &file,
            "SELECT * FROM data",
            &target,
            ExportFormat::Csv,
            ExportOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");

        let result = run_export(
            &engine,
            &file,
            "SELECT 'fresh' AS a",
            &target,
            ExportFormat::Csv,
            ExportOptions {
                overwrite: true,
                ..ExportOptions::default()
            },
        )
        .unwrap();
        assert_eq!(result.rows_exported, 1);
        assert_eq!(fs::read_to_string(&target).unwrap(), "a\nfresh\n");
    }

    #[test]
    fn export_duckdb_table_name() {
        let dir = tempdir().unwrap();
        let engine = engine_with_fixture(dir.path());
        let target = dir.path().join("out.duckdb");

        let result = run_export(
            &engine,
            &fixture_path(dir.path()),
            "SELECT * FROM data ORDER BY a",
            &target,
            ExportFormat::Duckdb,
            ExportOptions {
                table_name: Some("t".to_string()),
                ..ExportOptions::default()
            },
        )
        .unwrap();

        assert_eq!(result.rows_exported, 3);
        assert_eq!(result.format, ExportFormat::Duckdb);
        let summary = export_summary(&result);
        assert!(summary.contains("as duckdb"), "{summary}");

        // Verify the exported table independently of the engine.
        let conn = duckdb::Connection::open(&target).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM t", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 3);
    }

    #[test]
    fn export_markdown_max_rows() {
        let dir = tempdir().unwrap();
        let engine = engine_with_fixture(dir.path());
        let target = dir.path().join("out.md");

        let result = run_export(
            &engine,
            &fixture_path(dir.path()),
            "SELECT * FROM data ORDER BY a",
            &target,
            ExportFormat::Markdown,
            ExportOptions {
                max_rows: Some(2),
                ..ExportOptions::default()
            },
        )
        .unwrap();

        assert_eq!(result.rows_exported, 2);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "| a | b |\n| --- | --- |\n| 1 | x |\n| 2 | y |\n"
        );
    }
}
