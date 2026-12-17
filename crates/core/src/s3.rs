//! S3-compatible object storage configuration (`DUCKANYTHING_S3_*`).
//!
//! DuckDB's bundled `httpfs` extension reads `s3://`, `http://` and
//! `https://` paths. Credentials and endpoint settings are passed to DuckDB
//! through `SET s3_*` statements; when none of the variables are set, no
//! statements are executed and the engine behaves exactly like a local-only
//! instance.

#![allow(dead_code)]

use std::env;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use duckdb::Connection;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use crate::engine::sql_string_literal;
use crate::error::DuckAnythingError;

pub const ENV_S3_ENDPOINT: &str = "DUCKANYTHING_S3_ENDPOINT";
pub const ENV_S3_ACCESS_KEY_ID: &str = "DUCKANYTHING_S3_ACCESS_KEY_ID";
pub const ENV_S3_SECRET_ACCESS_KEY: &str = "DUCKANYTHING_S3_SECRET_ACCESS_KEY";
pub const ENV_S3_REGION: &str = "DUCKANYTHING_S3_REGION";
pub const ENV_S3_USE_SSL: &str = "DUCKANYTHING_S3_USE_SSL";
pub const ENV_S3_URL_STYLE: &str = "DUCKANYTHING_S3_URL_STYLE";

pub const DEFAULT_S3_REGION: &str = "us-east-1";
pub const DEFAULT_S3_USE_SSL: bool = true;
pub const DEFAULT_S3_URL_STYLE: &str = "path";

/// S3 connection settings read from the environment.
///
/// Every field is `Option`: `None` means the corresponding variable was not
/// set (or was blank). The `*_or_default` accessors expose the effective value
/// used when *any* S3 variable is configured.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct S3Config {
    pub endpoint: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
    pub region: Option<String>,
    pub use_ssl: Option<bool>,
    pub url_style: Option<String>,
}

impl S3Config {
    /// Reads the `DUCKANYTHING_S3_*` variables. Blank values are treated as
    /// unset; an invalid boolean for `DUCKANYTHING_S3_USE_SSL` is a `Config`
    /// error.
    pub fn from_env() -> Result<Self, DuckAnythingError> {
        Self::from_lookup(|name| env::var(name).ok())
    }

    /// Parses settings through `lookup` (injectable for tests).
    pub fn from_lookup<F>(lookup: F) -> Result<Self, DuckAnythingError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let read = |name: &str| lookup(name).filter(|v| !v.trim().is_empty());
        let use_ssl = match read(ENV_S3_USE_SSL) {
            Some(raw) => Some(parse_bool(ENV_S3_USE_SSL, &raw)?),
            None => None,
        };
        Ok(Self {
            endpoint: read(ENV_S3_ENDPOINT),
            access_key_id: read(ENV_S3_ACCESS_KEY_ID),
            secret_access_key: read(ENV_S3_SECRET_ACCESS_KEY),
            region: read(ENV_S3_REGION),
            use_ssl,
            url_style: read(ENV_S3_URL_STYLE),
        })
    }

    /// True when at least one S3 environment variable was set.
    pub fn is_configured(&self) -> bool {
        self.endpoint.is_some()
            || self.access_key_id.is_some()
            || self.secret_access_key.is_some()
            || self.region.is_some()
            || self.use_ssl.is_some()
            || self.url_style.is_some()
    }

    pub fn region_or_default(&self) -> &str {
        self.region.as_deref().unwrap_or(DEFAULT_S3_REGION)
    }

    pub fn use_ssl_or_default(&self) -> bool {
        if let Some(ssl) = self.use_ssl {
            return ssl;
        }
        // An explicit scheme in the endpoint is a strong signal: MinIO-style
        // plain-HTTP endpoints are commonly written as `http://host:port`,
        // and defaulting to TLS there makes DuckDB hang on the handshake
        // against a non-TLS server until the query times out.
        match self.endpoint.as_deref().map(str::trim) {
            Some(e) if e.starts_with("https://") => true,
            Some(e) if e.starts_with("http://") => false,
            _ => DEFAULT_S3_USE_SSL,
        }
    }

    pub fn url_style_or_default(&self) -> &str {
        self.url_style.as_deref().unwrap_or(DEFAULT_S3_URL_STYLE)
    }

    /// Returns the endpoint in the bare `host[:port]` form DuckDB expects:
    /// trimmed, without an explicit `http(s)://` scheme and without trailing
    /// slashes. DuckDB builds request URLs as `{proto}://{endpoint}/{bucket}`,
    /// so a scheme or trailing slash would yield malformed URLs like
    /// `http://127.0.0.1:9000//bucket/` and bogus hostname resolution errors.
    pub fn normalized_endpoint(&self) -> Option<String> {
        self.endpoint.as_deref().map(|raw| {
            let trimmed = raw.trim().trim_end_matches('/');
            trimmed
                .strip_prefix("https://")
                .or_else(|| trimmed.strip_prefix("http://"))
                .unwrap_or(trimmed)
                .trim_end_matches('/')
                .to_string()
        })
    }

    /// The DuckDB `CREATE OR REPLACE SECRET` statement for this configuration
    /// under the legacy unscoped name `duckanything_s3`.
    ///
    /// DuckDB 1.1 removed the legacy `SET s3_*` connection settings: they are
    /// accepted but silently ignored (`current_setting('s3_access_key_id')`
    /// returns NULL), so credentials must be registered as a named SECRET.
    /// Nothing is emitted when no variable is set. Otherwise every effective
    /// value is included, falling back to the documented defaults for fields
    /// that were omitted, so e.g. setting only the endpoint still selects
    /// path-style access for MinIO. The endpoint is normalized via
    /// [`Self::normalized_endpoint`] before being handed to DuckDB.
    pub fn set_statements(&self) -> Vec<String> {
        self.set_statements_named(DEFAULT_SECRET_NAME)
    }

    /// Like [`Self::set_statements`], but under an explicit secret name
    /// (must be a legal bare identifier; callers usually pass a value built
    /// with [`scoped_secret_name`] or [`DEFAULT_SECRET_NAME`]).
    pub fn set_statements_named(&self, secret_name: &str) -> Vec<String> {
        self.set_statements_named_scoped(secret_name, None)
    }

    /// Like [`Self::set_statements_named`], additionally restricting the
    /// secret to `scope` (e.g. `s3://mybucket`). DuckDB picks the most
    /// specific matching scope when several secrets exist; two unscoped
    /// secrets would make every S3 request ambiguous, so each per-connection
    /// secret must carry a bucket scope.
    pub fn set_statements_named_scoped(
        &self,
        secret_name: &str,
        scope: Option<&str>,
    ) -> Vec<String> {
        if !self.is_configured() {
            return Vec::new();
        }
        let mut params = vec!["TYPE S3".to_string()];
        if let Some(v) = &self.access_key_id {
            params.push(format!("KEY_ID {}", sql_string_literal(v)));
        }
        if let Some(v) = &self.secret_access_key {
            params.push(format!("SECRET {}", sql_string_literal(v)));
        }
        params.push(format!(
            "REGION {}",
            sql_string_literal(self.region_or_default())
        ));
        if let Some(v) = self.normalized_endpoint() {
            params.push(format!("ENDPOINT {}", sql_string_literal(&v)));
        }
        params.push(format!("USE_SSL {}", self.use_ssl_or_default()));
        params.push(format!(
            "URL_STYLE {}",
            sql_string_literal(self.url_style_or_default())
        ));
        if let Some(scope) = scope {
            params.push(format!("SCOPE {}", sql_string_literal(scope)));
        }
        vec![format!(
            "CREATE OR REPLACE SECRET {secret_name} ({})",
            params.join(", ")
        )]
    }

    /// Applies the settings to a fresh DuckDB connection (unscoped default
    /// secret `duckanything_s3`).
    pub fn apply(&self, conn: &Connection) -> Result<(), DuckAnythingError> {
        let stmts = self.set_statements();
        if stmts.is_empty() {
            return Ok(());
        }
        conn.execute_batch(&stmts.join("; "))?;
        Ok(())
    }
}

/// Default (unscoped) secret name for the engine-wide S3 configuration.
pub const DEFAULT_SECRET_NAME: &str = "duckanything_s3";

/// Secret name for a bucket-scoped connection secret:
/// `duckanything_s3_<connection>_<bucket>`, both parts sanitized with the same
/// rule as view/table names (lowercase `[a-z0-9_]`, leading digit prefixed
/// with `t_`).
pub fn scoped_secret_name(connection_id: &str, bucket: &str) -> String {
    format!(
        "{DEFAULT_SECRET_NAME}_{}_{}",
        secret_ident_part(connection_id),
        secret_ident_part(bucket)
    )
}

fn secret_ident_part(raw: &str) -> String {
    let cleaned = crate::sqlite::sanitize(raw.trim());
    if cleaned.is_empty() {
        "s3".to_string()
    } else {
        cleaned
    }
}

/// Scoped `CREATE OR REPLACE SECRET` statements for a connection serving
/// `bucket` (`SCOPE 's3://<bucket>'`). Empty when the connection has no
/// effective configuration.
pub fn scoped_secret_statements(
    connection_id: &str,
    config: &S3Config,
    bucket: &str,
) -> Vec<String> {
    let scope = format!("s3://{bucket}");
    config.set_statements_named_scoped(&scoped_secret_name(connection_id, bucket), Some(&scope))
}

/// Loads DuckDB's `httpfs` extension (needed for `s3://` / `http(s)://` paths).
///
/// Called lazily on the first remote mount so a local-only engine never
/// touches the network. `INSTALL` downloads the signed extension binary once
/// (requires network access); afterwards it is served from the local DuckDB
/// extension cache (`~/.duckdb/extensions/`) and `LOAD` works offline.
pub fn ensure_httpfs(conn: &Connection) -> Result<(), DuckAnythingError> {
    match conn.execute_batch("INSTALL httpfs; LOAD httpfs;") {
        Ok(()) => Ok(()),
        Err(e) => Err(DuckAnythingError::Config(format!(
            "failed to load the httpfs extension (required for remote paths, \
             and the first install needs network access): {e}"
        ))),
    }
}

type HmacSha256 = Hmac<Sha256>;

/// SHA-256 of an empty request body (hex).
const EMPTY_PAYLOAD_SHA256: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex_encode(&digest)
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac =
        <HmacSha256 as KeyInit>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn signing_key(secret_key: &str, date_stamp: &str, region: &str, service: &str) -> Vec<u8> {
    let k_date = hmac_sha256(
        format!("AWS4{secret_key}").as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

/// Signs a SigV4 request and returns the `Authorization` header value.
///
/// `canonical_headers` holds one `name:value\n` line per signed header (in the
/// same order as `signed_headers`, lower-case names); `payload_hash` is the
/// hex SHA-256 of the request body. `amz_date` is `YYYYMMDD'T'HHMMSS'Z'`.
#[allow(clippy::too_many_arguments)]
pub fn sign_request(
    method: &str,
    canonical_uri: &str,
    canonical_query: &str,
    canonical_headers: &str,
    signed_headers: &str,
    payload_hash: &str,
    region: &str,
    service: &str,
    access_key: &str,
    secret_key: &str,
    amz_date: &str,
) -> String {
    let date_stamp = &amz_date[..amz_date.len().min(8)];
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let key = signing_key(secret_key, date_stamp, region, service);
    let signature = hex_encode(&hmac_sha256(&key, string_to_sign.as_bytes()));
    format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
    )
}

/// Converts days since 1970-01-01 to a proleptic Gregorian `(year, month, day)`
/// (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Returns `(amz_date, date_stamp)` in UTC: `YYYYMMDD'T'HHMMSS'Z'` and
/// `YYYYMMDD`.
fn utc_timestamps(now: SystemTime) -> (String, String) {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days);
    let date_stamp = format!("{y:04}{mo:02}{d:02}");
    let amz_date = format!("{date_stamp}T{h:02}{m:02}{s:02}Z");
    (amz_date, date_stamp)
}

/// Extracts `<Name>...</Name>` values (bucket names) from a ListBuckets XML
/// response by plain string scanning (no XML parser dependency).
pub fn parse_bucket_names(xml: &str) -> Vec<String> {
    const OPEN: &str = "<Name>";
    const CLOSE: &str = "</Name>";
    let mut names = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start + OPEN.len()..];
        let Some(end) = after.find(CLOSE) else { break };
        let name = after[..end].trim();
        if !name.is_empty() {
            names.push(name.to_string());
        }
        rest = &after[end + CLOSE.len()..];
    }
    names
}

/// Result of one S3 ListObjectsV2 page: object keys and (with a delimiter)
/// the common prefixes returned instead of keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct S3ObjectListing {
    pub keys: Vec<String>,
    pub prefixes: Vec<String>,
}

/// Percent-encodes a string for a SigV4 canonical query string / URL query
/// (RFC 3986 unreserved characters kept, everything else `%XX` uppercase).
fn uri_encode(input: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// Decodes the five XML predefined entities (`&amp; &lt; &gt; &quot; &apos;`)
/// in `input`. Unknown entities are left untouched; decoding is single-pass so
/// `&amp;lt;` becomes `&lt;`, not `<`.
pub fn decode_xml_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        match after.find(';') {
            Some(semi) if (1..=10).contains(&semi) => {
                let entity = &after[1..semi];
                match entity {
                    "amp" => out.push('&'),
                    "lt" => out.push('<'),
                    "gt" => out.push('>'),
                    "quot" => out.push('"'),
                    "apos" => out.push('\''),
                    _ => out.push_str(&after[..=semi]),
                }
                rest = &after[semi + 1..];
            }
            _ => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Extracts the raw text of the first `<tag>...</tag>` inside `block`.
fn extract_tag(block: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = block.find(&open)? + open.len();
    let after = &block[start..];
    let end = after.find(&close)?;
    Some(after[..end].to_string())
}

/// Parses a ListObjectsV2 XML response by plain string scanning (no XML
/// parser dependency). Keys come from `<Contents>` blocks, prefixes from
/// `<CommonPrefixes>` blocks (so the `<Prefix>` request echo and the
/// delimiter-truncated `<Prefix>` text elsewhere are ignored). XML entities
/// in the values are decoded.
pub fn parse_list_objects(xml: &str) -> S3ObjectListing {
    let mut keys = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<Contents>") {
        let after = &rest[start + "<Contents>".len()..];
        let Some(end) = after.find("</Contents>") else {
            break;
        };
        let block = &after[..end];
        if let Some(key) = extract_tag(block, "Key") {
            keys.push(decode_xml_entities(&key));
        }
        rest = &after[end + "</Contents>".len()..];
    }

    let mut prefixes = Vec::new();
    let mut scan = xml;
    while let Some(start) = scan.find("<CommonPrefixes>") {
        let after = &scan[start + "<CommonPrefixes>".len()..];
        let Some(end) = after.find("</CommonPrefixes>") else {
            break;
        };
        let block = &after[..end];
        if let Some(prefix) = extract_tag(block, "Prefix") {
            prefixes.push(decode_xml_entities(&prefix));
        }
        scan = &after[end + "</CommonPrefixes>".len()..];
    }

    S3ObjectListing { keys, prefixes }
}

/// Matches `text` against a glob `pattern` supporting `*` (any sequence,
/// including `/`) and `?` (any single character). All other characters match
/// literally.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Lists objects in `bucket` under `prefix` via one S3 ListObjectsV2 request
/// (`GET /{bucket}?list-type=2...`, SigV4 signed, path-style).
///
/// Returns at most `max_keys` entries (clamped to S3's 1..=1000). When
/// `delimiter` is non-empty (typically `/`), keys that contain the delimiter
/// after `prefix` are collapsed into `prefixes` instead of `keys`. Single
/// page only — no continuation-token pagination.
pub fn list_objects(
    config: &S3Config,
    bucket: &str,
    prefix: &str,
    delimiter: &str,
    max_keys: u32,
    timeout_secs: u64,
) -> Result<S3ObjectListing, DuckAnythingError> {
    let bucket = bucket.trim_matches('/');
    if bucket.is_empty() {
        return Err(DuckAnythingError::PathValidation(
            "S3 bucket name is empty".to_string(),
        ));
    }
    let (host, scheme) = endpoint_host_and_scheme(config)?;
    let region = config.region_or_default();
    let access_key = config.access_key_id.as_deref().unwrap_or("");
    let secret_key = config.secret_access_key.as_deref().unwrap_or("");
    let (amz_date, _) = utc_timestamps(SystemTime::now());

    let max_keys = max_keys.clamp(1, 1000);
    let mut params: Vec<(&str, String)> = vec![
        ("list-type", "2".to_string()),
        ("max-keys", max_keys.to_string()),
    ];
    if !delimiter.is_empty() {
        params.push(("delimiter", delimiter.to_string()));
    }
    if !prefix.is_empty() {
        params.push(("prefix", prefix.to_string()));
    }
    params.sort_by(|a, b| a.0.cmp(b.0));
    let canonical_query = params
        .iter()
        .map(|(k, v)| format!("{}={}", uri_encode(k), uri_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let canonical_uri = format!("/{}", uri_encode(bucket));

    let canonical_headers = format!(
        "host:{host}\nx-amz-content-sha256:{EMPTY_PAYLOAD_SHA256}\nx-amz-date:{amz_date}\n"
    );
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let authorization = sign_request(
        "GET",
        &canonical_uri,
        &canonical_query,
        &canonical_headers,
        signed_headers,
        EMPTY_PAYLOAD_SHA256,
        region,
        "s3",
        access_key,
        secret_key,
        &amz_date,
    );
    let url = format!("{scheme}://{host}{canonical_uri}?{canonical_query}");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout_secs.max(1))))
        .http_status_as_error(false)
        .build()
        .into();
    let mut response = agent
        .get(&url)
        .header("Authorization", &authorization)
        .header("x-amz-content-sha256", EMPTY_PAYLOAD_SHA256)
        .header("x-amz-date", &amz_date)
        .call()
        .map_err(|e| {
            DuckAnythingError::PathValidation(format!("list objects request to {url} failed: {e}"))
        })?;
    let status = response.status().as_u16();
    let body = response.body_mut().read_to_string().map_err(|e| {
        DuckAnythingError::PathValidation(format!(
            "list objects response from {url} could not be read: {e}"
        ))
    })?;
    if !(200..300).contains(&status) {
        let snippet: String = body.trim().chars().take(300).collect();
        return Err(DuckAnythingError::PathValidation(format!(
            "list objects failed with HTTP {status}: {snippet}"
        )));
    }
    Ok(parse_list_objects(&body))
}

/// Resolves the endpoint into `(host[:port], scheme)`. An explicit scheme in
/// the endpoint (`http://` / `https://`) wins; otherwise `use_ssl` selects it.
fn endpoint_host_and_scheme(config: &S3Config) -> Result<(String, String), DuckAnythingError> {
    let endpoint = config
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .ok_or_else(|| {
            DuckAnythingError::Config("未配置 S3（DUCKANYTHING_S3_ENDPOINT 为空）".to_string())
        })?;
    let endpoint = endpoint.trim_end_matches('/');
    let (scheme, host) = if let Some(rest) = endpoint.strip_prefix("https://") {
        ("https", rest)
    } else if let Some(rest) = endpoint.strip_prefix("http://") {
        ("http", rest)
    } else if config.use_ssl_or_default() {
        ("https", endpoint)
    } else {
        ("http", endpoint)
    };
    let host = host.split('/').next().unwrap_or(host).trim().to_string();
    if host.is_empty() {
        return Err(DuckAnythingError::Config(format!(
            "invalid S3 endpoint '{endpoint}'"
        )));
    }
    Ok((host, scheme.to_string()))
}

/// Lists all buckets via the S3 ListBuckets API (`GET /`, SigV4 signed).
///
/// Works with S3 and MinIO; the endpoint host is used path-style regardless of
/// `url_style`. Returns bucket names (without the `s3://` scheme).
pub fn list_buckets(
    config: &S3Config,
    timeout_secs: u64,
) -> Result<Vec<String>, DuckAnythingError> {
    let (host, scheme) = endpoint_host_and_scheme(config)?;
    let region = config.region_or_default();
    let access_key = config.access_key_id.as_deref().unwrap_or("");
    let secret_key = config.secret_access_key.as_deref().unwrap_or("");
    let (amz_date, _) = utc_timestamps(SystemTime::now());
    let canonical_headers = format!(
        "host:{host}\nx-amz-content-sha256:{EMPTY_PAYLOAD_SHA256}\nx-amz-date:{amz_date}\n"
    );
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let authorization = sign_request(
        "GET",
        "/",
        "",
        &canonical_headers,
        signed_headers,
        EMPTY_PAYLOAD_SHA256,
        region,
        "s3",
        access_key,
        secret_key,
        &amz_date,
    );
    let url = format!("{scheme}://{host}/");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout_secs.max(1))))
        .http_status_as_error(false)
        .build()
        .into();
    let mut response = agent
        .get(&url)
        .header("Authorization", &authorization)
        .header("x-amz-content-sha256", EMPTY_PAYLOAD_SHA256)
        .header("x-amz-date", &amz_date)
        .call()
        .map_err(|e| {
            DuckAnythingError::PathValidation(format!("list buckets request to {url} failed: {e}"))
        })?;
    let status = response.status().as_u16();
    let body = response.body_mut().read_to_string().map_err(|e| {
        DuckAnythingError::PathValidation(format!(
            "list buckets response from {url} could not be read: {e}"
        ))
    })?;
    if !(200..300).contains(&status) {
        let snippet: String = body.trim().chars().take(300).collect();
        return Err(DuckAnythingError::PathValidation(format!(
            "list buckets failed with HTTP {status}: {snippet}"
        )));
    }
    Ok(parse_bucket_names(&body))
}

fn parse_bool(name: &str, raw: &str) -> Result<bool, DuckAnythingError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(DuckAnythingError::Config(format!(
            "{name}='{raw}' is not a valid boolean (expected true/false)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| {
            owned
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn unset_produces_no_statements() {
        let cfg = S3Config::from_lookup(lookup(&[])).unwrap();
        assert!(!cfg.is_configured());
        assert!(cfg.set_statements().is_empty());
    }

    #[test]
    fn defaults_are_applied_when_any_var_is_set() {
        let cfg = S3Config::from_lookup(lookup(&[(ENV_S3_ENDPOINT, "127.0.0.1:9000")])).unwrap();
        assert_eq!(cfg.region_or_default(), "us-east-1");
        assert!(cfg.use_ssl_or_default());
        assert_eq!(cfg.url_style_or_default(), "path");
        let stmts = cfg.set_statements().join("; ");
        // No credentials configured — the secret omits KEY_ID/SECRET entirely
        // (DuckDB then reads them from the environment/credential chain).
        assert!(!stmts.contains("KEY_ID"), "{stmts}");
        assert!(stmts.contains("REGION 'us-east-1'"), "{stmts}");
        assert!(stmts.contains("USE_SSL true"), "{stmts}");
        assert!(stmts.contains("URL_STYLE 'path'"), "{stmts}");
        assert!(stmts.contains("ENDPOINT '127.0.0.1:9000'"), "{stmts}");
    }

    #[test]
    fn explicit_values_and_escaping() {
        let cfg = S3Config::from_lookup(lookup(&[
            (ENV_S3_ACCESS_KEY_ID, "minioadmin"),
            (ENV_S3_SECRET_ACCESS_KEY, "it's-secret"),
            (ENV_S3_REGION, "cn-north-1"),
            (ENV_S3_USE_SSL, "FALSE"),
            (ENV_S3_URL_STYLE, "vhost"),
        ]))
        .unwrap();
        assert!(!cfg.use_ssl_or_default());
        let stmts = cfg.set_statements().join("; ");
        assert!(stmts.contains("SECRET 'it''s-secret'"), "{stmts}");
        assert!(stmts.contains("REGION 'cn-north-1'"), "{stmts}");
        assert!(stmts.contains("USE_SSL false"), "{stmts}");
        assert!(stmts.contains("URL_STYLE 'vhost'"), "{stmts}");
    }

    #[test]
    fn endpoint_is_normalized_for_duckdb() {
        // Scheme and trailing slashes must not reach DuckDB's s3_endpoint:
        // DuckDB joins `{proto}://{endpoint}/{bucket}` and would otherwise
        // request e.g. `http://127.0.0.1:9000//bucket/` (double slash).
        let cfg = S3Config::from_lookup(lookup(&[(ENV_S3_ENDPOINT, "  http://127.0.0.1:9000/  ")]))
            .unwrap();
        assert_eq!(cfg.normalized_endpoint().as_deref(), Some("127.0.0.1:9000"));
        let stmts = cfg.set_statements().join("; ");
        assert!(stmts.contains("ENDPOINT '127.0.0.1:9000'"), "{stmts}");
        assert!(!stmts.contains("http://"), "{stmts}");

        let cfg = S3Config::from_lookup(lookup(&[(ENV_S3_ENDPOINT, "https://minio.example.com")]))
            .unwrap();
        assert_eq!(
            cfg.normalized_endpoint().as_deref(),
            Some("minio.example.com")
        );

        // Bare host:port stays untouched.
        let cfg = S3Config::from_lookup(lookup(&[(ENV_S3_ENDPOINT, "127.0.0.1:9000")])).unwrap();
        assert_eq!(cfg.normalized_endpoint().as_deref(), Some("127.0.0.1:9000"));
    }

    #[test]
    fn use_ssl_is_inferred_from_endpoint_scheme() {
        // Plain-HTTP MinIO endpoints must not fall back to the TLS default,
        // otherwise DuckDB hangs on the HTTPS handshake and the query times
        // out.
        let cfg =
            S3Config::from_lookup(lookup(&[(ENV_S3_ENDPOINT, "http://127.0.0.1:9000/")])).unwrap();
        assert!(!cfg.use_ssl_or_default());
        let stmts = cfg.set_statements().join("; ");
        assert!(stmts.contains("USE_SSL false"), "{stmts}");

        let cfg = S3Config::from_lookup(lookup(&[(ENV_S3_ENDPOINT, "https://minio.example.com")]))
            .unwrap();
        assert!(cfg.use_ssl_or_default());

        // Bare host:port keeps the documented default (TLS).
        let cfg = S3Config::from_lookup(lookup(&[(ENV_S3_ENDPOINT, "127.0.0.1:9000")])).unwrap();
        assert!(cfg.use_ssl_or_default());

        // An explicit setting always wins over the scheme.
        let cfg = S3Config::from_lookup(lookup(&[
            (ENV_S3_ENDPOINT, "http://127.0.0.1:9000"),
            (ENV_S3_USE_SSL, "true"),
        ]))
        .unwrap();
        assert!(cfg.use_ssl_or_default());
    }

    #[test]
    fn invalid_boolean_is_a_config_error() {
        let err = S3Config::from_lookup(lookup(&[(ENV_S3_USE_SSL, "sometimes")])).unwrap_err();
        assert!(matches!(err, DuckAnythingError::Config(_)), "{err:?}");
        assert!(err.to_string().contains(ENV_S3_USE_SSL));
    }

    #[test]
    fn blank_values_are_treated_as_unset() {
        let cfg = S3Config::from_lookup(lookup(&[(ENV_S3_ENDPOINT, "   "), (ENV_S3_USE_SSL, "")]))
            .unwrap();
        assert!(!cfg.is_configured());
        assert!(cfg.set_statements().is_empty());
    }

    #[test]
    fn secret_names_are_sanitized_per_connection_and_bucket() {
        assert_eq!(
            scoped_secret_name("My Conn 1", "Data-Bucket"),
            "duckanything_s3_my_conn_1_data_bucket"
        );
        // Leading digits get the `t_` prefix (same rule as view names).
        assert_eq!(
            scoped_secret_name("3conn", "0bucket"),
            "duckanything_s3_t_3conn_t_0bucket"
        );
        // Empty parts fall back to `s3` so the name stays a legal identifier.
        assert_eq!(scoped_secret_name("", "  "), "duckanything_s3_s3_s3");
    }

    #[test]
    fn named_and_scoped_secret_statements() {
        let cfg = S3Config::from_lookup(lookup(&[
            (ENV_S3_ENDPOINT, "http://127.0.0.1:9000"),
            (ENV_S3_ACCESS_KEY_ID, "minioadmin"),
            (ENV_S3_SECRET_ACCESS_KEY, "s3cr3t"),
        ]))
        .unwrap();

        // Unscoped named secret (custom name, no SCOPE clause).
        let named = cfg
            .set_statements_named("my_secret")
            .join("; ");
        assert!(
            named.starts_with("CREATE OR REPLACE SECRET my_secret (TYPE S3,"),
            "{named}"
        );
        assert!(!named.contains("SCOPE"), "{named}");

        // Scoped connection secret carries its own name and bucket scope.
        let stmts = scoped_secret_statements("MinIO Prod", &cfg, "analytics");
        assert_eq!(stmts.len(), 1);
        let stmt = &stmts[0];
        assert!(
            stmt.starts_with(
                "CREATE OR REPLACE SECRET duckanything_s3_minio_prod_analytics (TYPE S3,"
            ),
            "{stmt}"
        );
        assert!(stmt.contains("SCOPE 's3://analytics'"), "{stmt}");
        assert!(stmt.contains("KEY_ID 'minioadmin'"), "{stmt}");
        assert!(stmt.contains("SECRET 's3cr3t'"), "{stmt}");

        // An unconfigured connection emits no secret at all.
        assert!(scoped_secret_statements("x", &S3Config::default(), "b").is_empty());
        assert!(S3Config::default().set_statements_named("x").is_empty());
    }

    #[test]
    fn sigv4_matches_aws_get_object_test_vector() {
        // AWS SigV4 documentation example: GET object with a Range header.
        let headers = format!(
            "host:examplebucket.s3.amazonaws.com\nrange:bytes=0-9\nx-amz-content-sha256:{}x-amz-date:20130524T000000Z\n",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\n"
        );
        let auth = sign_request(
            "GET",
            "/test.txt",
            "",
            &headers,
            "host;range;x-amz-content-sha256;x-amz-date",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "us-east-1",
            "s3",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "20130524T000000Z",
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn utc_timestamps_format_dates() {
        assert_eq!(
            utc_timestamps(UNIX_EPOCH),
            ("19700101T000000Z".to_string(), "19700101".to_string())
        );
        let epoch_2013 = UNIX_EPOCH + std::time::Duration::from_secs(1_369_353_600);
        assert_eq!(
            utc_timestamps(epoch_2013),
            ("20130524T000000Z".to_string(), "20130524".to_string())
        );
    }

    #[test]
    fn parse_bucket_names_extracts_names_and_handles_empty() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListAllMyBucketsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Owner><ID>owner-id</ID><DisplayName>owner</DisplayName></Owner>
  <Buckets>
    <Bucket><Name>alpha</Name><CreationDate>2024-01-01T00:00:00.000Z</CreationDate></Bucket>
    <Bucket><Name>beta</Name><CreationDate>2024-01-02T00:00:00.000Z</CreationDate></Bucket>
  </Buckets>
</ListAllMyBucketsResult>"#;
        assert_eq!(parse_bucket_names(xml), vec!["alpha", "beta"]);
        assert!(parse_bucket_names("").is_empty());
        assert!(parse_bucket_names("<Buckets></Buckets>").is_empty());
    }

    #[test]
    fn endpoint_scheme_prefers_explicit_scheme() {
        let mut cfg = S3Config {
            endpoint: Some("http://127.0.0.1:9000/".into()),
            use_ssl: Some(true),
            ..S3Config::default()
        };
        assert_eq!(
            endpoint_host_and_scheme(&cfg).unwrap(),
            ("127.0.0.1:9000".to_string(), "http".to_string())
        );
        cfg.endpoint = Some("minio.local:9000".into());
        assert_eq!(
            endpoint_host_and_scheme(&cfg).unwrap(),
            ("minio.local:9000".to_string(), "https".to_string())
        );
        cfg.use_ssl = Some(false);
        assert_eq!(
            endpoint_host_and_scheme(&cfg).unwrap(),
            ("minio.local:9000".to_string(), "http".to_string())
        );
    }

    /// Live check against a real S3/MinIO endpoint. Requires
    /// `DUCKANYTHING_S3_*` variables (endpoint, keys, region, …).
    #[test]
    #[ignore]
    fn list_buckets_live() {
        let config = S3Config::from_env().unwrap();
        let buckets = list_buckets(&config, 15).unwrap();
        println!("buckets: {buckets:?}");
        assert!(!buckets.is_empty());
    }

    #[test]
    fn parse_list_objects_extracts_keys_prefixes_and_entities() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>parseable</Name>
  <Prefix>data/</Prefix>
  <Delimiter>/</Delimiter>
  <MaxKeys>2</MaxKeys>
  <IsTruncated>true</IsTruncated>
  <Contents>
    <Key>data/a&amp;b.csv</Key>
    <LastModified>2024-01-01T00:00:00.000Z</LastModified>
    <Size>10</Size>
  </Contents>
  <Contents>
    <Key>data/&lt;x&gt; &quot;q&quot; &apos;s&apos;.parquet</Key>
    <LastModified>2024-01-02T00:00:00.000Z</LastModified>
  </Contents>
  <CommonPrefixes><Prefix>data/sub&amp;dir/</Prefix></CommonPrefixes>
  <CommonPrefixes><Prefix>data/other/</Prefix></CommonPrefixes>
</ListBucketResult>"#;
        let listing = parse_list_objects(xml);
        assert_eq!(
            listing.keys,
            vec![
                "data/a&b.csv".to_string(),
                "data/<x> \"q\" 's'.parquet".to_string(),
            ]
        );
        assert_eq!(
            listing.prefixes,
            vec!["data/sub&dir/".to_string(), "data/other/".to_string()]
        );
    }

    #[test]
    fn parse_list_objects_handles_empty_and_no_common_prefixes() {
        let xml = r#"<ListBucketResult>
  <Prefix>data/</Prefix>
  <IsTruncated>false</IsTruncated>
  <Contents><Key>data/only.csv</Key></Contents>
</ListBucketResult>"#;
        let listing = parse_list_objects(xml);
        assert_eq!(listing.keys, vec!["data/only.csv".to_string()]);
        assert!(listing.prefixes.is_empty());

        assert_eq!(parse_list_objects(""), S3ObjectListing::default());
    }

    #[test]
    fn decode_xml_entities_is_single_pass() {
        assert_eq!(decode_xml_entities("a&amp;b"), "a&b");
        assert_eq!(decode_xml_entities("&lt;&gt;&quot;&apos;"), "<>\"'");
        assert_eq!(decode_xml_entities("&amp;lt;"), "&lt;");
        assert_eq!(decode_xml_entities("plain & text"), "plain & text");
        assert_eq!(decode_xml_entities("&unknown;"), "&unknown;");
    }

    #[test]
    fn glob_match_supports_star_and_question() {
        assert!(glob_match("*.parquet", "data/a.parquet"));
        assert!(glob_match("data/*.parquet", "data/a.parquet"));
        assert!(glob_match("data/*.parquet", "data/sub/a.parquet"));
        assert!(!glob_match("*.parquet", "data/a.csv"));
        assert!(!glob_match("data/*.parquet", "other/a.parquet"));

        assert!(glob_match("file?.csv", "file1.csv"));
        assert!(!glob_match("file?.csv", "file10.csv"));

        assert!(glob_match("exact.txt", "exact.txt"));
        assert!(!glob_match("exact.txt", "exact.txt2"));

        assert!(glob_match("*", ""));
        assert!(glob_match("*", "anything/at/all"));
        assert!(glob_match("a*b*c", "axxbyyc"));
        assert!(!glob_match("a*b*c", "axxbyy"));
    }

    /// Live check of ListObjectsV2 against a real S3/MinIO endpoint. Requires
    /// `DUCKANYTHING_S3_*` variables plus `DUCKANYTHING_TEST_S3_BUCKET`.
    #[test]
    #[ignore]
    fn list_objects_live_minio_e2e() {
        let bucket = match std::env::var("DUCKANYTHING_TEST_S3_BUCKET") {
            Ok(b) if !b.trim().is_empty() => b,
            _ => return, // not configured — skip silently
        };
        let config = S3Config::from_env().unwrap();
        let prefix = std::env::var("DUCKANYTHING_TEST_S3_PREFIX").unwrap_or_default();
        let delim = std::env::var("DUCKANYTHING_TEST_S3_DELIM").unwrap_or_else(|_| "/".into());
        let listing = list_objects(&config, &bucket, &prefix, &delim, 10, 15).unwrap();
        println!(
            "list_objects({bucket}) → {} keys, {} prefixes\nkeys: {:#?}\nprefixes: {:#?}",
            listing.keys.len(),
            listing.prefixes.len(),
            listing.keys,
            listing.prefixes
        );
        assert!(
            !listing.keys.is_empty() || !listing.prefixes.is_empty(),
            "expected at least one entry under s3://{bucket}/"
        );
    }
}
