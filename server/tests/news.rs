//! News inbox (owner 2026-12-27): admin sends, users read.
use hokm_server::repo::{InMemoryPresence, InMemoryRepo};
use hokm_server::{build_app, AppState, ServerConfig};
use std::sync::Arc;

#[tokio::test]
async fn admin_news_reaches_public_news_and_delete_removes_it() {
    let repo = Arc::new(InMemoryRepo::new());
    let config = ServerConfig {
        admin_token: Some("test-token".into()),
        ..Default::default()
    };
    let state = AppState::new(
        config, repo.clone(), repo.clone(), repo.clone(),
        Arc::new(InMemoryPresence::new()),
    );
    state.enable_admin(repo);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        axum::serve(listener, build_app(state)
            .into_make_service_with_connect_info::<std::net::SocketAddr>())
            .await.unwrap();
    });
    let client = reqwest::Client::new();
    let base = format!("http://{addr}");
    // No token: cannot send.
    let denied = client.post(format!("{base}/admin/api/news"))
        .json(&serde_json::json!({"title":"x","body":"y"})).send().await.unwrap();
    assert_eq!(denied.status(), 401);
    // Empty news rejected.
    let empty = client.post(format!("{base}/admin/api/news"))
        .header("x-admin-token", "test-token")
        .json(&serde_json::json!({"title":" ","body":"y"})).send().await.unwrap();
    assert_eq!(empty.status(), 400);
    // Send, then public read sees it.
    let sent: serde_json::Value = client.post(format!("{base}/admin/api/news"))
        .header("x-admin-token", "test-token")
        .json(&serde_json::json!({"title":"خبر تازه","body":"بلک‌جک اومد"}))
        .send().await.unwrap().json().await.unwrap();
    let id = sent["news"]["id"].as_str().unwrap().to_string();
    let public: serde_json::Value = client.get(format!("{base}/news"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(public["news"][0]["title"], "خبر تازه");
    // Delete removes it for users too.
    let deleted = client.delete(format!("{base}/admin/api/news/{id}"))
        .header("x-admin-token", "test-token").send().await.unwrap();
    assert!(deleted.status().is_success());
    let public: serde_json::Value = client.get(format!("{base}/news"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(public["news"].as_array().unwrap().len(), 0);
}
