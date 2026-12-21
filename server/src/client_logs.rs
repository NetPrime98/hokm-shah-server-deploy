//! Bug/crash log store (owner 2026-12-21): the app POSTs batches of
//! client errors to `/client-logs` (no login needed, so a crash
//! before sign-in still arrives), the server records its own
//! important errors/panics in the same store with `source=server`,
//! and the owner reads everything back through
//! `GET /admin/api/logs` (ADMIN_TOKEN, same guard as the panel).
//!
//! Privacy rules, enforced here on the server no matter what the
//! client sends: no raw IP, no email/token/password/phone patterns
//! (sanitized before storage), no chat/کری text, no hand cards.
//! Retention is 30 days with a hard row cap; pruning runs on every
//! insert and read, plus hourly from `main`.

use crate::repo::{now_unix, RepoResult};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Mutex;
use uuid::Uuid;

/// Max entries accepted from one POST /client-logs batch.
pub const MAX_BATCH: usize = 20;
/// Max request body for POST /client-logs (DefaultBodyLimit).
pub const MAX_BODY_BYTES: usize = 256 * 1024;
pub const MAX_MESSAGE_CHARS: usize = 2_000;
pub const MAX_STACK_CHARS: usize = 8_000;
pub const MAX_CONTEXT_BYTES: usize = 4_096;
/// Hard row cap for the whole log table / in-memory store.
pub const MAX_ROWS: usize = 5_000;
/// Retention window: 30 days.
pub const RETENTION_SECS: i64 = 30 * 24 * 3600;
/// Max rows one admin read may return.
pub const MAX_LIST_LIMIT: i64 = 500;

/// One stored log row (client or server).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogRecord {
    pub id: Uuid,
    /// Server-side unix seconds (client clocks are not trusted).
    pub created_at: i64,
    /// "client" or "server".
    pub source: String,
    /// debug | info | warn | error | fatal | crash
    pub level: String,
    /// Short machine tag, e.g. "crash", "network", "ws_disconnect".
    pub category: String,
    pub app_version: Option<String>,
    pub device_model: Option<String>,
    pub android_version: Option<String>,
    pub message: String,
    pub stack: Option<String>,
    pub context: Option<serde_json::Value>,
}

/// One entry as sent by the app. Everything optional except a
/// non-empty message; unknown fields are ignored, `source` sent by
/// a client is always overwritten with "client".
#[derive(Debug, Clone, Default, Deserialize)]
pub struct IncomingLog {
    pub level: Option<String>,
    pub category: Option<String>,
    pub app_version: Option<String>,
    pub device_model: Option<String>,
    pub android_version: Option<String>,
    pub message: Option<String>,
    pub stack: Option<String>,
    pub context: Option<serde_json::Value>,
}

impl IncomingLog {
    /// Validates + sanitizes into a storable record. `None` when
    /// the entry carries no usable message.
    pub fn into_record(self, source: &str, now: i64) -> Option<LogRecord> {
        let message = sanitize_text(self.message.as_deref().unwrap_or(""), MAX_MESSAGE_CHARS);
        if message.trim().is_empty() {
            return None;
        }
        Some(LogRecord {
            id: Uuid::new_v4(),
            created_at: now,
            source: source.to_string(),
            level: normalize_level(self.level.as_deref()),
            category: normalize_category(self.category.as_deref()),
            app_version: sanitize_short(self.app_version.as_deref(), 64),
            device_model: sanitize_short(self.device_model.as_deref(), 128),
            android_version: sanitize_short(self.android_version.as_deref(), 32),
            message,
            stack: self
                .stack
                .as_deref()
                .map(|s| sanitize_text(s, MAX_STACK_CHARS))
                .filter(|s| !s.trim().is_empty()),
            context: self.context.map(sanitize_context),
        })
    }
}

/// A server-side error row (source=server, already sanitized).
pub fn server_record(category: &str, level: &str, message: &str) -> LogRecord {
    LogRecord {
        id: Uuid::new_v4(),
        created_at: now_unix(),
        source: "server".to_string(),
        level: normalize_level(Some(level)),
        category: normalize_category(Some(category)),
        app_version: None,
        device_model: None,
        android_version: None,
        message: sanitize_text(message, MAX_MESSAGE_CHARS),
        stack: None,
        context: None,
    }
}

fn normalize_level(raw: Option<&str>) -> String {
    match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "debug" | "info" | "warn" | "warning" | "error" | "fatal" | "crash" => {
            let l = raw.unwrap().trim().to_ascii_lowercase();
            if l == "warning" {
                "warn".to_string()
            } else {
                l
            }
        }
        _ => "error".to_string(),
    }
}

fn normalize_category(raw: Option<&str>) -> String {
    let cleaned: String = raw
        .unwrap_or("")
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "general".to_string()
    } else {
        cleaned.to_ascii_lowercase()
    }
}

fn sanitize_short(raw: Option<&str>, max_chars: usize) -> Option<String> {
    let s = sanitize_text(raw?, max_chars);
    let s = s.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

// ---- Sanitization -------------------------------------------------
// Manual scanners (no regex dependency). Order matters: emails and
// key=value secrets first, then opaque tokens, then digit runs
// (phone/card/IP shaped). Stack traces survive: class names contain
// dots, line numbers are short.

const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "token",
    "secret",
    "authorization",
    "api_key",
    "apikey",
    "api-key",
    "cookie",
    "otp",
    "رمز",
    "توکن",
];

fn is_digit(c: char) -> bool {
    c.is_ascii_digit() || ('۰'..='۹').contains(&c) || ('٠'..='٩').contains(&c)
}

/// Redacts personal/secret patterns and truncates to `max_chars`.
pub fn sanitize_text(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    let s = redact_emails(&cleaned);
    let s = redact_key_values(&s);
    let s = redact_opaque_tokens(&s);
    let s = redact_digit_runs(&s);
    s.chars().take(max_chars).collect()
}

fn redact_emails(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '@' {
            // Expand left over the local part already emitted.
            let local: String = out
                .chars()
                .rev()
                .take_while(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '%'))
                .collect();
            // Expand right over the domain.
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_alphanumeric() || matches!(chars[j], '.' | '-')) {
                j += 1;
            }
            let domain: String = chars[i + 1..j].iter().collect();
            if !local.is_empty() && domain.contains('.') && !domain.starts_with('.') {
                for _ in 0..local.chars().count() {
                    out.pop();
                }
                out.push_str("[redacted-email]");
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn redact_key_values(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    let mut rest_lower = lower.as_str();
    loop {
        // Earliest sensitive keyword (or "bearer") in the remainder.
        let mut best: Option<(usize, usize)> = None; // (byte idx, keyword len)
        for key in SENSITIVE_KEYS.iter().chain(["bearer"].iter()) {
            if let Some(idx) = rest_lower.find(key) {
                if best.map(|(b, _)| idx < b).unwrap_or(true) {
                    best = Some((idx, key.len()));
                }
            }
        }
        let Some((idx, key_len)) = best else {
            out.push_str(rest);
            break;
        };
        let after_key = idx + key_len;
        // Skip separators: spaces, '=', ':', quotes.
        let tail = &rest[after_key..];
        let sep_len = tail
            .chars()
            .take_while(|c| matches!(c, ' ' | '\t' | '=' | ':' | '"' | '\''))
            .map(|c| c.len_utf8())
            .sum::<usize>();
        let value_start = after_key + sep_len;
        let value = &rest[value_start..];
        let value_len = value
            .chars()
            .take_while(|c| !matches!(c, ' ' | '\t' | '\n' | ',' | ';' | '"' | '\'' | '}' | ']'))
            .map(|c| c.len_utf8())
            .sum::<usize>();
        if value_len == 0 {
            // Keyword with no value: emit through it and continue.
            out.push_str(&rest[..after_key]);
            rest = &rest[after_key..];
            rest_lower = &rest_lower[after_key..];
            continue;
        }
        out.push_str(&rest[..value_start]);
        out.push_str("[redacted]");
        rest = &rest[value_start + value_len..];
        rest_lower = &rest_lower[value_start + value_len..];
    }
    out
}

fn redact_opaque_tokens(s: &str) -> String {
    // Runs of token characters; redact JWTs, long hex, and long
    // mixed alphanumeric blobs (device ids, session tokens).
    let mut out = String::with_capacity(s.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.is_empty() {
            return;
        }
        let is_jwt = run.starts_with("eyJ") && run.matches('.').count() >= 2;
        let is_hex = run.len() >= 32 && run.chars().all(|c| c.is_ascii_hexdigit());
        let is_blob = run.len() >= 40
            && !run.contains('.')
            && run.chars().any(|c| c.is_ascii_digit())
            && run.chars().any(|c| c.is_ascii_alphabetic());
        if is_jwt || is_hex || is_blob {
            out.push_str("[redacted-token]");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '/' | '=') {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

fn redact_digit_runs(s: &str) -> String {
    // Digit runs possibly joined by space/'-'/'.' (phone, card, IP).
    // Redact when total digits >= 7, or IPv4-shaped (3+ dots).
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        let starts = is_digit(chars[i])
            || (chars[i] == '+' && chars.get(i + 1).map(|c| is_digit(*c)).unwrap_or(false));
        if !starts {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let mut j = i;
        let mut digits = 0usize;
        let mut dots = 0usize;
        while j < chars.len() {
            let c = chars[j];
            if is_digit(c) {
                digits += 1;
                j += 1;
            } else if matches!(c, ' ' | '-' | '.')
                && chars.get(j + 1).map(|n| is_digit(*n)).unwrap_or(false)
                && j > i
                && is_digit(chars[j - 1])
            {
                if c == '.' {
                    dots += 1;
                }
                j += 1;
            } else if c == '+' && j == i {
                j += 1;
            } else {
                break;
            }
        }
        if digits >= 7 || dots >= 3 {
            out.push_str("[redacted-number]");
        } else {
            out.extend(&chars[i..j]);
        }
        i = j;
    }
    out
}

/// Sanitizes a client-supplied context object: sensitive keys are
/// dropped, strings sanitized/truncated, depth/width capped, and
/// the whole thing replaced when it serializes over the byte cap.
pub fn sanitize_context(value: serde_json::Value) -> serde_json::Value {
    fn walk(v: serde_json::Value, depth: usize) -> serde_json::Value {
        if depth > 4 {
            return serde_json::Value::Null;
        }
        match v {
            serde_json::Value::Object(map) => {
                let mut out = serde_json::Map::new();
                for (k, val) in map.into_iter().take(32) {
                    let key = k.chars().take(64).collect::<String>();
                    let lk = key.to_lowercase();
                    if SENSITIVE_KEYS.iter().any(|s| lk.contains(s))
                        || [
                            "email", "phone", "device", "username", "chat", "kri", "کری", "hand",
                            "cards",
                        ]
                        .iter()
                        .any(|s| lk.contains(s))
                    {
                        continue;
                    }
                    out.insert(key, walk(val, depth + 1));
                }
                serde_json::Value::Object(out)
            }
            serde_json::Value::Array(items) => serde_json::Value::Array(
                items
                    .into_iter()
                    .take(32)
                    .map(|v| walk(v, depth + 1))
                    .collect(),
            ),
            serde_json::Value::String(s) => serde_json::Value::String(sanitize_text(&s, 500)),
            serde_json::Value::Number(n) => {
                // Long integers are phone/id shaped, not diagnostics.
                if n.as_i64().map(|v| v.abs() >= 10_000_000).unwrap_or(false)
                    || n.as_u64().map(|v| v >= 10_000_000).unwrap_or(false)
                {
                    serde_json::Value::String("[redacted-number]".to_string())
                } else {
                    serde_json::Value::Number(n)
                }
            }
            other => other,
        }
    }
    let cleaned = walk(value, 0);
    if serde_json::to_string(&cleaned)
        .map(|s| s.len())
        .unwrap_or(usize::MAX)
        > MAX_CONTEXT_BYTES
    {
        serde_json::json!({ "truncated": true })
    } else {
        cleaned
    }
}

/// Rate-limit key for an IP: hashed, so the raw address is never
/// stored anywhere (the limiter map holds only this digest).
pub fn hashed_ip_key(ip: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    "client-logs".hash(&mut hasher);
    ip.hash(&mut hasher);
    format!("logip:{:016x}", hasher.finish())
}

// ---- Storage ------------------------------------------------------

#[async_trait]
pub trait LogRepository: Send + Sync {
    /// Inserts rows, then prunes past retention and the row cap.
    /// Returns how many of the given rows were stored.
    async fn insert_logs(&self, logs: Vec<LogRecord>) -> RepoResult<usize>;
    /// Newest first. `limit` is clamped to 1..=MAX_LIST_LIMIT.
    async fn list_logs(
        &self,
        limit: i64,
        since: Option<i64>,
        category: Option<&str>,
    ) -> RepoResult<Vec<LogRecord>>;
    /// Retention + cap cleanup with no insert (hourly from main).
    async fn prune_logs(&self) -> RepoResult<()> {
        self.insert_logs(Vec::new()).await.map(|_| ())
    }
}

/// In-memory store (dev/tests, and servers without DATABASE_URL):
/// same retention and cap as Postgres.
pub struct InMemoryLogStore {
    rows: Mutex<VecDeque<LogRecord>>,
    max_rows: usize,
    retention_secs: i64,
}

impl Default for InMemoryLogStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryLogStore {
    pub fn new() -> Self {
        Self::with_limits(MAX_ROWS, RETENTION_SECS)
    }

    pub fn with_limits(max_rows: usize, retention_secs: i64) -> Self {
        Self {
            rows: Mutex::new(VecDeque::new()),
            max_rows: max_rows.max(1),
            retention_secs,
        }
    }

    fn prune(&self, rows: &mut VecDeque<LogRecord>) {
        let cutoff = now_unix() - self.retention_secs;
        rows.retain(|r| r.created_at >= cutoff);
        while rows.len() > self.max_rows {
            rows.pop_front();
        }
    }
}

#[async_trait]
impl LogRepository for InMemoryLogStore {
    async fn insert_logs(&self, logs: Vec<LogRecord>) -> RepoResult<usize> {
        let mut rows = self.rows.lock().expect("log store lock");
        let inserted: std::collections::HashSet<Uuid> = logs.iter().map(|l| l.id).collect();
        for log in logs {
            // Idempotent on id: a secondary retrying a forwarded
            // batch must not duplicate rows.
            if !rows.iter().any(|r| r.id == log.id) {
                rows.push_back(log);
            }
        }
        self.prune(&mut rows);
        Ok(rows.iter().filter(|r| inserted.contains(&r.id)).count())
    }

    async fn list_logs(
        &self,
        limit: i64,
        since: Option<i64>,
        category: Option<&str>,
    ) -> RepoResult<Vec<LogRecord>> {
        let mut rows = self.rows.lock().expect("log store lock");
        self.prune(&mut rows);
        let limit = limit.clamp(1, MAX_LIST_LIMIT) as usize;
        Ok(rows
            .iter()
            .rev()
            .filter(|r| since.map(|s| r.created_at >= s).unwrap_or(true))
            .filter(|r| category.map(|c| r.category == c).unwrap_or(true))
            .take(limit)
            .cloned()
            .collect())
    }
}

/// Installs a panic hook that records panics as `source=server`
/// rows through `sink`, then chains to the previous hook so stderr
/// output is unchanged. The sink must not panic and must not block
/// (AppState's sink spawns the insert).
pub fn install_panic_hook<F>(sink: F)
where
    F: Fn(LogRecord) + Send + Sync + 'static,
{
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic (non-string payload)".to_string());
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "unknown location".to_string());
        let mut record =
            server_record("panic", "fatal", &format!("panic at {location}: {payload}"));
        record.stack = Some(sanitize_text(
            &format!("{location}\n{}", std::backtrace::Backtrace::force_capture()),
            MAX_STACK_CHARS,
        ));
        sink(record);
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_redacts_email_token_password_phone_ip() {
        let s = sanitize_text(
            "login failed for mehran.test+1@example.com password=hunter2 \
             token: abc.def.ghi Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signature \
             phone 0912 345 6789 ip 185.10.20.30 code 123456",
            MAX_MESSAGE_CHARS,
        );
        assert!(!s.contains("example.com"), "{s}");
        assert!(!s.contains("hunter2"), "{s}");
        assert!(!s.contains("abc.def.ghi"), "{s}");
        assert!(!s.contains("eyJ"), "{s}");
        assert!(!s.contains("0912"), "{s}");
        assert!(!s.contains("185.10"), "{s}");
        assert!(s.contains("login failed"), "{s}");
        // Short numbers (error codes, line numbers) survive.
        assert!(s.contains("123456"), "{s}");
    }

    #[test]
    fn sanitize_keeps_stack_trace_readable_and_truncates() {
        let stack = "java.lang.IllegalStateException: boom\n\
            at com.hokmshah.app.MainActivity.onCreate(MainActivity.kt:123)\n\
            at android.app.Activity.performCreate(Activity.java:8000)";
        let s = sanitize_text(stack, MAX_STACK_CHARS);
        assert!(s.contains("MainActivity.onCreate"), "{s}");
        assert!(s.contains(":123"), "{s}");
        let long = "x".repeat(10_000);
        assert_eq!(sanitize_text(&long, 100).chars().count(), 100);
    }

    #[test]
    fn sanitize_context_drops_sensitive_keys_and_caps_size() {
        let ctx = sanitize_context(serde_json::json!({
            "screen": "lobby",
            "email": "a@b.com",
            "auth_token": "sekret",
            "chat_text": "سلام",
            "hand_cards": [1, 2],
            "retries": 3,
            "phone_number": 9123456789_i64,
            "nested": { "password": "x", "room": "ABC234" }
        }));
        let text = ctx.to_string();
        assert!(!text.contains("a@b.com"), "{text}");
        assert!(!text.contains("sekret"), "{text}");
        assert!(!text.contains("سلام"), "{text}");
        assert_eq!(ctx["screen"], "lobby");
        assert_eq!(ctx["retries"], 3);
        assert_eq!(ctx["nested"]["room"], "ABC234");
        let big = sanitize_context(serde_json::json!({ "blob": "y".repeat(20_000) }));
        assert!(big.to_string().len() <= MAX_CONTEXT_BYTES, "{big}");
    }

    #[test]
    fn incoming_log_normalizes_and_forces_source() {
        let rec = IncomingLog {
            level: Some("WARNING".into()),
            category: Some("Net Work!".into()),
            message: Some("  boom  ".into()),
            ..Default::default()
        }
        .into_record("client", 100)
        .unwrap();
        assert_eq!(rec.source, "client");
        assert_eq!(rec.level, "warn");
        assert_eq!(rec.category, "network");
        assert!(IncomingLog::default().into_record("client", 100).is_none());
    }

    #[tokio::test]
    async fn in_memory_store_caps_rows_and_prunes_retention() {
        let store = InMemoryLogStore::with_limits(5, RETENTION_SECS);
        let now = now_unix();
        let mut batch: Vec<LogRecord> = (0..8)
            .map(|i| {
                let mut r = server_record("test", "error", &format!("row {i}"));
                r.created_at = now;
                r
            })
            .collect();
        // One ancient row must be pruned by retention on insert.
        let mut old = server_record("test", "error", "ancient");
        old.created_at = now - RETENTION_SECS - 60;
        batch.push(old);
        store.insert_logs(batch).await.unwrap();
        let rows = store.list_logs(100, None, None).await.unwrap();
        assert_eq!(rows.len(), 5, "row cap");
        assert_eq!(rows[0].message, "row 7", "newest first");
        assert!(rows.iter().all(|r| r.message != "ancient"), "retention");
        // since + category filters.
        assert!(store
            .list_logs(10, Some(now + 60), None)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            store.list_logs(10, None, Some("test")).await.unwrap().len(),
            5
        );
        assert!(store
            .list_logs(10, None, Some("nope"))
            .await
            .unwrap()
            .is_empty());
    }

    #[test]
    fn hashed_ip_key_hides_raw_ip() {
        let key = hashed_ip_key("185.10.20.30");
        assert!(!key.contains("185"));
        assert_eq!(key, hashed_ip_key("185.10.20.30"));
        assert_ne!(key, hashed_ip_key("185.10.20.31"));
    }
}
