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
    primary.enable_admin(primary_repo.clone());
    primary.enable_missions(primary_repo.clone());
    primary.enable_sync_store(primary_repo.clone());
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
    primary.enable_admin(primary_repo.clone());
    primary.enable_sync_store(primary_repo.clone());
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
    let dead = Arc::new(RemoteAccountRepo::with_timeout("http://127.0.0.1:9", "sync-test-secret", std::time::Duration::from_millis(300)));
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

// ---- Phase 2+3: outage fallback + reconcile exactly once ----

use hokm_server::repo::{AdminRepository, MissionRepository};
use hokm_server::sync::FallbackAccountRepo;
use hokm_server::sync_store::SyncRepository;

fn primary_state(repo: &Arc<InMemoryRepo>) -> Arc<AppState> {
    let mut cfg = config();
    cfg.sync_secret = Some("sync-test-secret".to_string());
    let state = AppState::with_account_repos(
        cfg,
        repo.clone(), repo.clone(), repo.clone(),
        Arc::new(InMemoryPresence::new()),
        repo.clone(), repo.clone(),
    );
    state.enable_admin(repo.clone());
    state.enable_missions(repo.clone());
    state.enable_sync_store(repo.clone());
    state
}

#[tokio::test]
async fn outage_wallet_purchase_rating_account_news_then_reconcile_once() {
    let primary_repo = Arc::new(InMemoryRepo::new());
    let primary_url = spawn(primary_state(&primary_repo)).await;

    // Existing account on the primary with starter شاهی + news.
    let user = primary_repo
        .get_or_create_device_user("device-outage-1", "مهران")
        .await
        .unwrap();
    primary_repo.set_username(user.id, "mehran", 101).await.unwrap();
    primary_repo.credit(user.id, 200, "starter", Some("starter")).await.unwrap();
    let old_news = primary_repo
        .create_news("خبر قدیمی", "متن", None, None)
        .await
        .unwrap();

    // Secondary mirrors while the primary is up.
    let local = Arc::new(InMemoryRepo::new());
    let live = Arc::new(RemoteAccountRepo::new(&primary_url, "sync-test-secret"));
    let fallback = FallbackAccountRepo::new(live.clone(), local.clone());
    assert_eq!(fallback.balance(user.id).await.unwrap(), 200);
    assert!(!fallback.catalog().await.unwrap().is_empty());
    assert_eq!(fallback.list_news(10).await.unwrap().len(), 1);
    assert!(fallback.admin_stats(1_800_000_000).await.unwrap().total_users >= 1);

    // Primary down: everything keeps working on the mirror.
    let dead = Arc::new(RemoteAccountRepo::with_timeout("http://127.0.0.1:9", "sync-test-secret", std::time::Duration::from_millis(300)));
    let outage = FallbackAccountRepo::new(dead, local.clone());
    assert_eq!(outage.debit(user.id, 50, "match_entry", Some("match_entry:r1")).await.unwrap(), 150);
    // Mission claim credit in the outage (claim_reference).
    assert_eq!(
        outage.credit(user.id, 30, "daily_mission", Some("mission:2026-12-28:play3"))
            .await
            .unwrap(),
        180
    );
    // Same claim again: no double credit.
    assert_eq!(
        outage.credit(user.id, 30, "daily_mission", Some("mission:2026-12-28:play3"))
            .await
            .unwrap(),
        180
    );
    // Shop purchase against the mirrored balance/catalog.
    let (balance, owned) = outage.purchase_item(user.id, "frame_jeweled", 100).await.unwrap();
    assert_eq!((balance, owned), (80, false));
    assert!(outage.inventory(user.id).await.unwrap().contains(&"frame_jeweled".to_string()));
    // Fail-closed: cannot spend more than the mirror holds.
    assert!(outage.debit(user.id, 1000, "match_entry", Some("match_entry:r2")).await.is_err());
    assert_eq!(outage.balance(user.id).await.unwrap(), 80);
    // XP + rating + temp grant + ticket in the outage.
    assert_eq!(outage.add_xp(user.id, 30, "wheel:d:req-xp").await.unwrap(), 30);
    let match_id = uuid::Uuid::new_v4();
    let players = json!([user.id.to_string(), "bot", "bot", "bot"]);
    let changes = outage.apply_match_rating(match_id, &players, 0).await.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(outage.rating(user.id).await.unwrap().wins, 1);
    assert_eq!(outage.leaderboard(10).await.unwrap().first().unwrap().user_id, user.id);
    outage.grant_temp_item(user.id, "frame_gold", 4_000_000_000, "wheel:d:req-temp").await.unwrap();
    outage.grant_entry_ticket(user.id, "wheel:d:req-ticket").await.unwrap();
    assert!(outage.consume_entry_ticket(user.id, "match_entry:r3").await.unwrap());
    // News create + delete in the outage.
    let outage_news = outage.create_news("خبر قطعی", "ایران کار می‌کند", None, None).await.unwrap();
    assert!(outage.delete_news(old_news.id).await.unwrap());
    assert_eq!(outage.list_news(10).await.unwrap().len(), 1);
    // New account in the outage, username chosen locally.
    let new_user = outage
        .get_or_create_device_user("device-outage-new", "تازه")
        .await
        .unwrap();
    outage.set_username(new_user.id, "newuser", 102).await.unwrap();
    outage.credit(new_user.id, 200, "starter", Some("starter")).await.unwrap();
    // Meanwhile the same username registers on the primary.
    let rival = primary_repo.create_user("رقیب").await.unwrap();
    primary_repo.set_username(rival.id, "newuser", 103).await.unwrap();

    // Primary back: reconcile pushes everything exactly once.
    let report = fallback.reconcile().await.unwrap();
    assert_eq!(report.remaining_outbox, 0, "errors: {:?}", report.errors);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(primary_repo.balance(user.id).await.unwrap(), 80);
    let ledger = primary_repo.ledger(user.id).await.unwrap();
    assert_eq!(ledger.iter().filter(|e| e.reason == "shop_purchase").count(), 1);
    assert_eq!(ledger.iter().filter(|e| e.reason == "daily_mission").count(), 1);
    assert_eq!(ledger.iter().filter(|e| e.reason == "match_entry").count(), 1);
    assert!(primary_repo.inventory(user.id).await.unwrap().contains(&"frame_jeweled".to_string()));
    assert!(primary_repo.inventory(user.id).await.unwrap().contains(&"frame_gold".to_string()));
    assert_eq!(primary_repo.entry_ticket_count(user.id).await.unwrap(), 0);
    let rating = primary_repo.rating(user.id).await.unwrap();
    assert_eq!(rating.wins, 1);
    assert!(rating.xp() >= 60, "xp {}", rating.xp());
    let news = primary_repo.admin_list_news(10).await.unwrap();
    assert_eq!(news.len(), 1);
    assert_eq!(news[0].id, outage_news.id);
    // Outage account imported with the same UUID, username suffixed.
    let imported = primary_repo.get_user(new_user.id).await.unwrap().unwrap();
    assert_eq!(imported.username.as_deref(), Some("newuser2"));
    assert_eq!(primary_repo.balance(new_user.id).await.unwrap(), 200);
    let local_new = local.get_user(new_user.id).await.unwrap().unwrap();
    assert_eq!(local_new.username.as_deref(), Some("newuser2"));

    // Reconcile again: still exactly once, balances unchanged.
    let ledger_len = primary_repo.ledger(user.id).await.unwrap().len();
    fallback.reconcile().await.unwrap();
    assert_eq!(primary_repo.balance(user.id).await.unwrap(), 80);
    assert_eq!(primary_repo.ledger(user.id).await.unwrap().len(), ledger_len);
    assert_eq!(local.balance(user.id).await.unwrap(), 80);
}

#[tokio::test]
async fn mission_claim_in_outage_via_http_then_reconciles_once() {
    use hokm_server::sync::FallbackMissionRepo;
    let primary_repo = Arc::new(InMemoryRepo::new());
    let primary_url = spawn(primary_state(&primary_repo)).await;

    // Secondary with a dead primary: login, missions and claim
    // must all work on the local mirror.
    let local = Arc::new(InMemoryRepo::new());
    let dead = Arc::new(RemoteAccountRepo::with_timeout("http://127.0.0.1:9", "sync-test-secret", std::time::Duration::from_millis(300)));
    let outage = Arc::new(FallbackAccountRepo::new(dead.clone(), local.clone()));
    let mut cfg = config();
    cfg.primary_server_url = Some("http://127.0.0.1:9".to_string());
    cfg.sync_secret = Some("sync-test-secret".to_string());
    let secondary = AppState::with_account_repos(
        cfg,
        outage.clone(), local.clone(), local.clone(),
        Arc::new(InMemoryPresence::new()),
        outage.clone(), outage.clone(),
    );
    secondary.enable_admin(outage.clone());
    let outage_missions = Arc::new(FallbackMissionRepo::new(dead, local.clone()));
    secondary.enable_missions(outage_missions.clone());
    secondary.enable_sync_store(local.clone());
    let secondary_url = spawn(secondary).await;

    let client = reqwest::Client::new();
    let guest: Value = client
        .post(format!("{secondary_url}/auth/guest"))
        .json(&json!({ "display_name": "مهران", "device_id": "device-mission-outage" }))
        .send().await.unwrap().json().await.unwrap();
    let token = guest["token"].as_str().unwrap().to_string();
    let user_id: uuid::Uuid = guest["user_id"].as_str().unwrap().parse().unwrap();
    // Wallet read grants the starter on the mirror.
    let wallet: Value = client
        .get(format!("{secondary_url}/wallet"))
        .bearer_auth(&token)
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(wallet["balance_shahi"], 200);

    let list: Value = client
        .get(format!("{secondary_url}/missions"))
        .bearer_auth(&token)
        .send().await.unwrap().json().await.unwrap();
    let day = list["day"].as_str().unwrap().to_string();
    let play = list["missions"].as_array().unwrap().iter()
        .find(|m| m["id"].as_str().unwrap().starts_with("play"))
        .unwrap().clone();
    let play_id = play["id"].as_str().unwrap().to_string();
    let target = play["target"].as_i64().unwrap();
    let reward = play["reward_shahi"].as_i64().unwrap();
    for _ in 0..target {
        outage_missions.record_match_missions(
            uuid::Uuid::new_v4(), "hokm",
            &json!([user_id.to_string(), "bot", "bot", "bot"]), 0, &day,
        ).await.unwrap();
    }
    let claim: Value = client
        .post(format!("{secondary_url}/missions/claim"))
        .bearer_auth(&token)
        .json(&json!({ "id": play_id }))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(claim["claimed"], true, "{claim}");
    assert_eq!(claim["balance_shahi"], 200 + reward);
    let again: Value = client
        .post(format!("{secondary_url}/missions/claim"))
        .bearer_auth(&token)
        .json(&json!({ "id": play_id }))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(again["already_claimed"], true);

    // Primary back: account + claim + progress land once.
    let live = Arc::new(RemoteAccountRepo::new(&primary_url, "sync-test-secret"));
    let fallback = FallbackAccountRepo::new(live, local.clone());
    let report = fallback.reconcile().await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(primary_repo.balance(user_id).await.unwrap(), 200 + reward);
    let ledger = primary_repo.ledger(user_id).await.unwrap();
    assert_eq!(ledger.iter().filter(|e| e.reason == "daily_mission").count(), 1);
    fallback.reconcile().await.unwrap();
    assert_eq!(primary_repo.balance(user_id).await.unwrap(), 200 + reward);
    assert_eq!(
        primary_repo.mission_counters(user_id, std::slice::from_ref(&day)).await.unwrap().played,
        target
    );
}

#[tokio::test]
async fn shared_chat_relays_both_ways_with_uuid_dedup_and_outage_queue() {
    use hokm_server::sync_store::ChatSyncMessage;
    let primary_repo = Arc::new(InMemoryRepo::new());
    let primary = primary_state(&primary_repo);
    let primary_url = spawn(primary.clone()).await;

    let local = Arc::new(InMemoryRepo::new());
    let live = Arc::new(RemoteAccountRepo::new(&primary_url, "sync-test-secret"));
    let fallback = Arc::new(FallbackAccountRepo::new(live.clone(), local.clone()));
    let mut cfg = config();
    cfg.primary_server_url = Some(primary_url.clone());
    cfg.sync_secret = Some("sync-test-secret".to_string());
    let secondary = AppState::with_account_repos(
        cfg,
        fallback.clone(), local.clone(), local.clone(),
        Arc::new(InMemoryPresence::new()),
        fallback.clone(), fallback.clone(),
    );
    secondary.enable_admin(fallback.clone());
    secondary.enable_sync_store(local.clone());
    secondary.enable_chat_relay(live.clone());

    let user_id = uuid::Uuid::new_v4();
    let msg = ChatSyncMessage {
        uuid: uuid::Uuid::new_v4(),
        user_id,
        display_name: "مهران".to_string(),
        text: "سلام از ایران".to_string(),
        created_at: 1_800_000_000,
    };
    secondary.record_chat_message(&msg, true).await;
    secondary.sync_chat_once().await;
    let on_primary = primary_repo.list_chat_messages(10).await.unwrap();
    assert_eq!(on_primary.iter().filter(|m| m.uuid == msg.uuid).count(), 1);
    // Relay again: dedup by UUID, still one copy.
    secondary.sync_chat_once().await;
    assert_eq!(
        primary_repo.list_chat_messages(10).await.unwrap()
            .iter().filter(|m| m.uuid == msg.uuid).count(),
        1
    );

    // Primary message reaches the secondary on pull.
    let reply = ChatSyncMessage {
        uuid: uuid::Uuid::new_v4(),
        user_id: uuid::Uuid::new_v4(),
        display_name: "رها".to_string(),
        text: "سلام از خارجی".to_string(),
        created_at: 1_800_000_100,
    };
    primary.record_chat_message(&reply, true).await;
    secondary.sync_chat_once().await;
    assert_eq!(
        local.list_chat_messages(10).await.unwrap()
            .iter().filter(|m| m.uuid == reply.uuid).count(),
        1
    );

    // Outage: message queues locally, delivers on reconnect.
    let dead = Arc::new(RemoteAccountRepo::with_timeout("http://127.0.0.1:9", "sync-test-secret", std::time::Duration::from_millis(300)));
    secondary.enable_chat_relay(dead);
    let queued = ChatSyncMessage {
        uuid: uuid::Uuid::new_v4(),
        user_id,
        display_name: "مهران".to_string(),
        text: "پیام قطعی".to_string(),
        created_at: 1_800_000_200,
    };
    secondary.record_chat_message(&queued, true).await;
    secondary.sync_chat_once().await;
    assert!(primary_repo.list_chat_messages(10).await.unwrap()
        .iter().all(|m| m.uuid != queued.uuid));
    assert!(!local.outbox_list(10).await.unwrap().is_empty());
    secondary.enable_chat_relay(live);
    secondary.sync_chat_once().await;
    assert_eq!(
        primary_repo.list_chat_messages(10).await.unwrap()
            .iter().filter(|m| m.uuid == queued.uuid).count(),
        1
    );
}

// ---- Iran-primary + active-active (owner 2026-12-28) ----
//
// Iran is local-authoritative (existing PRIMARY_SERVER_URL env
// now means peer/mirror URL); Altare stays active too. Writes
// originate on both, sync is Iran-initiated, references make
// every merge exactly-once, Iran wins catalog/news/identity
// conflicts, peer-origin changes propagate when Iran did not
// change the same thing.

use hokm_server::sync::{FallbackMissionRepo as MissionRepo2, LocalPrimaryAccountRepo};

fn dead_remote() -> Arc<RemoteAccountRepo> {
    Arc::new(RemoteAccountRepo::with_timeout(
        "http://127.0.0.1:9",
        "sync-test-secret",
        std::time::Duration::from_millis(300),
    ))
}

#[tokio::test]
async fn iran_primary_writes_local_while_peer_down_then_reconciles_exactly_once() {
    let peer_repo = Arc::new(InMemoryRepo::new());
    let peer_url = spawn(primary_state(&peer_repo)).await;

    // Peer down: login/account/wallet/shop/news/admin all local.
    let local = Arc::new(InMemoryRepo::new());
    let iran_down = LocalPrimaryAccountRepo::new(dead_remote(), local.clone());
    let user = iran_down
        .get_or_create_device_user("device-iran-primary-1", "مهران")
        .await
        .unwrap();
    iran_down.set_username(user.id, "mehran", 101).await.unwrap();
    assert_eq!(iran_down.credit(user.id, 500, "starter", Some("starter")).await.unwrap(), 500);
    assert_eq!(
        iran_down.debit(user.id, 50, "match_entry", Some("match_entry:iran-r1")).await.unwrap(),
        450
    );
    assert_eq!(
        iran_down
            .credit(user.id, 30, "daily_mission", Some("mission:2026-12-28:play3"))
            .await
            .unwrap(),
        480
    );
    let (balance, owned) = iran_down.purchase_item(user.id, "frame_jeweled", 100).await.unwrap();
    assert_eq!((balance, owned), (380, false));
    assert_eq!(iran_down.add_xp(user.id, 30, "wheel:d:req-xp").await.unwrap(), 30);
    let match_id = uuid::Uuid::new_v4();
    let players = json!([user.id.to_string(), "bot", "bot", "bot"]);
    assert_eq!(iran_down.apply_match_rating(match_id, &players, 0).await.unwrap().len(), 1);
    let news = iran_down.create_news("خبر ایران", "مرجع اصلی ایران است", None, None).await.unwrap();
    assert!(iran_down.admin_shop_set_price("frame_jeweled", 250).await.unwrap());
    let other = iran_down.create_user("مسدود").await.unwrap();
    assert!(iran_down.admin_set_banned(other.id, true, Some("تست"), None).await.unwrap());
    // Nothing reached the peer yet; writes are queued, not lost.
    assert!(peer_repo.get_user(user.id).await.unwrap().is_none());
    assert!(!local.outbox_list(100).await.unwrap().is_empty());

    // Peer back: one reconcile pushes everything exactly once.
    let live = Arc::new(RemoteAccountRepo::new(&peer_url, "sync-test-secret"));
    let iran = LocalPrimaryAccountRepo::new(live, local.clone());
    let report = iran.reconcile().await.unwrap();
    assert_eq!(report.remaining_outbox, 0, "errors: {:?}", report.errors);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(peer_repo.balance(user.id).await.unwrap(), 380);
    assert_eq!(local.balance(user.id).await.unwrap(), 380);
    let peer_ledger = peer_repo.ledger(user.id).await.unwrap();
    for reason in ["starter", "match_entry", "daily_mission", "shop_purchase"] {
        assert_eq!(
            peer_ledger.iter().filter(|e| e.reason == reason).count(),
            1,
            "{reason}"
        );
    }
    assert!(peer_repo.inventory(user.id).await.unwrap().contains(&"frame_jeweled".to_string()));
    assert_eq!(peer_repo.get_user(user.id).await.unwrap().unwrap().username.as_deref(), Some("mehran"));
    assert_eq!(peer_repo.rating(user.id).await.unwrap().wins, 1);
    assert!(peer_repo.rating(user.id).await.unwrap().xp() >= 30);
    assert_eq!(peer_repo.admin_list_news(10).await.unwrap()[0].id, news.id);
    assert_eq!(
        peer_repo.catalog_item("frame_jeweled").await.unwrap().unwrap().price,
        250
    );
    assert!(peer_repo.admin_is_banned(other.id).await.unwrap());

    // Reconcile again: still exactly once.
    let ledger_len = peer_repo.ledger(user.id).await.unwrap().len();
    iran.reconcile().await.unwrap();
    assert_eq!(peer_repo.balance(user.id).await.unwrap(), 380);
    assert_eq!(local.balance(user.id).await.unwrap(), 380);
    assert_eq!(peer_repo.ledger(user.id).await.unwrap().len(), ledger_len);
}

#[tokio::test]
async fn active_active_claim_purchase_rating_mission_wheel_merge_without_double() {
    let peer_repo = Arc::new(InMemoryRepo::new());
    let peer_url = spawn(primary_state(&peer_repo)).await;
    let local = Arc::new(InMemoryRepo::new());
    let live = Arc::new(RemoteAccountRepo::new(&peer_url, "sync-test-secret"));
    let iran = LocalPrimaryAccountRepo::new(live.clone(), local.clone());
    let iran_missions = MissionRepo2::new_local_primary(live.clone(), local.clone());

    let user = iran.get_or_create_device_user("device-active-active", "مهران").await.unwrap();
    iran.credit(user.id, 200, "starter", Some("starter")).await.unwrap();
    iran.reconcile().await.unwrap();
    assert_eq!(peer_repo.balance(user.id).await.unwrap(), 200);

    // Simultaneous writes on BOTH servers before the next sync.
    // Same mission claim on both (same claim reference).
    let claim_ref = "mission:2026-12-28:play3";
    iran.credit(user.id, 30, "daily_mission", Some(claim_ref)).await.unwrap();
    peer_repo.credit(user.id, 30, "daily_mission", Some(claim_ref)).await.unwrap();
    // Same shop purchase on both.
    iran.purchase_item(user.id, "frame_jeweled", 100).await.unwrap();
    peer_repo.purchase_item(user.id, "frame_jeweled", 100).await.unwrap();
    // Iran-only entry debit; peer-only daily reward.
    iran.debit(user.id, 50, "match_entry", Some("match_entry:iran-aa")).await.unwrap();
    peer_repo
        .credit(user.id, 50, "daily_reward", Some("daily_reward:2026-12-28"))
        .await
        .unwrap();
    // Matches + mission progress on both.
    let day = "2026-12-28".to_string();
    let iran_match = uuid::Uuid::new_v4();
    let peer_match = uuid::Uuid::new_v4();
    let players = json!([user.id.to_string(), "bot", "bot", "bot"]);
    iran.apply_match_rating(iran_match, &players, 0).await.unwrap();
    peer_repo.apply_match_rating(peer_match, &players, 0).await.unwrap();
    iran_missions
        .record_match_missions(iran_match, "hokm", &players, 0, &day)
        .await
        .unwrap();
    peer_repo
        .record_match_missions(peer_match, "hokm", &players, 0, &day)
        .await
        .unwrap();
    // Same wheel spin recorded on both (same reference).
    let spin = hokm_server::wheel::WheelSpinRecord {
        user_id: user.id,
        day: day.clone(),
        spin_index: 0,
        kind: "free".into(),
        segment: 0,
        reward_shahi: 0,
        reward_ashrafi: 50,
        reward_xp: 0,
        item_id: None,
        duration_hours: 0,
        expires_at: None,
        prize_kind: "ashrafi".into(),
        label_fa: "۵۰ اشرفی".into(),
        reference: "wheel:2026-12-28:req-aa".into(),
        created_at: 1_800_000_000,
    };
    assert!(iran_missions.record_wheel_spin(&spin).await.unwrap());
    assert!(peer_repo.record_wheel_spin(&spin).await.unwrap());

    // Iran-initiated reconcile merges both directions once:
    // 200 starter +30 claim (once) -100 purchase (once)
    // -50 Iran entry +50 peer daily reward = 130 on both.
    let report = iran.reconcile().await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(local.balance(user.id).await.unwrap(), 130);
    assert_eq!(peer_repo.balance(user.id).await.unwrap(), 130);
    for repo_ledger in [
        local.ledger(user.id).await.unwrap(),
        peer_repo.ledger(user.id).await.unwrap(),
    ] {
        assert_eq!(repo_ledger.iter().filter(|e| e.reason == "daily_mission").count(), 1);
        assert_eq!(repo_ledger.iter().filter(|e| e.reason == "shop_purchase").count(), 1);
        assert_eq!(repo_ledger.iter().filter(|e| e.reason == "daily_reward").count(), 1);
    }
    assert!(local.inventory(user.id).await.unwrap().contains(&"frame_jeweled".to_string()));
    assert!(peer_repo.inventory(user.id).await.unwrap().contains(&"frame_jeweled".to_string()));
    // Mission progress from both servers counts both matches.
    assert_eq!(
        local.mission_counters(user.id, std::slice::from_ref(&day)).await.unwrap().played,
        2
    );
    assert_eq!(
        peer_repo.mission_counters(user.id, std::slice::from_ref(&day)).await.unwrap().played,
        2
    );
    // Both rating matches are marked applied on Iran (points
    // merge is last-writer-wins, documented; never re-applied).
    let snapshot = local.sync_snapshot().await.unwrap();
    assert!(snapshot.rating_applied.contains(&iran_match));
    assert!(snapshot.rating_applied.contains(&peer_match));
    assert_eq!(local.wheel_spins(user.id, &day).await.unwrap().len(), 1);
    assert_eq!(peer_repo.wheel_spins(user.id, &day).await.unwrap().len(), 1);

    // Second reconcile: no double anything.
    iran.reconcile().await.unwrap();
    assert_eq!(local.balance(user.id).await.unwrap(), 130);
    assert_eq!(peer_repo.balance(user.id).await.unwrap(), 130);
    assert_eq!(
        local.mission_counters(user.id, std::slice::from_ref(&day)).await.unwrap().played,
        2
    );
}

#[tokio::test]
async fn active_active_catalog_news_identity_iran_wins_conflicts_peer_origin_propagates() {
    let peer_repo = Arc::new(InMemoryRepo::new());
    let peer_url = spawn(primary_state(&peer_repo)).await;
    let local = Arc::new(InMemoryRepo::new());
    let live = Arc::new(RemoteAccountRepo::new(&peer_url, "sync-test-secret"));
    let iran = LocalPrimaryAccountRepo::new(live.clone(), local.clone());
    let user = iran.get_or_create_device_user("device-conflict", "مهران").await.unwrap();
    iran.reconcile().await.unwrap();

    // Peer-origin only changes propagate to Iran.
    peer_repo.admin_shop_set_price("frame_jeweled", 111).await.unwrap();
    let peer_news = peer_repo.create_news("خبر خارجی", "از آلتاره", None, None).await.unwrap();
    peer_repo.set_avatar(user.id, 105).await.unwrap();
    iran.reconcile().await.unwrap();
    assert_eq!(local.catalog_item("frame_jeweled").await.unwrap().unwrap().price, 111);
    assert!(local.admin_list_news(10).await.unwrap().iter().any(|n| n.id == peer_news.id));
    assert_eq!(local.get_user(user.id).await.unwrap().unwrap().avatar_id, 105);

    // Both sides change the same things: Iran (authority) wins.
    iran.admin_shop_set_price("frame_jeweled", 222).await.unwrap();
    peer_repo.admin_shop_set_price("frame_jeweled", 333).await.unwrap();
    iran.delete_news(peer_news.id).await.unwrap();
    let peer_news2 = peer_repo.create_news("خبر دوم خارجی", "می‌ماند", None, None).await.unwrap();
    iran.set_username(user.id, "iranname", 106).await.unwrap();
    peer_repo.set_username(user.id, "peername", 107).await.unwrap();
    iran.reconcile().await.unwrap();
    assert_eq!(local.catalog_item("frame_jeweled").await.unwrap().unwrap().price, 222);
    assert_eq!(peer_repo.catalog_item("frame_jeweled").await.unwrap().unwrap().price, 222);
    assert!(local.admin_list_news(10).await.unwrap().iter().all(|n| n.id != peer_news.id));
    assert!(peer_repo.admin_list_news(10).await.unwrap().iter().all(|n| n.id != peer_news.id));
    // Peer-origin news created during the conflict still arrives.
    assert!(local.admin_list_news(10).await.unwrap().iter().any(|n| n.id == peer_news2.id));
    assert_eq!(local.get_user(user.id).await.unwrap().unwrap().username.as_deref(), Some("iranname"));
    assert_eq!(peer_repo.get_user(user.id).await.unwrap().unwrap().username.as_deref(), Some("iranname"));

    // Iran catalog change queued while the peer is down is not
    // overwritten by the stale peer snapshot on reconnect:
    // outbox pushes first, then the pull sees Iran's price.
    let iran_down = LocalPrimaryAccountRepo::new(dead_remote(), local.clone());
    iran_down.admin_shop_set_price("frame_jeweled", 444).await.unwrap();
    iran.reconcile().await.unwrap();
    assert_eq!(local.catalog_item("frame_jeweled").await.unwrap().unwrap().price, 444);
    assert_eq!(peer_repo.catalog_item("frame_jeweled").await.unwrap().unwrap().price, 444);
}

#[tokio::test]
async fn iran_primary_http_role_news_shop_wallet_while_peer_down_and_mirror_role() {
    // Iran: existing PRIMARY_SERVER_URL env value (here a dead
    // peer) + SYNC_SECRET, local-primary wiring as in main.
    let local = Arc::new(InMemoryRepo::new());
    let dead = dead_remote();
    let iran_repo = Arc::new(LocalPrimaryAccountRepo::new(dead.clone(), local.clone()));
    iran_repo.create_news("نامه ایران", "متن نامه", None, None).await.unwrap();
    let mut cfg = config();
    cfg.primary_server_url = Some("http://127.0.0.1:9".to_string());
    cfg.sync_secret = Some("sync-test-secret".to_string());
    cfg.admin_token = Some("test-token".to_string());
    assert_eq!(cfg.server_role(), "iran-primary");
    let iran = AppState::with_account_repos(
        cfg,
        iran_repo.clone(),
        local.clone(),
        local.clone(),
        Arc::new(InMemoryPresence::new()),
        iran_repo.clone(),
        iran_repo.clone(),
    );
    iran.enable_admin(iran_repo.clone());
    iran.enable_missions(Arc::new(MissionRepo2::new_local_primary(dead.clone(), local.clone())));
    iran.enable_sync_store(local.clone());
    iran.enable_chat_relay(dead);
    let iran_url = spawn(iran).await;

    // Altare: SYNC_SECRET only, local repos, internal API open.
    let peer_repo = Arc::new(InMemoryRepo::new());
    let mut peer_cfg = config();
    peer_cfg.sync_secret = Some("sync-test-secret".to_string());
    peer_cfg.admin_token = Some("test-token".to_string());
    assert_eq!(peer_cfg.server_role(), "mirror");
    let peer = AppState::with_account_repos(
        peer_cfg,
        peer_repo.clone(),
        peer_repo.clone(),
        peer_repo.clone(),
        Arc::new(InMemoryPresence::new()),
        peer_repo.clone(),
        peer_repo.clone(),
    );
    peer.enable_admin(peer_repo.clone());
    peer.enable_missions(peer_repo.clone());
    peer.enable_sync_store(peer_repo.clone());
    let peer_url = spawn(peer).await;

    let client = reqwest::Client::new();
    let stats: Value = client
        .get(format!("{iran_url}/admin/api/stats"))
        .header("x-admin-token", "test-token")
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(stats["server_role"], "iran-primary");
    let peer_stats: Value = client
        .get(format!("{peer_url}/admin/api/stats"))
        .header("x-admin-token", "test-token")
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(peer_stats["server_role"], "mirror");

    // Login, wallet, news and shop catalog all serve locally
    // with the peer down.
    let guest: Value = client
        .post(format!("{iran_url}/auth/guest"))
        .json(&json!({ "display_name": "مهران", "device_id": "device-http-iran-primary" }))
        .send().await.unwrap().json().await.unwrap();
    let token = guest["token"].as_str().unwrap().to_string();
    let wallet: Value = client
        .get(format!("{iran_url}/wallet"))
        .bearer_auth(&token)
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(wallet["balance_shahi"], 200);
    let news: Value = client
        .get(format!("{iran_url}/news"))
        .bearer_auth(&token)
        .send().await.unwrap().json().await.unwrap();
    assert!(news["news"].as_array().unwrap().iter().any(|n| n["title"] == "نامه ایران"));
    let catalog: Value = client
        .get(format!("{iran_url}/wallet/shop/catalog"))
        .send().await.unwrap().json().await.unwrap();
    assert!(!catalog["items"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn iran_primary_chat_relays_to_peer_and_pulls_peer_chat_once() {
    use hokm_server::sync_store::ChatSyncMessage;
    let peer_repo = Arc::new(InMemoryRepo::new());
    let peer = primary_state(&peer_repo);
    let peer_url = spawn(peer.clone()).await;

    let local = Arc::new(InMemoryRepo::new());
    let live = Arc::new(RemoteAccountRepo::new(&peer_url, "sync-test-secret"));
    let iran_repo = Arc::new(LocalPrimaryAccountRepo::new(live.clone(), local.clone()));
    let mut cfg = config();
    cfg.primary_server_url = Some(peer_url.clone());
    cfg.sync_secret = Some("sync-test-secret".to_string());
    let iran = AppState::with_account_repos(
        cfg,
        iran_repo.clone(), local.clone(), local.clone(),
        Arc::new(InMemoryPresence::new()),
        iran_repo.clone(), iran_repo.clone(),
    );
    iran.enable_admin(iran_repo.clone());
    iran.enable_sync_store(local.clone());
    iran.enable_chat_relay(live);

    let from_iran = ChatSyncMessage {
        uuid: uuid::Uuid::new_v4(),
        user_id: uuid::Uuid::new_v4(),
        display_name: "مهران".to_string(),
        text: "سلام از ایران اصلی".to_string(),
        created_at: 1_800_000_000,
    };
    iran.record_chat_message(&from_iran, true).await;
    iran.sync_chat_once().await;
    iran.sync_chat_once().await;
    assert_eq!(
        peer_repo.list_chat_messages(10).await.unwrap()
            .iter().filter(|m| m.uuid == from_iran.uuid).count(),
        1
    );

    let from_peer = ChatSyncMessage {
        uuid: uuid::Uuid::new_v4(),
        user_id: uuid::Uuid::new_v4(),
        display_name: "رها".to_string(),
        text: "سلام از خارجی فعال".to_string(),
        created_at: 1_800_000_100,
    };
    peer.record_chat_message(&from_peer, true).await;
    iran.sync_chat_once().await;
    iran.sync_chat_once().await;
    assert_eq!(
        local.list_chat_messages(10).await.unwrap()
            .iter().filter(|m| m.uuid == from_peer.uuid).count(),
        1
    );
}
