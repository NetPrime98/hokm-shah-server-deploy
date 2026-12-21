//! Bug/crash log endpoints: POST /client-logs (unauthenticated,
//! capped, sanitized), GET /admin/api/logs (ADMIN_TOKEN or the
//! read-only LOG_READ_TOKEN guard),
//! server-side error rows, and the /health capability flag.

use hokm_server::repo::{InMemoryPresence, InMemoryRepo};
use hokm_server::{build_app, AppState, ServerConfig};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const ADMIN_TOKEN: &str = "test-admin-token";
const LOG_TOKEN: &str = "test-log-read-token";

async fn spawn_server(admin_enabled: bool) -> (String, Arc<AppState>) {
    spawn_server_with(admin_enabled, false).await
}

async fn spawn_server_with(admin_enabled: bool, log_token: bool) -> (String, Arc<AppState>) {
    let repo = Arc::new(InMemoryRepo::new());
    let config = ServerConfig {
        admin_token: Some(ADMIN_TOKEN.to_string()),
        log_read_token: log_token.then(|| LOG_TOKEN.to_string()),
        ..Default::default()
    };
    let state = AppState::new(
        config,
        repo.clone(),
        repo.clone(),
        repo.clone(),
        Arc::new(InMemoryPresence::new()),
    );
    if admin_enabled {
        state.enable_admin(repo);
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let app_state = state.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            build_app(app_state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (addr, state)
}

async fn http(addr: &str, request: &str) -> (u16, Value) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = String::new();
    stream.read_to_string(&mut buf).await.unwrap();
    let status: u16 = buf
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = buf.split("\r\n\r\n").nth(1).unwrap_or("");
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

async fn post_logs(addr: &str, body: &Value) -> (u16, Value) {
    let body = body.to_string();
    http(
        addr,
        &format!(
            "POST /client-logs HTTP/1.1\r\nhost: {addr}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
    .await
}

async fn get_admin_logs(addr: &str, query: &str, token: Option<&str>) -> (u16, Value) {
    let token_header = token
        .map(|t| format!("x-admin-token: {t}\r\n"))
        .unwrap_or_default();
    http(
        addr,
        &format!(
            "GET /admin/api/logs{query} HTTP/1.1\r\nhost: {addr}\r\n{token_header}connection: close\r\n\r\n"
        ),
    )
    .await
}

async fn get_path(addr: &str, path: &str, token: Option<&str>) -> (u16, Value) {
    let token_header = token
        .map(|t| format!("x-admin-token: {t}\r\n"))
        .unwrap_or_default();
    http(
        addr,
        &format!("GET {path} HTTP/1.1\r\nhost: {addr}\r\n{token_header}connection: close\r\n\r\n"),
    )
    .await
}

#[tokio::test]
async fn client_logs_ingest_sanitize_and_admin_read() {
    let (addr, _state) = spawn_server(true).await;

    // Health advertises the capability without breaking old fields.
    let (status, health) = http(
        &addr,
        &format!("GET /health HTTP/1.1\r\nhost: {addr}\r\nconnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["client_logs"], true);

    // Batch over the cap: only 20 accepted, source forced to
    // "client", secrets sanitized before storage.
    let entries: Vec<Value> = (0..25)
        .map(|i| {
            json!({
                "level": "crash",
                "category": "crash",
                "source": "server",
                "app_version": "0.2.44",
                "device_model": "Pixel 8",
                "android_version": "14",
                "message": format!("boom {i} for user{i}@example.com password=hunter2"),
                "stack": "at com.hokmshah.app.MainActivity.onCreate(MainActivity.kt:123)",
                "context": { "screen": "lobby", "auth_token": "sekret" }
            })
        })
        .collect();
    let (status, resp) = post_logs(&addr, &json!({ "logs": entries })).await;
    assert_eq!(status, 202, "{resp}");
    assert_eq!(resp["accepted"], 20);

    // Admin guard: no token / wrong token behave like other admin APIs.
    assert_eq!(get_admin_logs(&addr, "", None).await.0, 401);
    assert_eq!(get_admin_logs(&addr, "", Some("wrong")).await.0, 401);

    let (status, resp) = get_admin_logs(&addr, "?limit=100", Some(ADMIN_TOKEN)).await;
    assert_eq!(status, 200, "{resp}");
    let logs = resp["logs"].as_array().unwrap();
    assert_eq!(logs.len(), 20);
    assert_eq!(logs[0]["source"], "client");
    assert_eq!(logs[0]["category"], "crash");
    assert_eq!(logs[0]["app_version"], "0.2.44");
    let text = resp.to_string();
    assert!(!text.contains("example.com"), "email stored: {text}");
    assert!(!text.contains("hunter2"), "password stored: {text}");
    assert!(!text.contains("sekret"), "context token stored: {text}");
    assert!(text.contains("MainActivity.onCreate"), "stack kept: {text}");

    // limit / category / since filters.
    let (_, resp) = get_admin_logs(&addr, "?limit=3", Some(ADMIN_TOKEN)).await;
    assert_eq!(resp["logs"].as_array().unwrap().len(), 3);
    let (_, resp) = get_admin_logs(&addr, "?category=nope", Some(ADMIN_TOKEN)).await;
    assert_eq!(resp["logs"].as_array().unwrap().len(), 0);
    let future = hokm_server::repo::now_unix() + 3600;
    let (_, resp) = get_admin_logs(&addr, &format!("?since={future}"), Some(ADMIN_TOKEN)).await;
    assert_eq!(resp["logs"].as_array().unwrap().len(), 0);

    // Empty / malformed batches are rejected, not stored.
    assert_eq!(post_logs(&addr, &json!({ "logs": [] })).await.0, 400);
    assert_eq!(post_logs(&addr, &json!({ "nope": 1 })).await.0, 400);
    assert_eq!(
        post_logs(&addr, &json!({ "logs": [{ "level": "error" }] }))
            .await
            .0,
        400
    );
}

#[tokio::test]
async fn client_logs_body_cap_and_rate_limit() {
    let (addr, _state) = spawn_server(true).await;

    // Body over 256 KiB is refused by DefaultBodyLimit.
    let big = json!({ "logs": [{ "message": "x".repeat(300_000) }] });
    assert_eq!(post_logs(&addr, &big).await.0, 413);

    // Per-IP burst cap: 20 quick posts pass, the next is limited.
    for i in 0..20 {
        let (status, _) = post_logs(
            &addr,
            &json!({ "logs": [{ "message": format!("row {i}") }] }),
        )
        .await;
        assert_eq!(status, 202, "post {i}");
    }
    let (status, _) = post_logs(&addr, &json!({ "logs": [{ "message": "one too many" }] })).await;
    assert_eq!(status, 429);
}

#[tokio::test]
async fn server_errors_land_in_same_store_throttled() {
    let (addr, state) = spawn_server(true).await;
    state.log_server_error("match_persist", "failed to persist match record: db down");
    // Same category inside the throttle window: dropped.
    state.log_server_error("match_persist", "failed to persist match record: db down");
    state.log_server_error("ws_disconnect", "websocket read error: reset");

    // Inserts are spawned; poll briefly.
    let mut logs = Vec::new();
    for _ in 0..50 {
        let (_, resp) = get_admin_logs(&addr, "?limit=10", Some(ADMIN_TOKEN)).await;
        logs = resp["logs"].as_array().cloned().unwrap_or_default();
        if logs.len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(logs.len(), 2, "{logs:?}");
    assert!(logs.iter().all(|l| l["source"] == "server"));
    assert_eq!(
        logs.iter()
            .filter(|l| l["category"] == "match_persist")
            .count(),
        1,
        "throttled duplicate"
    );
}

#[tokio::test]
async fn admin_logs_hidden_when_admin_store_absent() {
    // Secondary-style server: ingest works, admin read is 404 even
    // with a token configured (same as the rest of /admin).
    let (addr, _state) = spawn_server(false).await;
    let (status, _) = post_logs(&addr, &json!({ "logs": [{ "message": "still accepted" }] })).await;
    assert_eq!(status, 202);
    assert_eq!(get_admin_logs(&addr, "", Some(ADMIN_TOKEN)).await.0, 404);
}

#[tokio::test]
async fn log_read_token_reads_logs_only() {
    let (addr, _state) = spawn_server_with(true, true).await;
    let (status, _) = post_logs(
        &addr,
        &json!({ "logs": [{ "level": "error", "category": "crash", "message": "boom" }] }),
    )
    .await;
    assert_eq!(status, 202);

    // The read-only token reads logs; a wrong token is rejected;
    // the full admin token still works.
    let mut logs = Vec::new();
    for _ in 0..50 {
        let (status, resp) = get_admin_logs(&addr, "?limit=10", Some(LOG_TOKEN)).await;
        assert_eq!(status, 200, "{resp}");
        logs = resp["logs"].as_array().cloned().unwrap_or_default();
        if !logs.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert_eq!(get_admin_logs(&addr, "", Some("wrong")).await.0, 401);
    assert_eq!(get_admin_logs(&addr, "", None).await.0, 401);
    assert_eq!(get_admin_logs(&addr, "", Some(ADMIN_TOKEN)).await.0, 200);

    // ...but it grants no other admin access.
    assert_eq!(get_path(&addr, "/admin/api/stats", Some(LOG_TOKEN)).await.0, 401);
    assert_eq!(get_path(&addr, "/admin/api/users", Some(LOG_TOKEN)).await.0, 401);
    assert_eq!(get_path(&addr, "/admin/api/stats", Some(ADMIN_TOKEN)).await.0, 200);
}

#[tokio::test]
async fn log_read_token_absent_keeps_current_behaviour() {
    // No LOG_READ_TOKEN: only ADMIN_TOKEN reads logs, as before.
    let (addr, _state) = spawn_server_with(true, false).await;
    assert_eq!(get_admin_logs(&addr, "", Some(LOG_TOKEN)).await.0, 401);
    assert_eq!(get_admin_logs(&addr, "", Some(ADMIN_TOKEN)).await.0, 200);
    assert_eq!(get_admin_logs(&addr, "", None).await.0, 401);
}
