use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Format {
    Json,
    Table,
    Markdown,
    Csv,
}

#[derive(Parser)]
#[command(name = "duckanything", version, about = "Query local data files with DuckDB")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run as MCP server (stdio transport; add --http to also serve over HTTP)
    Serve {
        /// Also serve over HTTP: Streamable HTTP at /mcp and SSE at /sse
        #[arg(long)]
        http: bool,
        /// Host to bind the HTTP server to
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Port to bind the HTTP server to
        #[arg(long, default_value_t = 8080)]
        port: u16,
    },
    /// Run a single SQL query against a data file
    Query {
        /// Path to the data file (csv/json/parquet)
        file: String,
        /// SQL to execute (table name = file stem)
        sql: String,
        /// Output format for query results
        #[arg(long, value_enum, default_value_t = Format::Table)]
        format: Format,
    },
    /// Show the schema of a data file
    Describe {
        /// Path to the data file (csv/json/parquet)
        file: String,
    },
    /// Export the result of a read-only query to a file
    Export {
        /// Path to the data file (csv/json/parquet)
        file: String,
        /// Read-only SQL to export (table name = file stem)
        sql: String,
        /// Target file to write (must be inside DUCKANYTHING_EXPORT_DIR)
        target: String,
        /// Export format: csv, json, parquet, duckdb, markdown
        /// (inferred from the target extension when omitted)
        #[arg(long, value_name = "FMT")]
        format: Option<String>,
        /// Replace the target file if it already exists
        #[arg(long)]
        overwrite: bool,
        /// Table name for the duckdb format (default: data)
        #[arg(long, value_name = "NAME")]
        table_name: Option<String>,
        /// Maximum data rows for the markdown format
        #[arg(long, value_name = "N")]
        max_rows: Option<usize>,
        /// Export timeout in seconds (default: DUCKANYTHING_TIMEOUT_SECS or 30)
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory as _;

    #[test]
    fn help_lists_four_subcommands() {
        let help = Cli::command().render_help().to_string();
        for name in ["serve", "query", "describe", "export"] {
            assert!(help.contains(name), "help should mention {name}");
        }
    }

    #[test]
    fn serve_http_flags_parse() {
        let cli =
            Cli::try_parse_from(["duckanything", "serve", "--http", "--port", "9999"]).unwrap();
        match cli.command {
            Command::Serve { http, host, port } => {
                assert!(http, "--http should set http=true");
                assert_eq!(host, "127.0.0.1", "host should default to 127.0.0.1");
                assert_eq!(port, 9999, "--port 9999 should be parsed");
            }
            _ => panic!("expected serve command"),
        }

        let cli = Cli::try_parse_from(["duckanything", "serve"]).unwrap();
        match cli.command {
            Command::Serve { http, host, port } => {
                assert!(!http, "without --http, http should be false");
                assert_eq!(host, "127.0.0.1");
                assert_eq!(port, 8080);
            }
            _ => panic!("expected serve command"),
        }
    }

    #[test]
    fn query_format_parses_after_subcommand() {
        let cli = Cli::try_parse_from([
            "duckanything",
            "query",
            "sales.csv",
            "SELECT * FROM sales",
            "--format",
            "json",
        ])
        .unwrap();
        match cli.command {
            Command::Query { format, .. } => assert_eq!(format, Format::Json),
            _ => panic!("expected query command"),
        }
    }

    #[test]
    fn export_args_parse() {
        let cli = Cli::try_parse_from([
            "duckanything",
            "export",
            "data.csv",
            "SELECT * FROM data",
            "out.parquet",
            "--format",
            "parquet",
            "--overwrite",
            "--table-name",
            "t",
            "--max-rows",
            "7",
            "--timeout",
            "12",
        ])
        .unwrap();
        match cli.command {
            Command::Export {
                file,
                sql,
                target,
                format,
                overwrite,
                table_name,
                max_rows,
                timeout,
            } => {
                assert_eq!(file, "data.csv");
                assert_eq!(sql, "SELECT * FROM data");
                assert_eq!(target, "out.parquet");
                assert_eq!(format.as_deref(), Some("parquet"));
                assert!(overwrite);
                assert_eq!(table_name.as_deref(), Some("t"));
                assert_eq!(max_rows, Some(7));
                assert_eq!(timeout, Some(12));
            }
            _ => panic!("expected export command"),
        }
    }

    #[test]
    fn export_arg_defaults() {
        let cli = Cli::try_parse_from([
            "duckanything",
            "export",
            "data.csv",
            "SELECT 1",
            "out.csv",
        ])
        .unwrap();
        match cli.command {
            Command::Export {
                format,
                overwrite,
                table_name,
                max_rows,
                timeout,
                ..
            } => {
                assert!(format.is_none(), "--format should be optional");
                assert!(!overwrite, "--overwrite should default to false");
                assert!(table_name.is_none());
                assert!(max_rows.is_none());
                assert!(timeout.is_none());
            }
            _ => panic!("expected export command"),
        }
    }
}
