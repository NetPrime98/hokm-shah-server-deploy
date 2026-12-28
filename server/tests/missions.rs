//! Daily missions (owner 2026-12-27): progress from finished
//! matches, reward claimed once through the ledger.
use hokm_server::repo::{InMemoryPresence, InMemoryRepo, MissionRepository};
use hokm_server::{build_app, AppState, ServerConfig};
use std::sync::Arc;
use uuid::Uuid;

#[tokio::test]
async fn mission_progress_claim_once_and_ledger() {
    let repo = Arc::new(InMemoryRepo::new());
    let state = AppState::new(
        ServerConfig::default(),
        repo.clone(),
        repo.clone(),
        repo.clone(),
        Arc::new(InMemoryPresence::new()),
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

    // Guest account.
    let guest: serde_json::Value = client
        .post(format!("{base}/auth/guest"))
        .json(&serde_json::json!({"display_name":"مهران","device_id":"missions-test-device"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = guest["token"].as_str().unwrap().to_string();
    let user_id: Uuid = guest["user_id"].as_str().unwrap().parse().unwrap();
    let auth = format!("Bearer {token}");

    // No token: no missions.
    let denied = client.get(format!("{base}/missions")).send().await.unwrap();
    assert_eq!(denied.status(), 401);

    // Today's missions: 3 daily + 1 weekly, nothing done yet.
    let list: serde_json::Value = client
        .get(format!("{base}/missions"))
        .header("authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let missions = list["missions"].as_array().unwrap();
    assert_eq!(missions.len(), 4);
    assert_eq!(list["claimable"], 0);
    let day = list["day"].as_str().unwrap().to_string();
    let play = missions
        .iter()
        .find(|m| m["id"].as_str().unwrap().starts_with("play"))
        .unwrap()
        .clone();
    let play_id = play["id"].as_str().unwrap().to_string();
    let play_target = play["target"].as_i64().unwrap();
    let play_reward = play["reward_shahi"].as_i64().unwrap();
    let play_ashrafi = play["reward_ashrafi"].as_i64().unwrap();
    // Mixed rewards (owner 2026-12-28): mostly اشرفی, little شاهی.
    assert!(play_ashrafi > play_reward && play_reward <= 20);

    // Claim before done: conflict, no credit.
    let early = client
        .post(format!("{base}/missions/claim"))
        .header("authorization", &auth)
        .json(&serde_json::json!({"id": play_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(early.status(), 409);

    // Record enough finished online matches (seat 0 wins, team 0).
    let players = serde_json::json!([user_id.to_string(), "bot", "bot", "bot"]);
    for _ in 0..play_target {
        repo.record_match_missions(Uuid::new_v4(), "hokm", &players, 0, &day)
            .await
            .unwrap();
    }
    // Re-recording the same match does not double-count.
    let dup = Uuid::new_v4();
    repo.record_match_missions(dup, "hokm", &players, 0, &day).await.unwrap();
    repo.record_match_missions(dup, "hokm", &players, 0, &day).await.unwrap();
    let counters = repo
        .mission_counters(user_id, std::slice::from_ref(&day))
        .await
        .unwrap();
    assert_eq!(counters.played, play_target + 1);
    assert_eq!(counters.won_hokm, play_target + 1);
    // Another day starts from zero (reset at Tehran midnight).
    let other = repo
        .mission_counters(user_id, &["1999-01-01".to_string()])
        .await
        .unwrap();
    assert_eq!(other.played, 0);

    // Now claimable; claim credits exactly once.
    let balance_before = list["balance_shahi"].as_i64().unwrap();
    let claimed: serde_json::Value = client
        .post(format!("{base}/missions/claim"))
        .header("authorization", &auth)
        .json(&serde_json::json!({"id": play_id}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(claimed["claimed"], true, "claim response: {claimed}");
    assert_eq!(claimed["reward_shahi"].as_i64().unwrap(), play_reward);
    assert_eq!(claimed["reward_ashrafi"].as_i64().unwrap(), play_ashrafi);
    assert!(claimed["claim_reference"].as_str().unwrap().starts_with("mission:"));
    assert_eq!(
        claimed["balance_shahi"].as_i64().unwrap(),
        balance_before + play_reward
    );

    let again: serde_json::Value = client
        .post(format!("{base}/missions/claim"))
        .header("authorization", &auth)
        .json(&serde_json::json!({"id": play_id}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["claimed"], false);
    assert_eq!(again["already_claimed"], true);
    // Retry carries the same reference so the phone applies its
    // اشرفی part once even if the first response was lost.
    assert_eq!(again["claim_reference"], claimed["claim_reference"]);
    assert_eq!(again["reward_ashrafi"].as_i64().unwrap(), play_ashrafi);
    let after: serde_json::Value = client
        .get(format!("{base}/missions"))
        .header("authorization", &auth)
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(
        after["balance_shahi"].as_i64().unwrap(),
        balance_before + play_reward
    );
    // Ledger-backed claim flag: the mission now reads claimed.
    let play_after = after["missions"].as_array().unwrap().iter()
        .find(|m| m["id"] == play_id).unwrap();
    assert_eq!(play_after["claimed"], true);
}
