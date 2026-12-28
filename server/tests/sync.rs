//! Two-server account sync: a primary server owns users/شاهی/رتبه;
//! a secondary forwards to it. The same device must get the same
//! account and balance on both, and rating applied through the
//! secondary must land on the primary exactly once.

use hokm_server::repo::{
    InMemoryPresence, InMemoryRepo, RatingRepository, UserRepository, WalletRepository,
};
use hokm_server::sync::RemoteAccountRepo;
use hokm_server::{build_app, AppState, ServerConfig};
use serde_json::{json, Value};
use std::sync::Arc;

async fn spawn(state: Arc<AppState>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        axum::serve(
            listener,
            build_app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    format!("http://{addr}")
}

fn config() -> ServerConfig {
    ServerConfig {
        jwt_secret: "shared-test-secret".to_string(),
        ip_rate: (100_000.0, 100_000.0),
        ..Default::default()
    }
}

#[tokio::test]
async fn secondary_shares_account_wallet_and_rating_with_primary() {
    // Primary: owns account data, sync API open.
    let primary_repo = Arc::new(InMemoryRepo::new());
    let mut primary_config = config();
    primary_config.sync_secret = Some("sync-test-secret".to_string());
    let primary = AppState::with_account_repos(
        primary_config,
        primary_repo.clone(),
        primary_repo.clone(),
        primary_repo.clone(),
        Arc::new(InMemoryPresence::new()),
        primary_repo.clone(),
        primary_repo.clone(),
    );
    let primary_url = spawn(primary).await;

    // Secondary: gameplay local, account data forwarded.
    let local_repo = Arc::new(InMemoryRepo::new());
    let mut secondary_config = config();
    secondary_config.primary_server_url = Some(primary_url.clone());
    secondary_config.sync_secret = Some("sync-test-secret".to_string());
    let remote = Arc::new(RemoteAccountRepo::new(&primary_url, "sync-test-secret"));
    let secondary = AppState::with_account_repos(
        secondary_config,
        remote.clone(),
        local_repo.clone(),
        local_repo.clone(),
        Arc::new(InMemoryPresence::new()),
        remote.clone(),
        remote.clone(),
    );
    let secondary_url = spawn(secondary).await;

    let client = reqwest::Client::new();
    let login = |base: String| {
        let client = client.clone();
        async move {
            client
                .post(format!("{base}/auth/guest"))
                .json(&json!({ "display_name": "مهران", "device_id": "device-sync-test-1" }))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };

    // Same device on both servers = same account.
    let on_secondary = login(secondary_url.clone()).await;
    let on_primary = login(primary_url.clone()).await;
    assert_eq!(on_secondary["user_id"], on_primary["user_id"]);
    let user_id: uuid::Uuid = on_primary["user_id"].as_str().unwrap().parse().unwrap();

    // Wallet read on the secondary grants the starter once; the
    // primary sees the same balance, and vice versa after a debit
    // through the secondary.
    let wallet = |base: String, token: String| {
        let client = client.clone();
        async move {
            client
                .get(format!("{base}/wallet"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let token_secondary = on_secondary["token"].as_str().unwrap().to_string();
    let token_primary = on_primary["token"].as_str().unwrap().to_string();
    assert_eq!(wallet(secondary_url.clone(), token_secondary.clone()).await["balance_shahi"], 200);
    assert_eq!(wallet(primary_url.clone(), token_primary.clone()).await["balance_shahi"], 200);

    // Entry debit through the remote repo is idempotent and shared.
    assert_eq!(
        remote.debit(user_id, 50, "match_entry", Some("match_entry:room-1")).await.unwrap(),
        150
    );
    assert_eq!(
        remote.debit(user_id, 50, "match_entry", Some("match_entry:room-1")).await.unwrap(),
        150
    );
    assert_eq!(primary_repo.balance(user_id).await.unwrap(), 150);
    assert_eq!(wallet(primary_url.clone(), token_primary).await["balance_shahi"], 150);

    // Rating applied through the secondary lands once on the primary.
    let other = remote
        .get_or_create_device_user("device-sync-test-2", "حریف")
        .await
        .unwrap();
    let match_id = uuid::Uuid::new_v4();
    let players = json!([user_id.to_string(), other.id.to_string(), "bot", "bot"]);
    let changes = remote.apply_match_rating(match_id, &players, 0).await.unwrap();
    assert_eq!(changes.len(), 2);
    let replay = remote.apply_match_rating(match_id, &players, 0).await.unwrap();
    assert!(replay.is_empty());
    let rating = primary_repo.rating(user_id).await.unwrap();
    assert_eq!(rating.points, 1016);
    assert_eq!(rating.wins, 1);
    let board = remote.leaderboard(10).await.unwrap();
    assert_eq!(board.first().unwrap().user_id, user_id);

    // Wrong secret is refused; no secret configured = surface closed.
    let bad = RemoteAccountRepo::new(&primary_url, "wrong-secret");
    assert!(bad.balance(user_id).await.is_err());
    let closed = RemoteAccountRepo::new(&secondary_url, "sync-test-secret");
    assert!(closed.balance(user_id).await.is_err());
}

#[tokio::test]
async fn wheel_fallback_on_secondary_when_primary_down_then_reconciles() {
    use hokm_server::repo::MissionRepository;
    use hokm_server::sync::FallbackMissionRepo;
    // Primary up (for reconcile phase).
    let primary_repo = Arc::new(InMemoryRepo::new());
    let mut primary_config = config();
    primary_config.sync_secret = Some("sync-test-secret".into());
    let primary = AppState::with_account_repos(
        primary_config,
        primary_repo.clone(), primary_repo.clone(), primary_repo.clone(),
        Arc::new(InMemoryPresence::new()),
        primary_repo.clone(), primary_repo.clone(),
    );
    primary.enable_missions(primary_repo.clone());
    let primary_url = spawn(primary).await;

    let user = uuid::Uuid::new_v4();
    let record = hokm_server::wheel::WheelSpinRecord {
        user_id: user, day: "2026-12-28".into(), spin_index: 0,
        kind: "free".into(), segment: 0, reward_shahi: 0,
        reward_ashrafi: 50, reward_xp: 0, item_id: None,
        duration_hours: 0, expires_at: None,
        prize_kind: "ashrafi".into(), label_fa: "۵۰ اشرفی".into(),
        reference: "wheel:2026-12-28:req-1".into(), created_at: 1,
    };
    // Primary down: dead port. Spin records locally on secondary.
    let local = Arc::new(InMemoryRepo::new());
    let dead = Arc::new(RemoteAccountRepo::new("http://127.0.0.1:9", "sync-test-secret"));
    let fallback = FallbackMissionRepo::new(dead, local.clone());
    assert!(fallback.record_wheel_spin(&record).await.unwrap());
    assert_eq!(fallback.wheel_spins(user, "2026-12-28").await.unwrap().len(), 1);
    // Same reference again: no double spin.
    assert!(!fallback.record_wheel_spin(&record).await.unwrap());

    // Primary back: outage spin reconciles up exactly once.
    let live = Arc::new(RemoteAccountRepo::new(&primary_url, "sync-test-secret"));
    let fallback2 = FallbackMissionRepo::new(live, local.clone());
    let merged = fallback2.wheel_spins(user, "2026-12-28").await.unwrap();
    assert_eq!(merged.len(), 1);
    assert_eq!(primary_repo.wheel_spins(user, "2026-12-28").await.unwrap().len(), 1);
    let again = fallback2.wheel_spins(user, "2026-12-28").await.unwrap();
    assert_eq!(again.len(), 1);
}
