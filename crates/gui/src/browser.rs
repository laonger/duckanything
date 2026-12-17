//! MinIO/S3 file browser panel logic (W4c).
//!
//! The panel is a pure state machine ([`BrowserState`]) plus a couple of
//! helpers; the UI layer in `main.rs` feeds it entries returned by
//! `engine.list_remote_files(prefix, limit)` on a background thread and runs
//! [`remote_query_sql`] when a file row is double-clicked.

use crate::ds::S3Section;

/// Maximum number of entries requested per listing.
pub const LIST_LIMIT: usize = 1000;

/// Preview SQL for a remote object: an extension-appropriate DuckDB reader
/// wrapped in a 100-row `SELECT`. Unknown extensions fall back to
/// `read_parquet` (the common data-lake default); read errors surface in the
/// query result area as usual.
pub fn remote_query_sql(path: &str) -> String {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    let ext = file_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let read_fn = match ext.as_str() {
        "csv" | "tsv" => "read_csv_auto",
        "json" | "ndjson" | "jsonl" => "read_json_auto",
        _ => "read_parquet",
    };
    let escaped = path.replace('\'', "''");
    format!("SELECT * FROM {read_fn}('{escaped}') LIMIT 100")
}

/// Whether the remote file browser panel is shown for the connection
/// `connection_id`: true only when that connection exists and has a non-blank
/// endpoint.
pub fn browser_visible(connections: &[S3Section], connection_id: Option<&str>) -> bool {
    let Some(id) = connection_id else {
        return false;
    };
    connections
        .iter()
        .find(|section| section.id() == Some(id))
        .is_some_and(|section| {
            section
                .endpoint
                .as_deref()
                .is_some_and(|endpoint| !endpoint.trim().is_empty())
        })
}

/// Whether a listed entry is a directory (its full path ends with `/`).
pub fn is_dir_entry(entry: &str) -> bool {
    entry.ends_with('/')
}

/// Whether `prefix` denotes the bucket root (no bucket selected): blank, or
/// just a scheme such as `s3://` / `http://` / `https://`. At the root the UI
/// lists buckets via `list_s3_buckets` instead of listing objects.
pub fn is_bucket_root(prefix: &str) -> bool {
    let trimmed = prefix.trim();
    trimmed.is_empty() || trimmed.ends_with("://")
}

/// Short label shown in the list: the entry with the current prefix stripped.
pub fn display_name<'a>(prefix: &str, entry: &'a str) -> &'a str {
    let trimmed = entry.strip_prefix(prefix).unwrap_or(entry);
    if trimmed.is_empty() { entry } else { trimmed }
}

/// Byte offset just past the `scheme://` part (0 when there is no scheme).
fn scheme_end(prefix: &str) -> usize {
    prefix.find("://").map(|i| i + 3).unwrap_or(0)
}

/// Trims and ensures a trailing `/` so the prefix lists direct children
/// (`list_remote_files` treats a trailing `/` as "list children of prefix").
fn normalize_prefix(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.ends_with('/') {
        trimmed.to_string()
    } else {
        format!("{trimmed}/")
    }
}

/// Prefix-navigation state of the browser panel.
///
/// `refresh` itself lives in the UI layer: after [`BrowserState::navigate`]
/// (or `begin_refresh`) the UI calls `engine.list_remote_files(&self.prefix,
/// LIST_LIMIT)` off the UI thread and feeds the outcome back through
/// [`BrowserState::set_entries`] / [`BrowserState::fail`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BrowserState {
    /// Current `s3://bucket/dir/` prefix (empty until the user navigates).
    pub prefix: String,
    /// Full paths returned by the last listing (directories end with `/`).
    pub entries: Vec<String>,
    /// Last listing error, shown inline in the panel.
    pub error: Option<String>,
}

impl BrowserState {
    /// Sets a new prefix (normalized to end with `/`), clearing the previous
    /// entries and error. Returns the normalized prefix to list.
    pub fn navigate(&mut self, prefix: &str) -> String {
        self.prefix = normalize_prefix(prefix);
        self.entries.clear();
        self.error = None;
        self.prefix.clone()
    }

    /// Enters a directory entry: either a full path (`s3://bucket/dir/`) or a
    /// name relative to the current prefix (`dir/`). Returns the new prefix.
    pub fn enter_dir(&mut self, entry: &str) -> String {
        let entry = entry.trim();
        let full = if entry.contains("://") {
            entry.to_string()
        } else {
            format!("{}{}", self.prefix, entry)
        };
        self.navigate(&full)
    }

    /// Whether [`Self::go_up`] would move to a parent prefix.
    pub fn can_go_up(&self) -> bool {
        let trimmed = self.prefix.trim_end_matches('/');
        trimmed.len() > scheme_end(&self.prefix)
    }

    /// Moves one segment up: `s3://b/a/` → `s3://b/`, root bucket `s3://b/` →
    /// `s3://`. Returns `None` (and leaves the prefix unchanged) when already
    /// at `s3://` or when no prefix is set.
    pub fn go_up(&mut self) -> Option<String> {
        if !self.can_go_up() {
            return None;
        }
        let trimmed = self.prefix.trim_end_matches('/');
        let end = scheme_end(&self.prefix);
        let next = match trimmed.rfind('/') {
            Some(idx) if idx >= end => format!("{}/", &trimmed[..idx]),
            // Only the bucket is left above the scheme → root.
            Some(_) => self.prefix[..end].to_string(),
            None => return None,
        };
        Some(self.navigate(&next))
    }

    /// Stores a successful listing.
    pub fn set_entries(&mut self, entries: Vec<String>) {
        self.entries = entries;
        self.error = None;
    }

    /// Stores a failed listing (clears stale entries).
    pub fn fail(&mut self, error: String) {
        self.entries.clear();
        self.error = Some(error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s3(id: &str, endpoint: Option<&str>) -> S3Section {
        S3Section {
            id: Some(id.to_string()),
            endpoint: endpoint.map(str::to_string),
            ..Default::default()
        }
    }

    /// Test 1: double-clicking a file produces preview SQL with an
    /// extension-appropriate reader and a 100-row limit.
    #[test]
    fn remote_query_sql_matches_extension() {
        assert_eq!(
            remote_query_sql("s3://bucket/key.csv"),
            "SELECT * FROM read_csv_auto('s3://bucket/key.csv') LIMIT 100"
        );
        assert_eq!(
            remote_query_sql("s3://bucket/data/sales.parquet"),
            "SELECT * FROM read_parquet('s3://bucket/data/sales.parquet') LIMIT 100"
        );
        assert_eq!(
            remote_query_sql("s3://bucket/logs.jsonl"),
            "SELECT * FROM read_json_auto('s3://bucket/logs.jsonl') LIMIT 100"
        );
        // Unknown extension falls back to read_parquet; quotes are escaped.
        assert_eq!(
            remote_query_sql("s3://b/it's a file.orc"),
            "SELECT * FROM read_parquet('s3://b/it''s a file.orc') LIMIT 100"
        );
    }

    /// Test 2: prefix navigation — directory clicks drill in, `go_up` walks
    /// back out, and a fresh prefix from the input box is normalized.
    #[test]
    fn browser_prefix_nav() {
        let mut state = BrowserState::new_for_test("s3://bucket/");

        // Mock entries as returned by list_remote_files("s3://bucket/", N):
        // full paths, directories ending with `/`.
        state.set_entries(vec![
            "s3://bucket/raw/".to_string(),
            "s3://bucket/sales.csv".to_string(),
        ]);
        assert_eq!(state.entries.len(), 2);
        assert!(is_dir_entry("s3://bucket/raw/"));
        assert!(!is_dir_entry("s3://bucket/sales.csv"));
        assert_eq!(
            display_name(&state.prefix, "s3://bucket/sales.csv"),
            "sales.csv"
        );
        assert_eq!(display_name(&state.prefix, "s3://bucket/raw/"), "raw/");

        // Clicking a directory entry (full path) enters it.
        let next = state.enter_dir("s3://bucket/raw/");
        assert_eq!(next, "s3://bucket/raw/");
        assert_eq!(state.prefix, "s3://bucket/raw/");
        assert!(state.entries.is_empty());

        // Relative directory names are appended to the current prefix.
        let next = state.enter_dir("2024/");
        assert_eq!(next, "s3://bucket/raw/2024/");
        assert_eq!(state.prefix, "s3://bucket/raw/2024/");

        // go_up strips one segment at a time down to the scheme root.
        assert_eq!(state.go_up(), Some("s3://bucket/raw/".to_string()));
        assert_eq!(state.go_up(), Some("s3://bucket/".to_string()));
        assert_eq!(state.go_up(), Some("s3://".to_string()));
        assert!(!state.can_go_up());
        assert_eq!(state.go_up(), None);
        assert_eq!(state.prefix, "s3://");

        // Prefix input: trimmed, trailing slash added.
        let prefix = state.navigate("  s3://bucket/dir  ");
        assert_eq!(prefix, "s3://bucket/dir/");
        assert_eq!(state.prefix, "s3://bucket/dir/");

        // Refresh semantics (the UI calls list_remote_files(&state.prefix,
        // limit) after navigate): fail records an error and drops stale
        // entries; set_entries replaces entries and clears the error.
        state.fail("boom".to_string());
        assert_eq!(state.error.as_deref(), Some("boom"));
        assert!(state.entries.is_empty());
        state.set_entries(vec!["s3://bucket/dir/a.csv".to_string()]);
        assert_eq!(state.error, None);
        assert_eq!(state.entries, vec!["s3://bucket/dir/a.csv".to_string()]);
    }

    /// Test 3: the panel is visible only for a known connection with a
    /// non-blank endpoint.
    #[test]
    fn browser_hidden_without_s3() {
        assert!(!browser_visible(&[], None));
        assert!(!browser_visible(&[], Some("a")));
        assert!(!browser_visible(&[s3("a", None)], Some("a")));
        assert!(!browser_visible(&[s3("a", Some(""))], Some("a")));
        assert!(!browser_visible(&[s3("a", Some("   "))], Some("a")));
        // Unknown connection id hides the panel even if another one is valid.
        assert!(!browser_visible(
            &[s3("a", Some("http://127.0.0.1:9000"))],
            Some("b")
        ));
        assert!(!browser_visible(
            &[s3("a", Some("http://127.0.0.1:9000"))],
            None
        ));
        assert!(browser_visible(
            &[
                s3("a", Some("http://127.0.0.1:9000")),
                s3("b", Some("https://s3.amazonaws.com")),
            ],
            Some("b")
        ));
    }

    /// Test 4: bucket-root detection and root listing mapping.
    #[test]
    fn bucket_root_detection_and_listing() {
        assert!(is_bucket_root(""));
        assert!(is_bucket_root("   "));
        assert!(is_bucket_root("s3://"));
        assert!(is_bucket_root(" http:// "));
        assert!(is_bucket_root("https://"));
        assert!(!is_bucket_root("s3://bucket/"));
        assert!(!is_bucket_root("s3:"));
        assert!(!is_bucket_root("bucket/"));

        // Root listing: bucket names become s3://<name>/ directory entries.
        let mut state = BrowserState::default();
        let prefix = state.navigate("");
        assert!(is_bucket_root(&prefix));
        let entries: Vec<String> = ["alpha", "beta"]
            .iter()
            .map(|n| format!("s3://{n}/"))
            .collect();
        state.set_entries(entries);
        assert!(state.entries.iter().all(|e| is_dir_entry(e)));
        // Empty prefix: display_name falls back to the full entry path.
        assert_eq!(display_name(&state.prefix, "s3://alpha/"), "s3://alpha/");

        // Entering a bucket leaves the root; a bare scheme stays at the root.
        let next = state.enter_dir("s3://alpha/");
        assert_eq!(next, "s3://alpha/");
        assert!(!is_bucket_root(&next));

        let mut state = BrowserState::default();
        assert_eq!(state.navigate("s3://"), "s3://");
        assert!(is_bucket_root(&state.prefix));
        assert_eq!(display_name(&state.prefix, "s3://alpha/"), "alpha/");
        assert_eq!(display_name(&state.prefix, "s3://beta/"), "beta/");
    }

    impl BrowserState {
        /// Test helper: a state already on `prefix` (as if the user navigated).
        fn new_for_test(prefix: &str) -> Self {
            let mut state = Self::default();
            state.navigate(prefix);
            state
        }
    }
}
