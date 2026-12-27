//! Advanced admin panel (owner 2026-12-27).
use hokm_server::repo::{InMemoryPresence, InMemoryRepo, UserRepository, WalletRepository};
use hokm_server::{build_app, AppState, ServerConfig};
use std::sync::Arc;

#[tokio::test]
async fn advanced_admin_endpoints_require_token_and_work() {
    let repo = Arc::new(InMemoryRepo::new());
    let user = repo.create_user("مهران").await.unwrap();
    repo.credit(user.id, 500, "starter", Some("starter")).await.unwrap();
    let config = ServerConfig { admin_token: Some("test-token".into()), ..Default::default() };
    let state = AppState::new(config, repo.clone(), repo.clone(), repo.clone(),
        Arc::new(InMemoryPresence::new()));
    state.enable_admin(repo);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        axum::serve(listener, build_app(state)
            .into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap();
    });
    let client = reqwest::Client::new();
    let base = format!("http://{addr}");
    for path in ["/admin/api/trends", "/admin/api/reports", "/admin/api/audit",
                 "/admin/api/live", "/admin/api/export/users.csv"] {
        let denied = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(denied.status(), 401, "{path} must require the admin token");
    }
    let auth = |r: reqwest::RequestBuilder| r.header("x-admin-token", "test-token");
    let trends: serde_json::Value = auth(client.get(format!("{base}/admin/api/trends?days=7")))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(trends["days"].as_array().unwrap().len(), 7);
    // User detail carries ledger.
    let detail: serde_json::Value = auth(client.get(format!("{base}/admin/api/users/{}", user.id)))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(detail["user"]["balance_shahi"], 500);
    assert_eq!(detail["ledger"][0]["reason"], "starter");
    // Shahi with note lands in the audit log.
    let granted = auth(client.post(format!("{base}/admin/api/users/{}/shahi", user.id)))
        .json(&serde_json::json!({"delta": 100, "note": "جایزه"})).send().await.unwrap();
    assert!(granted.status().is_success());
    // Scheduled news stays hidden until its time; expiring news shows now.
    auth(client.post(format!("{base}/admin/api/news")))
        .json(&serde_json::json!({"title":"بعدا","body":"x","publish_in_hours":5}))
        .send().await.unwrap();
    auth(client.post(format!("{base}/admin/api/news")))
        .json(&serde_json::json!({"title":"الان","body":"y","expires_in_days":1}))
        .send().await.unwrap();
    let public: serde_json::Value = client.get(format!("{base}/news"))
        .send().await.unwrap().json().await.unwrap();
    let titles: Vec<&str> = public["news"].as_array().unwrap().iter()
        .filter_map(|n| n["title"].as_str()).collect();
    assert_eq!(titles, vec!["الان"]);
    // Bulk grant + audit trail.
    let bulk: serde_json::Value = auth(client.post(format!("{base}/admin/api/bulk-shahi")))
        .json(&serde_json::json!({"delta": 50, "audience": "all", "note": "جشن"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(bulk["done"], 1);
    let audit: serde_json::Value = auth(client.get(format!("{base}/admin/api/audit")))
        .send().await.unwrap().json().await.unwrap();
    let actions: Vec<&str> = audit["audit"].as_array().unwrap().iter()
        .filter_map(|a| a["action"].as_str()).collect();
    assert!(actions.contains(&"shahi") && actions.contains(&"bulk_shahi")
        && actions.contains(&"news_send"));
    // CSV export has the user.
    let csv = auth(client.get(format!("{base}/admin/api/export/users.csv")))
        .send().await.unwrap().text().await.unwrap();
    assert!(csv.contains("مهران") && csv.starts_with("id,username"));
    // Timed ban with reason, then unban.
    auth(client.post(format!("{base}/admin/api/users/{}/ban", user.id)))
        .json(&serde_json::json!({"banned": true, "reason": "تست", "days": 1}))
        .send().await.unwrap();
    let detail: serde_json::Value = auth(client.get(format!("{base}/admin/api/users/{}", user.id)))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(detail["user"]["banned"], true);
    assert_eq!(detail["user"]["ban_reason"], "تست");
}
