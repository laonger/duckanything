//! SQL editor query helpers: pagination rewriting (`LIMIT`/`OFFSET`), the
//! `count(*)` wrapper for total-row discovery, and the page state machine.

use duckanything_core::format::{QueryResult, cell_to_string};

/// Default rows per result page.
pub const PAGE_SIZE: u64 = 100;

fn skip_quoted(bytes: &[u8], mut i: usize, quote: u8) -> usize {
    i += 1;
    while i < bytes.len() {
        if bytes[i] == quote {
            if i + 1 < bytes.len() && bytes[i + 1] == quote {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_line_comment(bytes: &[u8], mut i: usize) -> usize {
    i += 2;
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn skip_block_comment(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    i += 2;
    while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
        i += 1;
    }
    (i + 2).min(len)
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Splits `sql` into its significant code part and the trailing noise
/// (whitespace, semicolons, and `--` / `/* */` comments).
fn split_trailing_noise(sql: &str) -> (&str, &str) {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut last_end = 0usize;
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        match b {
            b'\'' => i = skip_quoted(bytes, i, b'\''),
            b'"' => i = skip_quoted(bytes, i, b'"'),
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => i = skip_line_comment(bytes, i),
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => i = skip_block_comment(bytes, i),
            _ => {
                if !b.is_ascii_whitespace() && b != b';' && sql.is_char_boundary(i + 1) {
                    last_end = i + 1;
                }
                i += 1;
            }
        }
    }
    (&sql[..last_end], &sql[last_end..])
}

/// Finds the byte offset of the last top-level `LIMIT` keyword in `core`
/// (outside quotes/comments and outside parentheses).
fn find_last_top_level_limit(core: &str) -> Option<usize> {
    let bytes = core.as_bytes();
    let len = bytes.len();
    let mut depth = 0usize;
    let mut last = None;
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        match b {
            b'\'' => i = skip_quoted(bytes, i, b'\''),
            b'"' => i = skip_quoted(bytes, i, b'"'),
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => i = skip_line_comment(bytes, i),
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => i = skip_block_comment(bytes, i),
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ if depth == 0 && is_word_byte(b) => {
                let start = i;
                while i < len && is_word_byte(bytes[i]) {
                    i += 1;
                }
                if core[start..i].eq_ignore_ascii_case("limit") {
                    last = Some(start);
                }
            }
            _ => i += 1,
        }
    }
    last
}

/// Rewrites the outermost `LIMIT [n] [OFFSET m]` clause of `sql` to return
/// page `page` with `page_size` rows. If `sql` has no top-level `LIMIT`, one
/// is appended.
///
/// Trailing semicolons and comments are preserved; `LIMIT`s inside
/// subqueries and string literals are left untouched.
pub fn rewrite_pagination(sql: &str, page: u64, page_size: u64) -> String {
    let (core, suffix) = split_trailing_noise(sql);
    let clause = format!("LIMIT {page_size} OFFSET {}", page.saturating_mul(page_size));
    match find_last_top_level_limit(core) {
        Some(pos) => format!("{}{}{}", &core[..pos], clause, suffix),
        None => {
            let head = core.trim_end();
            if head.is_empty() {
                sql.to_string()
            } else {
                format!("{head} {clause}{suffix}")
            }
        }
    }
}

/// Wraps `sql` in a `SELECT count(*)` so the total row count can be queried
/// without fetching the rows. Trailing semicolons/comments are stripped.
pub fn count_query(sql: &str) -> String {
    let (core, _) = split_trailing_noise(sql);
    format!("SELECT count(*) FROM ({}) AS _t", core.trim_end())
}

/// Extracts the scalar count returned by [`count_query`], if any.
pub fn count_value(result: &QueryResult) -> Option<u64> {
    let cell = result.rows.first()?.first()?;
    cell_to_string(cell).trim().parse::<u64>().ok()
}

/// Whether the query is itself a `count(...)` query (used to skip issuing a
/// second `count(*)` for the total).
pub fn is_count_query(sql: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    lower.contains("count(")
}

/// Page position of a paginated result set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pagination {
    pub page: u64,
    pub page_size: u64,
    /// Total row count, once known (from `count_query` or from observing a
    /// short page).
    pub total_rows: Option<u64>,
}

impl Pagination {
    pub fn new(page_size: u64) -> Self {
        Self {
            page: 0,
            page_size: page_size.max(1),
            total_rows: None,
        }
    }

    pub fn can_prev(&self) -> bool {
        self.page > 0
    }

    /// Whether a next page may exist. With an unknown total it is allowed
    /// optimistically; once the total is known it requires rows beyond the
    /// current page.
    pub fn can_next(&self) -> bool {
        match self.total_rows {
            Some(total) => (self.page + 1).saturating_mul(self.page_size) < total,
            None => true,
        }
    }

    /// Total number of pages, if the total row count is known.
    pub fn page_count(&self) -> Option<u64> {
        let total = self.total_rows?;
        Some(((total + self.page_size - 1) / self.page_size).max(1))
    }

    pub fn offset(&self) -> u64 {
        self.page.saturating_mul(self.page_size)
    }

    /// Resets to the first page with an unknown total (for a new query).
    pub fn reset(&mut self) {
        self.page = 0;
        self.total_rows = None;
    }

    pub fn prev(&mut self) {
        if self.can_prev() {
            self.page -= 1;
        }
    }

    pub fn next(&mut self) {
        if self.can_next() {
            self.page += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckanything_core::engine::Engine;
    use duckanything_core::security::Config;

    #[test]
    fn paginate_rewrites_limit_offset() {
        // Simple query with LIMIT.
        assert_eq!(
            rewrite_pagination("SELECT * FROM t LIMIT 10", 0, 100),
            "SELECT * FROM t LIMIT 100 OFFSET 0"
        );
        assert_eq!(
            rewrite_pagination("SELECT * FROM t LIMIT 10", 2, 100),
            "SELECT * FROM t LIMIT 100 OFFSET 200"
        );
        // Existing OFFSET is replaced.
        assert_eq!(
            rewrite_pagination("SELECT * FROM t LIMIT 10 OFFSET 20", 1, 100),
            "SELECT * FROM t LIMIT 100 OFFSET 100"
        );
        // No LIMIT: appended.
        assert_eq!(
            rewrite_pagination("SELECT * FROM t", 1, 50),
            "SELECT * FROM t LIMIT 50 OFFSET 50"
        );
        // Trailing semicolon preserved.
        assert_eq!(
            rewrite_pagination("SELECT * FROM t LIMIT 5;", 0, 100),
            "SELECT * FROM t LIMIT 100 OFFSET 0;"
        );
        // Trailing comments preserved.
        assert_eq!(
            rewrite_pagination("SELECT * FROM t LIMIT 5 -- last page\n", 1, 100),
            "SELECT * FROM t LIMIT 100 OFFSET 100 -- last page\n"
        );
        assert_eq!(
            rewrite_pagination("SELECT * FROM t LIMIT 5 /* note */", 0, 100),
            "SELECT * FROM t LIMIT 100 OFFSET 0 /* note */"
        );
        // Subquery LIMIT is not touched; outer LIMIT is rewritten.
        assert_eq!(
            rewrite_pagination("SELECT * FROM (SELECT * FROM t LIMIT 5) LIMIT 2", 0, 100),
            "SELECT * FROM (SELECT * FROM t LIMIT 5) LIMIT 100 OFFSET 0"
        );
        // Only a subquery LIMIT: a new outer LIMIT is appended.
        assert_eq!(
            rewrite_pagination("SELECT * FROM (SELECT * FROM t LIMIT 5)", 0, 100),
            "SELECT * FROM (SELECT * FROM t LIMIT 5) LIMIT 100 OFFSET 0"
        );
        // Case-insensitive keyword.
        assert_eq!(
            rewrite_pagination("select * from t limit 5", 0, 100),
            "select * from t LIMIT 100 OFFSET 0"
        );
        // `limit` inside a string literal or comment is not a clause.
        assert_eq!(
            rewrite_pagination("SELECT 'limit 5' AS s FROM t", 0, 100),
            "SELECT 'limit 5' AS s FROM t LIMIT 100 OFFSET 0"
        );
        assert_eq!(
            rewrite_pagination("SELECT * FROM t -- limit 5", 0, 100),
            "SELECT * FROM t LIMIT 100 OFFSET 0 -- limit 5"
        );
    }

    #[test]
    fn count_query_wraps_sql() {
        assert_eq!(
            count_query("SELECT * FROM t"),
            "SELECT count(*) FROM (SELECT * FROM t) AS _t"
        );
        // Trailing semicolon and comment are stripped before wrapping.
        assert_eq!(
            count_query("SELECT * FROM t LIMIT 3;"),
            "SELECT count(*) FROM (SELECT * FROM t LIMIT 3) AS _t"
        );
        assert_eq!(
            count_query("SELECT * FROM t LIMIT 3 -- tail\n"),
            "SELECT count(*) FROM (SELECT * FROM t LIMIT 3) AS _t"
        );
    }

    #[test]
    fn pagination_state_machine() {
        let mut p = Pagination::new(100);
        // First page: prev disabled.
        assert!(!p.can_prev());
        // Total unknown: next allowed optimistically.
        assert!(p.can_next());
        assert_eq!(p.page_count(), None);

        p.total_rows = Some(250);
        assert_eq!(p.page_count(), Some(3));
        assert!(!p.can_prev());
        assert!(p.can_next());

        p.next();
        assert_eq!(p.page, 1);
        assert!(p.can_prev());
        assert!(p.can_next());

        p.next();
        assert_eq!(p.page, 2);
        assert!(p.can_prev());
        // Last page: next disabled.
        assert!(!p.can_next());
        p.next();
        assert_eq!(p.page, 2, "next() must not move past the last page");

        p.prev();
        assert_eq!(p.page, 1);

        // New query resets to page 0 with unknown total.
        p.reset();
        assert_eq!(p.page, 0);
        assert_eq!(p.total_rows, None);
        assert!(!p.can_prev());

        // Exact multiple of page size: no extra empty page.
        let q = Pagination {
            page: 1,
            page_size: 100,
            total_rows: Some(200),
        };
        assert!(q.can_prev());
        assert!(!q.can_next());
    }

    #[test]
    fn end_to_end_paged_query() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("items.csv");
        let mut csv = String::from("id,name\n");
        for i in 0..250 {
            csv.push_str(&format!("{i},row{i}\n"));
        }
        std::fs::write(&csv_path, csv).unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        engine
            .mount_file(&csv_path, Some("items"))
            .expect("mount csv");

        let base = "SELECT * FROM items ORDER BY id";
        let page0 = engine
            .run_query(&rewrite_pagination(base, 0, 100))
            .unwrap();
        let page1 = engine
            .run_query(&rewrite_pagination(base, 1, 100))
            .unwrap();
        let page2 = engine
            .run_query(&rewrite_pagination(base, 2, 100))
            .unwrap();
        assert_eq!(page0.rows.len(), 100);
        assert_eq!(page1.rows.len(), 100);
        assert_eq!(page2.rows.len(), 50);
        assert_eq!(cell_to_string(&page1.rows[0][0]), "100");
        assert_eq!(cell_to_string(&page2.rows[0][0]), "200");

        let count = engine.run_query(&count_query(base)).unwrap();
        assert_eq!(count_value(&count), Some(250));
    }
}
