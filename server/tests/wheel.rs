//! چرخ شانس روزانه (owner 2026-12-28): one free spin, up to
//! three rewarded-ad spins, server-picked segment, claim once.
use hokm_server::repo::{InMemoryPresence, InMemoryRepo, RatingRepository, WalletRepository};
use hokm_server::{build_app, AppState, ServerConfig};
use std::sync::Arc;

#[tokio::test]
async fn wheel_daily_limits_and_claim_once() {
    let repo = Arc::new(InMemoryRepo::new());
    // One repo for users/missions AND wallet/rating, so the
    // test can verify prize application (XP/ticket/items).
    let state = AppState::with_account_repos(
        ServerConfig::default(),
        repo.clone(),
        repo.clone(),
        repo.clone(),
        Arc::new(InMemoryPresence::new()),
        repo.clone(),
        repo.clone(),
    );
    state.enable_missions(repo.clone());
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
    let client = reqwest::Client::new();
    let base = format!("http://{addr}");
    let guest: serde_json::Value = client
        .post(format!("{base}/auth/guest"))
        .json(&serde_json::json!({"display_name":"مهران","device_id":"wheel-test-device"}))
        .send().await.unwrap().json().await.unwrap();
    let auth = format!("Bearer {}", guest["token"].as_str().unwrap());

    let denied = client.get(format!("{base}/wheel")).send().await.unwrap();
    assert_eq!(denied.status(), 401);

    let state0: serde_json::Value = client
        .get(format!("{base}/wheel"))
        .header("authorization", &auth)
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(state0["free_available"], true);
    assert_eq!(state0["ad_spins_left"], 3);
    assert_eq!(state0["segments"].as_array().unwrap().len(), 8);
    // Rotating-prize segment contract + weights sum to 100.
    let segments = state0["segments"].as_array().unwrap();
    assert_eq!(
        segments.iter().map(|s| s["weight"].as_i64().unwrap()).sum::<i64>(),
        100
    );
    let kinds = [
        "ashrafi", "shahi", "xp", "entry_ticket", "temp_frame",
        "temp_table", "temp_deck", "perm_frame", "jackpot",
    ];
    for seg in segments {
        for field in [
            "index", "kind", "label_fa", "reward_shahi", "reward_ashrafi",
            "reward_xp", "item_id", "duration_hours", "weight",
        ] {
            assert!(seg.get(field).is_some(), "segment missing {field}: {seg}");
        }
        assert!(kinds.contains(&seg["kind"].as_str().unwrap()), "{seg}");
        assert!(!seg["label_fa"].as_str().unwrap().is_empty());
    }
    // XP, ticket, a temp cosmetic and the jackpot are in rotation.
    for kind in ["xp", "entry_ticket", "jackpot"] {
        assert!(segments.iter().any(|s| s["kind"] == kind), "no {kind} segment");
    }
    assert!(segments.iter().any(|s| s["kind"].as_str().unwrap().starts_with("temp_")));

    // Free spin.
    let spin = |request_id: &str, ad: bool| {
        let client = client.clone();
        let base = base.clone();
        let auth = auth.clone();
        let request_id = request_id.to_string();
        async move {
            client
                .post(format!("{base}/wheel/spin"))
                .header("authorization", &auth)
                .json(&serde_json::json!({"request_id": request_id, "ad_watched": ad}))
                .send().await.unwrap()
        }
    };
    let first: serde_json::Value = spin("req-1", false).await.json().await.unwrap();
    assert_eq!(first["already_claimed"], false);
    let segment = first["segment"].as_i64().unwrap();
    assert!((0..8).contains(&segment));
    assert_eq!(first["state"]["free_available"], false);
    assert_eq!(first["state"]["spins_used"], 1);
    let balance1 = first["balance_shahi"].as_i64().unwrap();

    // Same request id again: same result, no double credit.
    let retry: serde_json::Value = spin("req-1", false).await.json().await.unwrap();
    assert_eq!(retry["already_claimed"], true);
    assert_eq!(retry["segment"], first["segment"]);
    assert_eq!(retry["claim_reference"], first["claim_reference"]);
    assert_eq!(retry["balance_shahi"].as_i64().unwrap(), balance1);

    // Next spin without ad: refused.
    let no_ad = spin("req-2", false).await;
    assert_eq!(no_ad.status(), 409);

    // Spin response carries the prize contract, matching the
    // segment the wheel showed for that index.
    assert_eq!(first["kind"], segments[segment as usize]["kind"]);
    assert_eq!(first["label_fa"], segments[segment as usize]["label_fa"]);
    assert_eq!(first["reward_xp"], segments[segment as usize]["reward_xp"]);
    assert_eq!(first["item_id"], segments[segment as usize]["item_id"]);
    assert!(first.get("expires_at").is_some());

    // Three ad spins pass, the fourth is refused.
    let mut bodies = vec![first.clone()];
    for i in 2..=4 {
        let r = spin(&format!("req-{i}"), true).await;
        assert_eq!(r.status(), 200, "ad spin {i}");
        let body: serde_json::Value = r.json().await.unwrap();
        assert_eq!(body["state"]["spins_used"], i);
        bodies.push(body);
    }
    // Claim once across every prize kind: retrying the last spin
    // returns the same prize and grants nothing twice — XP,
    // tickets and item grants in the repo match exactly the sum
    // of the four spin responses.
    let user_id: uuid::Uuid = guest["user_id"].as_str().unwrap().parse().unwrap();
    let retry_last: serde_json::Value = spin("req-4", true).await.json().await.unwrap();
    assert_eq!(retry_last["already_claimed"], true);
    for field in ["segment", "kind", "label_fa", "reward_xp", "item_id", "expires_at"] {
        assert_eq!(retry_last[field], bodies[3][field], "{field}");
    }
    let xp_sum: i64 = bodies.iter().map(|b| b["reward_xp"].as_i64().unwrap()).sum();
    assert_eq!(repo.rating(user_id).await.unwrap().xp(), xp_sum);
    let ticket_wins = bodies.iter().filter(|b| b["kind"] == "entry_ticket").count() as i64;
    assert_eq!(repo.entry_ticket_count(user_id).await.unwrap(), ticket_wins);
    let inventory = repo.inventory(user_id).await.unwrap();
    for body in &bodies {
        if let Some(item) = body["item_id"].as_str() {
            assert!(inventory.contains(&item.to_string()), "won {item} not in {inventory:?}");
        }
    }
    let fifth = spin("req-5", true).await;
    assert_eq!(fifth.status(), 409);
    let end: serde_json::Value = client
        .get(format!("{base}/wheel"))
        .header("authorization", &auth)
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(end["spins_used"], 4);
    assert_eq!(end["free_available"], false);
    assert_eq!(end["ad_spins_left"], 0);
}
