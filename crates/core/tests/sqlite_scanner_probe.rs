//! 临时探针：验证 bundled duckdb-rs 能否运行时 INSTALL/LOAD sqlite_scanner。
//! 结论确认后删除本文件。
use duckdb::Connection;

#[test]
fn probe_sqlite_scanner() {
    let conn = Connection::open_in_memory().unwrap();
    match conn.execute_batch("INSTALL sqlite_scanner") {
        Ok(_) => println!("INSTALL sqlite_scanner: OK"),
        Err(e) => {
            println!("INSTALL sqlite_scanner FAILED: {e}");
            return;
        }
    }
    match conn.execute_batch("LOAD sqlite_scanner") {
        Ok(_) => println!("LOAD sqlite_scanner: OK"),
        Err(e) => {
            println!("LOAD sqlite_scanner FAILED: {e}");
            return;
        }
    }
    // 建一个临时 sqlite 文件验证 sqlite_scan 查询
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("probe.sqlite");
    let sqlite = rusqlite::Connection::open(&path).unwrap();
    sqlite
        .execute_batch("CREATE TABLE t (a INTEGER, b TEXT); INSERT INTO t VALUES (1,'x'),(2,'y');")
        .unwrap();
    let p = path.to_string_lossy().replace('\'', "''");
    let sql = format!("SELECT count(*) FROM sqlite_scan('{p}', 't')");
    match conn.query_row(&sql, [], |r| r.get::<_, i64>(0)) {
        Ok(n) => println!("sqlite_scan query: OK, rows={n}"),
        Err(e) => println!("sqlite_scan query FAILED: {e}"),
    }
}
