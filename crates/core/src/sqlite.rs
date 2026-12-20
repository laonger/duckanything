//! SQLite read-isolation layer.
//!
//! The only module allowed to touch `rusqlite`. It opens SQLite files
//! read-only, enumerates user tables, and materializes their rows with
//! inferred DuckDB column types. `engine.rs` consumes this data and writes it
//! into the DuckDB connection; it never touches rusqlite itself.
//!
//! Read-only guarantee: the file is opened with `SQLITE_OPEN_READ_ONLY`, so
//! mounting can never modify the source file.

use std::path::Path;

use rusqlite::OpenFlags;
use rusqlite::types::Value as SqliteValue;

use crate::error::DuckAnythingError;

/// Read-only handle over one SQLite file.
#[derive(Debug)]
pub struct SqliteReader {
    conn: rusqlite::Connection,
    path: std::path::PathBuf,
}

/// A fully materialized table from the SQLite file.
#[derive(Debug, Clone, PartialEq)]
pub struct SqliteTableData {
    /// Table name as it appears in the SQLite catalog.
    pub source_name: String,
    /// Inferred DuckDB column types, parallel to `column_names`.
    pub column_types: Vec<&'static str>,
    pub column_names: Vec<String>,
    /// Rows in table order; each cell keeps its SQLite storage class.
    pub rows: Vec<Vec<SqliteValue>>,
}

impl SqliteReader {
    /// Opens the file read-only and verifies it is actually a SQLite
    /// database (a probe query surfaces "file is not a database" errors up
    /// front instead of at first use).
    pub fn open(path: &Path) -> Result<Self, DuckAnythingError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
        let conn = rusqlite::Connection::open_with_flags(path, flags).map_err(|e| {
            DuckAnythingError::Sqlite(format!("cannot open '{}': {e}", path.display()))
        })?;
        let reader = Self {
            conn,
            path: path.to_path_buf(),
        };
        // Probe: opening a corrupt file often succeeds lazily; the first
        // statement is where the real error appears.
        reader
            .conn
            .query_row("SELECT count(*) FROM sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })
            .map_err(|e| {
                DuckAnythingError::Sqlite(format!(
                    "'{}' is not a readable SQLite database: {e}",
                    path.display()
                ))
            })?;
        Ok(reader)
    }

    /// Enumerates user tables (`type = 'table'`, excluding everything under
    /// the `sqlite_` internal namespace and any views). Errors when the file
    /// contains no mountable tables.
    pub fn user_tables(&self) -> Result<Vec<String>, DuckAnythingError> {
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .map_err(sqlite_err)?;
        let tables: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .map_err(sqlite_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sqlite_err)?;
        if tables.is_empty() {
            return Err(DuckAnythingError::Sqlite(format!(
                "no user tables found in '{}'; nothing to mount",
                self.path.display()
            )));
        }
        Ok(tables)
    }

    /// Reads every row of `table` and infers a DuckDB type per column.
    pub fn read_table(&self, table: &str) -> Result<SqliteTableData, DuckAnythingError> {
        // Table names come from the catalog; double-quote them (escaping
        // embedded quotes) so any catalog-legal name is safe to interpolate.
        let quoted = format!("\"{}\"", table.replace('"', "\"\""));
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT * FROM {quoted}"))
            .map_err(sqlite_err)?;
        let column_names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
        let rows = stmt
            .query_map([], |row| {
                (0..column_names.len())
                    .map(|i| row.get::<usize, SqliteValue>(i))
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(sqlite_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sqlite_err)?;
        let column_types = infer_column_types(&rows, column_names.len());
        Ok(SqliteTableData {
            source_name: table.to_string(),
            column_types,
            column_names,
            rows,
        })
    }

    /// Reads at most `limit` rows of `table` and returns its column names plus
    /// the inferred DuckDB types, using the same inference as [`read_table`].
    /// Used by the lazy `sqlite_scan` mount path to align column types (e.g.
    /// cast `BLOB` columns that should be `VARCHAR`).
    pub fn sample_column_meta(
        &self,
        table: &str,
        limit: usize,
    ) -> Result<(Vec<String>, Vec<&'static str>), DuckAnythingError> {
        let quoted = format!("\"{}\"", table.replace('"', "\"\""));
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT * FROM {quoted} LIMIT {limit}"))
            .map_err(sqlite_err)?;
        let column_names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
        let rows = stmt
            .query_map([], |row| {
                (0..column_names.len())
                    .map(|i| row.get::<usize, SqliteValue>(i))
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(sqlite_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sqlite_err)?;
        let column_types = infer_column_types(&rows, column_names.len());
        Ok((column_names, column_types))
    }
}

/// Maps a rusqlite error into the `Sqlite` error variant.
fn sqlite_err(e: rusqlite::Error) -> DuckAnythingError {
    DuckAnythingError::Sqlite(e.to_string())
}

/// Infers a DuckDB type per column from the materialized values.
///
/// - all `Integer` → `BIGINT`, all `Real` → `DOUBLE`, all `Text` → `VARCHAR`,
///   all `Blob` → `BLOB`
/// - any mix of distinct storage classes (SQLite allows per-row classes) →
///   `VARCHAR`; non-text values are stringified by the engine on insert
///   (blobs as lowercase hex)
/// - empty table or all-`NULL` column → `VARCHAR` placeholder
fn infer_column_types(rows: &[Vec<SqliteValue>], width: usize) -> Vec<&'static str> {
    (0..width)
        .map(|col| {
            let mut seen: Option<u8> = None; // bit 0=int, 1=real, 2=text, 3=blob
            for row in rows {
                match &row[col] {
                    SqliteValue::Null => {}
                    SqliteValue::Integer(_) => seen = Some(seen.unwrap_or(0) | 1),
                    SqliteValue::Real(_) => seen = Some(seen.unwrap_or(0) | 2),
                    SqliteValue::Text(_) => seen = Some(seen.unwrap_or(0) | 4),
                    SqliteValue::Blob(_) => seen = Some(seen.unwrap_or(0) | 8),
                }
            }
            match seen {
                Some(1) => "BIGINT",
                Some(2) => "DOUBLE",
                Some(4) => "VARCHAR",
                Some(8) => "BLOB",
                _ => "VARCHAR", // empty, all-NULL, or mixed → VARCHAR
            }
        })
        .collect()
}

/// Sanitizes a SQLite table name into a DuckDB-legal identifier fragment:
/// lowercased, every character outside `[a-z0-9_]` replaced with `_`, and a
/// `t_` prefix when the result would start with a digit.
pub fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.starts_with(|c: char| c.is_ascii_digit()) {
        format!("t_{cleaned}")
    } else {
        cleaned
    }
}

/// Assigns `{prefix}_{sanitized_table}` view names, appending `_2`, `_3`, ...
/// on collisions within the same mount. Returns `(source_name, view_name)`
/// pairs in input order.
pub fn assign_view_names(prefix: &str, tables: &[String]) -> Vec<(String, String)> {
    let mut used: Vec<String> = Vec::new();
    tables
        .iter()
        .map(|t| {
            let base = format!("{prefix}_{}", sanitize(t));
            let mut view = base.clone();
            let mut n = 2;
            while used.contains(&view) {
                view = format!("{base}_{n}");
                n += 1;
            }
            used.push(view.clone());
            (t.clone(), view)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use tempfile::TempDir;

    /// Creates a throwaway SQLite file and hands it to `f` for population.
    fn with_db(f: impl FnOnce(&Connection)) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.sqlite");
        let conn = Connection::open(&path).unwrap();
        f(&conn);
        (dir, path)
    }

    // T2.1 — user table enumeration
    #[test]
    fn user_tables_exclude_internal_and_views() {
        let (_dir, path) = with_db(|conn| {
            conn.execute_batch(
                "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT);
                 CREATE TABLE \"Orders 2024\" (id INTEGER);
                 CREATE VIEW v_users AS SELECT * FROM users;",
            )
            .unwrap();
        });
        let reader = SqliteReader::open(&path).unwrap();
        let tables = reader.user_tables().unwrap();
        assert_eq!(tables, vec!["Orders 2024".to_string(), "users".to_string()]);
    }

    // T2.2 — basic type mapping
    #[test]
    fn type_mapping_basic_types() {
        let (_dir, path) = with_db(|conn| {
            conn.execute_batch(
                "CREATE TABLE t (i INTEGER, r REAL, s TEXT, b BLOB);
                 INSERT INTO t VALUES (1, 1.5, 'x', x'00ff');",
            )
            .unwrap();
        });
        let reader = SqliteReader::open(&path).unwrap();
        let data = reader.read_table("t").unwrap();
        assert_eq!(
            data.column_types,
            vec!["BIGINT", "DOUBLE", "VARCHAR", "BLOB"]
        );
    }

    // T2.3 — empty table / all-NULL columns
    #[test]
    fn type_mapping_empty_and_all_null() {
        let (_dir, path) = with_db(|conn| {
            conn.execute_batch("CREATE TABLE t (a INTEGER, b TEXT);")
                .unwrap();
        });
        let reader = SqliteReader::open(&path).unwrap();
        let data = reader.read_table("t").unwrap();
        assert_eq!(data.column_types, vec!["VARCHAR", "VARCHAR"]);
        assert!(data.rows.is_empty());
    }

    // T2.4 — mixed storage classes in one column
    #[test]
    fn type_mapping_mixed_column_promotes_to_varchar() {
        let (_dir, path) = with_db(|conn| {
            conn.execute_batch(
                "CREATE TABLE t (v);
                 INSERT INTO t VALUES (1), ('two'), (2.5);",
            )
            .unwrap();
        });
        let reader = SqliteReader::open(&path).unwrap();
        let data = reader.read_table("t").unwrap();
        assert_eq!(data.column_types, vec!["VARCHAR"]);
        assert_eq!(data.rows.len(), 3);
    }

    // T2.5 — sanitize
    #[test]
    fn sanitize_normalizes_table_names() {
        assert_eq!(sanitize("Users"), "users");
        assert_eq!(sanitize("my table!"), "my_table_");
        assert_eq!(sanitize("123tab"), "t_123tab");
        assert_eq!(sanitize("ok_name"), "ok_name");
    }

    // T2.5 — collision suffixes within one mount
    #[test]
    fn assign_view_names_dedupes_collisions() {
        let tables = vec!["data".to_string(), "data".to_string(), "Other".to_string()];
        let assigned = assign_view_names("shop", &tables);
        assert_eq!(
            assigned,
            vec![
                ("data".to_string(), "shop_data".to_string()),
                ("data".to_string(), "shop_data_2".to_string()),
                ("Other".to_string(), "shop_other".to_string()),
            ]
        );
    }

    // T2.6 — row fidelity (NULL, BLOB, negative, unicode)
    #[test]
    fn read_table_preserves_values() {
        let (_dir, path) = with_db(|conn| {
            conn.execute_batch(
                "CREATE TABLE t (i INTEGER, r REAL, s TEXT, b BLOB);
                 INSERT INTO t VALUES (-42, -0.5, 'héllo 世界', x'deadbeef');
                 INSERT INTO t VALUES (NULL, NULL, NULL, NULL);",
            )
            .unwrap();
        });
        let reader = SqliteReader::open(&path).unwrap();
        let data = reader.read_table("t").unwrap();
        assert_eq!(data.rows.len(), 2);
        assert_eq!(data.rows[0][0], SqliteValue::Integer(-42));
        assert_eq!(data.rows[0][1], SqliteValue::Real(-0.5));
        assert_eq!(data.rows[0][2], SqliteValue::Text("héllo 世界".into()));
        assert_eq!(
            data.rows[0][3],
            SqliteValue::Blob(vec![0xde, 0xad, 0xbe, 0xef])
        );
        assert_eq!(data.rows[1][0], SqliteValue::Null);
    }

    // T2.7 — corrupt file
    #[test]
    fn corrupt_file_reports_sqlite_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bad.sqlite");
        std::fs::write(&path, b"this is definitely not a sqlite database").unwrap();
        let err = SqliteReader::open(&path).unwrap_err();
        assert!(matches!(err, DuckAnythingError::Sqlite(_)), "{err:?}");
        assert!(err.to_string().contains("sqlite error"));
    }

    // T2.8 — empty database
    #[test]
    fn empty_db_reports_no_tables() {
        let (_dir, path) = with_db(|conn| {
            conn.execute_batch("CREATE VIEW unused AS SELECT 1;")
                .unwrap();
        });
        let reader = SqliteReader::open(&path).unwrap();
        let err = reader.user_tables().unwrap_err();
        assert!(matches!(err, DuckAnythingError::Sqlite(_)), "{err:?}");
        assert!(err.to_string().contains("no user tables"));
    }
}
