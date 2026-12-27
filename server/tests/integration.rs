//! Integration tests: real WebSocket clients against a real server.
//! Full Hokm + Shelem + Haft va Chahar matches (incl. 2-player),
//! quick-match bot fill, reconnect/resync,
//! seq idempotency, illegal-action rejection, turn-timeout auto-play,
//! and a hidden-card leakage scan over every outbound frame.

use futures_util::{SinkExt, StreamExt};
use hokm_engine::bot::{choose_action, choose_haft_va_chahar_action, choose_shelem_action};
use hokm_engine::haft_va_chahar::{Action as HaftAction, Phase as HaftPhase};
use hokm_engine::hokm::{Action as HokmAction, Phase as HokmPhase};
use hokm_engine::projection::{
    HaftVaChaharPlayerView, PlayerView, ShelemPlayerView, ShelemViewPhase, ViewPhase,
};
use hokm_engine::shelem::{Action as ShelemAction, Phase as ShelemPhase};
use hokm_engine::{HaftVaChaharRuleSet, HokmRuleSet, Seat, ShelemRuleSet};
use hokm_server::repo::{InMemoryPresence, InMemoryRepo, RatingRepository};
use hokm_server::{build_app, AppState, ServerConfig};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;

const FIXED_SEED: [u8; 32] = [42u8; 32];

async fn spawn_server() -> (String, Arc<InMemoryRepo>) {
    // Lobby tests exercise the open-chat path (owner 2026-12-27:
    // chat open, chat locked below XP level 3); the kill-switch path
    // is covered by public_chat_kill_switch_still_closes below.
    spawn_server_with_public_chat(true).await
}

async fn spawn_server_with_public_chat(
    public_chat_enabled: bool,
) -> (String, Arc<InMemoryRepo>) {
    spawn_server_full(public_chat_enabled, Duration::from_secs(30), Duration::from_secs(90)).await
}

/// The online turn clock is server-standard (audit 2026-12-19:
/// a client-supplied turn_timeout_ms is ignored), so tests
/// that need a short clock set it in the server config.
async fn spawn_server_with_turn_timeout(
    turn_timeout: Duration,
) -> (String, Arc<InMemoryRepo>) {
    spawn_server_full(true, turn_timeout, Duration::from_secs(90)).await
}

async fn spawn_server_with_windows(
    turn_timeout: Duration,
    reconnect_window: Duration,
) -> (String, Arc<InMemoryRepo>) {
    spawn_server_full(true, turn_timeout, reconnect_window).await
}

async fn spawn_server_full(
    public_chat_enabled: bool,
    default_turn_timeout: Duration,
    reconnect_window: Duration,
) -> (String, Arc<InMemoryRepo>) {
    let repo = Arc::new(InMemoryRepo::new());
    let config = ServerConfig {
        default_turn_timeout,
        reconnect_window,
        jwt_secret: "test-secret".into(),
        bot_delay: Duration::from_millis(5),
        // Tests do not animate the opening ceremony.
        opening_grace_override: Some(Duration::ZERO),
        fixed_seed: Some(FIXED_SEED),
        user_rate: (100_000.0, 100_000.0),
        ip_rate: (100_000.0, 100_000.0),
        public_chat_enabled,
        ..Default::default()
    };
    // Account repos = same store, so tests can seed rating/wallet
    // (chat level gate) the way production wiring shares them.
    let state = AppState::with_account_repos(
        config,
        repo.clone(),
        repo.clone(),
        repo.clone(),
        Arc::new(InMemoryPresence::new()),
        repo.clone(),
        repo.clone(),
    );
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
    (addr, repo)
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

async fn guest_login(addr: &str, name: &str) -> (String, String) {
    let body = json!({"display_name": name}).to_string();
    let request = format!(
        "POST /auth/guest HTTP/1.1\r\nhost: {addr}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let (status, value) = http(addr, &request).await;
    assert_eq!(status, 200, "guest login failed: {value}");
    (
        value["user_id"].as_str().unwrap().to_string(),
        value["token"].as_str().unwrap().to_string(),
    )
}

/// Lobby activity needs a registered English username
/// (owner 2026-12-16), so lobby tests register one first.
async fn register_username(addr: &str, token: &str, username: &str) {
    let body = json!({"username": username, "avatar_id": 1}).to_string();
    let request = format!(
        "POST /auth/username HTTP/1.1\r\nhost: {addr}\r\nauthorization: Bearer {token}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let (status, value) = http(addr, &request).await;
    assert_eq!(status, 200, "username registration failed: {value}");
}

struct Client {
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    seq: u64,
    raw: Vec<String>,
    seat: Option<u8>,
    last_state: Option<Value>,
}

impl Client {
    async fn connect(addr: &str, token: &str) -> Self {
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token={token}"))
            .await
            .expect("ws connect");
        let mut client = Self {
            ws,
            seq: 0,
            raw: Vec::new(),
            seat: None,
            last_state: None,
        };
        let welcome = client.recv().await;
        assert_eq!(welcome["type"], "welcome");
        client
    }

    async fn send(&mut self, value: Value) {
        self.ws
            .send(Message::Text(value.to_string().into()))
            .await
            .unwrap();
    }

    async fn recv(&mut self) -> Value {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(15), self.ws.next())
                .await
                .expect("recv timeout")
                .expect("stream ended")
                .expect("ws error");
            if let Message::Text(text) = frame {
                self.raw.push(text.to_string());
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["type"] == "state" {
                    self.last_state = Some(value.clone());
                }
                if value["type"] == "room_state" || value["type"] == "state" {
                    if let Some(seat) = value["your_seat"].as_u64() {
                        self.seat = Some(seat as u8);
                    }
                }
                return value;
            }
        }
    }

    async fn recv_until<F: Fn(&Value) -> bool>(&mut self, pred: F) -> Value {
        loop {
            let value = self.recv().await;
            if pred(&value) {
                return value;
            }
        }
    }

    async fn recv_timeout(&mut self, dur: Duration) -> Option<Value> {
        match tokio::time::timeout(dur, self.recv()).await {
            Ok(v) => Some(v),
            Err(_) => None,
        }
    }

    async fn act(&mut self, intent: Value) -> u64 {
        self.seq += 1;
        let seq = self.seq;
        self.send(json!({"v":1,"type":"action","seq":seq,"action":intent}))
            .await;
        seq
    }
}

fn hokm_intent(action: HokmAction) -> Value {
    match action {
        HokmAction::ChooseTrump { suit, .. } => {
            json!({"kind":"choose_trump","suit":serde_json::to_value(suit).unwrap()})
        }
        HokmAction::PlayCard { card, .. } => {
            json!({"kind":"play_card","card":serde_json::to_value(card).unwrap()})
        }
    }
}

fn haft_intent(action: HaftAction) -> Value {
    match action {
        HaftAction::PlayCard { card, capture, .. } => json!({
            "kind":"play_card",
            "card":serde_json::to_value(card).unwrap(),
            "capture":serde_json::to_value(capture).unwrap(),
        }),
    }
}

fn shelem_intent(action: ShelemAction) -> Value {
    match action {
        ShelemAction::Bid { amount, .. } => json!({"kind":"bid","amount":amount}),
        ShelemAction::Pass { .. } => json!({"kind":"pass"}),
        ShelemAction::Discard { cards, .. } => {
            json!({"kind":"discard","cards":serde_json::to_value(cards).unwrap()})
        }
        ShelemAction::PlayCard { card, .. } => {
            json!({"kind":"play_card","card":serde_json::to_value(card).unwrap()})
        }
    }
}

/// Plays a full match with the engine bot driving this client.
/// Returns (final view, all raw frames received).
async fn auto_play(mut client: Client, game: &str) -> (Value, Vec<String>, Client) {
    let mut pending: Option<u64> = None;
    loop {
        let msg = client.recv().await;
        match msg["type"].as_str() {
            Some("ack") => pending = None,
            Some("error") => {
                panic!(
                    "unexpected error during auto-play: {msg}; last_state={:?}; raw_tail={:?}",
                    client.last_state,
                    &client.raw[client.raw.len().saturating_sub(4)..]
                );
            }
            Some("state") => {
                let view = msg["view"].clone();
                let phase = &view["phase"];
                // Haft view has no phase; match end is `winner != null`.
                let is_end = phase.get("MatchEnd").is_some()
                    || (game == "haft" && !view["winner"].is_null());
                if is_end {
                    let raw = client.raw.clone();
                    return (view, raw, client);
                }
                if pending.is_some() {
                    continue;
                }
                let intent = if game == "haft" {
                    let view: HaftVaChaharPlayerView = serde_json::from_value(view).unwrap();
                    if view.turn == Some(view.seat) {
                        choose_haft_va_chahar_action(&view).map(haft_intent)
                    } else {
                        None
                    }
                } else if game == "hokm" {
                    let view: PlayerView = serde_json::from_value(view).unwrap();
                    let my_turn = match &view.phase {
                        ViewPhase::TrumpSelection => view.hakem == view.seat,
                        ViewPhase::Playing { turn, .. } => *turn == view.seat,
                        ViewPhase::MatchEnd { .. } => false,
                    };
                    if my_turn {
                        choose_action(&view).map(hokm_intent)
                    } else {
                        None
                    }
                } else {
                    let view: ShelemPlayerView = serde_json::from_value(view).unwrap();
                    let my_turn = match &view.phase {
                        ShelemViewPhase::Bidding { turn, .. } => *turn == view.seat,
                        ShelemViewPhase::Discard { declarer, .. } => *declarer == view.seat,
                        ShelemViewPhase::Playing { turn, .. } => *turn == view.seat,
                        ShelemViewPhase::MatchEnd { .. } => false,
                    };
                    if my_turn {
                        choose_shelem_action(&view).map(shelem_intent)
                    } else {
                        None
                    }
                };
                if let Some(intent) = intent {
                    pending = Some(client.act(intent).await);
                }
            }
            _ => {}
        }
    }
}

/// Every card object in a state frame must be public or the receiver's
/// own: own_hand, current/last trick, played-card history, or a public event card.
fn assert_no_leakage(raw_frames: &[String]) {
    let seed_hex: String = FIXED_SEED.iter().map(|b| format!("{b:02x}")).collect();
    for frame in raw_frames {
        assert!(!frame.contains(&seed_hex), "seed leaked in frame: {frame}");
        assert!(!frame.contains("\"seed\""), "seed field leaked: {frame}");
        let value: Value = serde_json::from_str(frame).unwrap();
        if value["type"] != "state" {
            continue;
        }
        let view = &value["view"];
        let mut allowed: HashSet<String> = HashSet::new();
        collect_cards(&view["own_hand"], &mut allowed);
        // Shelem declarer's own buried discards are projected
        // only to the declarer (spectators get them stripped).
        collect_cards(&view["own_discards"], &mut allowed);
        collect_cards(&view["current_trick"], &mut allowed);
        collect_cards(&view["last_trick"], &mut allowed);
        // Cards already played in completed tricks are public history.
        collect_cards(&view["played_cards"], &mut allowed);
        // Haft va Chahar: face-up زمین + last play are public.
        collect_cards(&view["table"], &mut allowed);
        collect_cards(&view["last_play"], &mut allowed);
        collect_cards(&value["events"], &mut allowed);
        let mut present: HashSet<String> = HashSet::new();
        collect_cards(&value, &mut present);
        let leaked: Vec<_> = present.difference(&allowed).collect();
        assert!(
            leaked.is_empty(),
            "hidden cards leaked {leaked:?} in {frame}"
        );
    }
}

fn collect_cards(value: &Value, out: &mut HashSet<String>) {
    match value {
        Value::Object(map) => {
            if let (Some(suit), Some(rank)) = (map.get("suit"), map.get("rank")) {
                if suit.is_string() && rank.is_string() {
                    out.insert(format!(
                        "{}-{}",
                        suit.as_str().unwrap(),
                        rank.as_str().unwrap()
                    ));
                }
            }
            for v in map.values() {
                collect_cards(v, out);
            }
        }
        Value::Array(items) => {
            for v in items {
                collect_cards(v, out);
            }
        }
        _ => {}
    }
}

async fn create_and_join(
    addr: &str,
    game: &str,
    rules: Value,
    turn_timeout_ms: u64,
) -> (Client, Client) {
    let (_, token1) = guest_login(addr, "مهران").await;
    let (_, token2) = guest_login(addr, "سارا").await;
    let mut c1 = Client::connect(addr, &token1).await;
    let mut c2 = Client::connect(addr, &token2).await;
    c1.send(json!({
        "v":1,"type":"create_room","game":game,"rules":rules,
        "bot_fill":true,"turn_timeout_ms":turn_timeout_ms,
    }))
    .await;
    let room = c1.recv_until(|m| m["type"] == "room_state").await;
    let code = room["code"].as_str().unwrap().to_string();
    c2.send(json!({"v":1,"type":"join_room","code":code})).await;
    c2.recv_until(|m| m["type"] == "room_state").await;
    (c1, c2)
}

#[tokio::test]
async fn health_login_and_bad_token() {
    let (addr, _) = spawn_server().await;
    let (status, value) = http(
        &addr,
        &format!("GET /health HTTP/1.1\r\nhost: {addr}\r\nconnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(value["status"], "ok");

    let (_, token) = guest_login(&addr, "مهران").await;
    let _client = Client::connect(&addr, &token).await;
    assert!(
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token=garbage"))
            .await
            .is_err(),
        "bad token must be rejected"
    );
}

#[tokio::test]
async fn full_hokm_match_two_humans_two_bots() {
    let (addr, repo) = spawn_server().await;
    let rules = serde_json::to_value(HokmRuleSet {
        match_target_points: 3,
        ..Default::default()
    })
    .unwrap();
    let (mut c1, c2) = create_and_join(&addr, "hokm", rules, 30_000).await;
    c1.send(json!({"v":1,"type":"start_room"})).await;

    let (r1, r2) = tokio::join!(
        tokio::spawn(auto_play(c1, "hokm")),
        tokio::spawn(auto_play(c2, "hokm")),
    );
    let (view1, raw1, _c1) = r1.unwrap();
    let (view2, raw2, _c2) = r2.unwrap();
    assert!(view1["phase"].get("MatchEnd").is_some());
    assert!(view2["phase"].get("MatchEnd").is_some());
    assert_no_leakage(&raw1);
    assert_no_leakage(&raw2);

    // The hakem's preview must not appear in a non-hakem's first state.
    let (state, _) = hokm_engine::hokm::new_match(
        HokmRuleSet {
            match_target_points: 3,
            ..Default::default()
        },
        FIXED_SEED,
    )
    .unwrap();
    let preview = match state.phase() {
        HokmPhase::TrumpSelection { preview, .. } => preview.clone(),
        _ => unreachable!(),
    };
    for raw in [&raw1, &raw2] {
        let first_state = raw
            .iter()
            .find(|f| f.contains("\"type\":\"state\""))
            .expect("a state frame");
        let value: Value = serde_json::from_str(first_state).unwrap();
        let seat = value["your_seat"].as_u64().unwrap() as u8;
        if Seat(seat) != state.hakem() {
            for card in &preview {
                let fragment = serde_json::to_value(card).unwrap().to_string();
                assert!(
                    !first_state.contains(&fragment),
                    "hakem preview card {fragment} leaked to seat {seat}"
                );
            }
        }
    }

    // Match record persisted (seed + action log, server-side only).
    for _ in 0..50 {
        if repo.match_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(repo.match_count(), 1);
}

#[tokio::test]
async fn full_shelem_match_two_humans_two_bots() {
    let (addr, repo) = spawn_server().await;
    let rules = serde_json::to_value(ShelemRuleSet {
        match_target_points: 330,
        ..Default::default()
    })
    .unwrap();
    let (mut c1, c2) = create_and_join(&addr, "shelem", rules, 30_000).await;
    c1.send(json!({"v":1,"type":"start_room"})).await;

    let (r1, r2) = tokio::join!(
        tokio::spawn(auto_play(c1, "shelem")),
        tokio::spawn(auto_play(c2, "shelem")),
    );
    let (view1, raw1, _c1) = r1.unwrap();
    let (view2, raw2, _c2) = r2.unwrap();
    assert!(view1["phase"].get("MatchEnd").is_some());
    assert!(view2["phase"].get("MatchEnd").is_some());
    assert_no_leakage(&raw1);
    assert_no_leakage(&raw2);

    // زمین/طاق (widow) cards must not appear in anyone's first state.
    let (state, _) = shelem_new_match();
    let widow = match state.phase() {
        ShelemPhase::Bidding(b) => b.widow.clone(),
        _ => unreachable!(),
    };
    for raw in [&raw1, &raw2] {
        let first_state = raw
            .iter()
            .find(|f| f.contains("\"type\":\"state\""))
            .expect("a state frame");
        for card in &widow {
            let fragment = serde_json::to_value(card).unwrap().to_string();
            assert!(
                !first_state.contains(&fragment),
                "widow card {fragment} leaked"
            );
        }
    }
    for _ in 0..50 {
        if repo.match_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(repo.match_count(), 1);
}

#[tokio::test]
async fn full_haft_match_two_humans_two_bots() {
    let (addr, repo) = spawn_server().await;
    let rules = serde_json::to_value(HaftVaChaharRuleSet {
        match_target_points: 62,
        ..Default::default()
    })
    .unwrap();
    let (mut c1, c2) = create_and_join(&addr, "haft", rules, 30_000).await;
    c1.send(json!({"v":1,"type":"start_room"})).await;

    let (r1, r2) = tokio::join!(
        tokio::spawn(auto_play(c1, "haft")),
        tokio::spawn(auto_play(c2, "haft")),
    );
    let (view1, raw1, _c1) = r1.unwrap();
    let (view2, raw2, _c2) = r2.unwrap();
    assert!(
        !view1["winner"].is_null(),
        "haft match must finish: {view1}"
    );
    assert!(!view2["winner"].is_null());
    assert_eq!(view1["winner"], view2["winner"]);
    assert_no_leakage(&raw1);
    assert_no_leakage(&raw2);

    // Other hands + undealt deck must not appear in anyone's first state.
    let (state, _) = hokm_engine::haft_va_chahar::new_match(
        HaftVaChaharRuleSet {
            match_target_points: 62,
            ..Default::default()
        },
        FIXED_SEED,
    )
    .unwrap();
    let playing = match state.phase() {
        HaftPhase::Playing(p) => p,
        _ => unreachable!(),
    };
    for raw in [&raw1, &raw2] {
        let first_state = raw
            .iter()
            .find(|f| f.contains("\"type\":\"state\""))
            .expect("a state frame");
        let value: Value = serde_json::from_str(first_state).unwrap();
        assert_eq!(value["game"], "haft");
        let seat = value["your_seat"].as_u64().unwrap() as usize;
        let hidden = playing
            .hands
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != seat)
            .flat_map(|(_, hand)| hand.iter())
            .chain(playing.deck.iter());
        for card in hidden {
            let fragment = serde_json::to_value(card).unwrap().to_string();
            assert!(
                !first_state.contains(&fragment),
                "hidden haft card {fragment} leaked to seat {seat}"
            );
        }
    }

    for _ in 0..50 {
        if repo.match_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(repo.match_count(), 1);
}

#[tokio::test]
async fn haft_two_player_quick_match_seats_two_and_completes() {
    let (addr, repo) = spawn_server().await;
    let mut rules = serde_json::to_value(HaftVaChaharRuleSet {
        match_target_points: 62,
        ..Default::default()
    })
    .unwrap();
    rules["player_count"] = json!(2);
    let (_, token1) = guest_login(&addr, "مهران").await;
    let (_, token2) = guest_login(&addr, "سارا").await;
    let mut c1 = Client::connect(&addr, &token1).await;
    let mut c2 = Client::connect(&addr, &token2).await;
    for client in [&mut c1, &mut c2] {
        client
            .send(json!({
                "v":1,"type":"quick_match","game":"haft","rules":rules,
                // Long bot-fill timeout: the match must form from the
                // two humans alone, proving the queue seats 2.
                "bot_fill_timeout_ms":60000,"turn_timeout_ms":30000,
            }))
            .await;
    }
    // First state (kept in raw/last_state by recv) shows exactly 2 seats.
    let state1 = c1.recv_until(|m| m["type"] == "state").await;
    assert_eq!(state1["game"], "haft");
    let seats = state1["seats"].as_array().unwrap();
    assert_eq!(seats.len(), 2, "2-player room must seat 2: {state1}");
    assert!(seats.iter().all(|s| s["kind"] == "human"));
    // Re-queue the consumed state for auto_play via last_state replay:
    // auto_play only reads fresh frames, and the turn may be c1's with
    // no new frame coming, so nudge with resync for both clients.
    c1.send(json!({"v":1,"type":"resync"})).await;
    c2.send(json!({"v":1,"type":"resync"})).await;

    let (r1, r2) = tokio::join!(
        tokio::spawn(auto_play(c1, "haft")),
        tokio::spawn(auto_play(c2, "haft")),
    );
    let (view1, raw1, _c1) = r1.unwrap();
    let (view2, raw2, _c2) = r2.unwrap();
    assert!(!view1["winner"].is_null());
    assert!(!view2["winner"].is_null());
    assert_no_leakage(&raw1);
    assert_no_leakage(&raw2);
    for _ in 0..50 {
        if repo.match_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(repo.match_count(), 1);
}

fn shelem_new_match() -> (hokm_engine::shelem::State, Vec<hokm_engine::shelem::Event>) {
    hokm_engine::shelem::new_match(
        ShelemRuleSet {
            match_target_points: 330,
            ..Default::default()
        },
        FIXED_SEED,
    )
    .unwrap()
}

#[tokio::test]
async fn quick_match_fills_with_bots_after_timeout() {
    let (addr, _) = spawn_server().await;
    let (_, token1) = guest_login(&addr, "مهران").await;
    let (_, token2) = guest_login(&addr, "رضا").await;
    let mut c1 = Client::connect(&addr, &token1).await;
    let mut c2 = Client::connect(&addr, &token2).await;
    for client in [&mut c1, &mut c2] {
        client
            .send(json!({
                "v":1,"type":"quick_match","game":"hokm",
                "bot_fill_timeout_ms":300,"turn_timeout_ms":30000,
            }))
            .await;
    }
    let state1 = c1.recv_until(|m| m["type"] == "state").await;
    let state2 = c2.recv_until(|m| m["type"] == "state").await;
    assert_eq!(state1["game"], "hokm");
    assert_eq!(state2["game"], "hokm");
    let kinds: Vec<&str> = state1["seats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["kind"].as_str().unwrap())
        .collect();
    // Persona seats report "human" (audit 2026-12-24):
    // the wire must not leak which seats are bots.
    assert_eq!(kinds.iter().filter(|k| **k == "human").count(), 4);
    assert_eq!(kinds.iter().filter(|k| **k == "bot").count(), 0);
}

#[tokio::test]
async fn quick_match_single_human_fills_with_three_bots() {
    // No real player online: one human alone in the queue still
    // gets a match, with online bots in the other three seats.
    let (addr, _) = spawn_server().await;
    let (_, token) = guest_login(&addr, "مهران").await;
    let mut c = Client::connect(&addr, &token).await;
    c.send(json!({
        "v":1,"type":"quick_match","game":"hokm",
        "bot_fill_timeout_ms":300,"turn_timeout_ms":30000,
    }))
    .await;
    let state = c.recv_until(|m| m["type"] == "state").await;
    let kinds: Vec<&str> = state["seats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds.iter().filter(|k| **k == "human").count(), 4);
    assert_eq!(kinds.iter().filter(|k| **k == "bot").count(), 0);
}

#[tokio::test]
async fn queued_resync_and_reconnect_resend_queue_state() {
    // Waiting-room reconnect (owner 2026-12-18): resync while
    // queued must answer queue_state, and a fresh socket for the
    // same user must get it on attach, before bot fill starts.
    let (addr, _) = spawn_server().await;
    let (_, token) = guest_login(&addr, "مهران").await;
    let mut c = Client::connect(&addr, &token).await;
    c.send(json!({
        "v":1,"type":"quick_match","game":"shelem",
        "bot_fill_timeout_ms":8000,"turn_timeout_ms":30000,
    }))
    .await;
    let q = c.recv_until(|m| m["type"] == "queue_state").await;
    assert_eq!(q["game"], "shelem");
    c.send(json!({"v":1,"type":"resync"})).await;
    let q = c.recv_until(|m| m["type"] == "queue_state").await;
    assert_eq!(q["game"], "shelem");
    drop(c);
    let mut c2 = Client::connect(&addr, &token).await;
    let q = c2.recv_until(|m| m["type"] == "queue_state").await;
    assert_eq!(q["game"], "shelem");
    // Resent intent on the same server: already_in_room, and the
    // queue (with its bot-fill timer) is untouched.
    c2.send(json!({
        "v":1,"type":"quick_match","game":"shelem",
        "bot_fill_timeout_ms":300,"turn_timeout_ms":30000,
    }))
    .await;
    let err = c2.recv_until(|m| m["type"] == "error").await;
    assert_eq!(err["code"], "already_in_room");
}

#[tokio::test]
async fn room_errors_and_already_in_room() {
    let (addr, _) = spawn_server().await;
    let (_, token1) = guest_login(&addr, "مهران").await;
    let mut c1 = Client::connect(&addr, &token1).await;
    c1.send(json!({"v":1,"type":"join_room","code":"ZZZZZZ"}))
        .await;
    let err = c1.recv_until(|m| m["type"] == "error").await;
    assert_eq!(err["code"], "room_not_found");

    c1.send(json!({"v":1,"type":"create_room","game":"hokm"}))
        .await;
    c1.recv_until(|m| m["type"] == "room_state").await;
    c1.send(json!({"v":1,"type":"create_room","game":"shelem"}))
        .await;
    let err = c1.recv_until(|m| m["type"] == "error").await;
    assert_eq!(err["code"], "already_in_room");

    // Invalid rules are rejected before a room exists.
    let (_, token2) = guest_login(&addr, "سارا").await;
    let mut c2 = Client::connect(&addr, &token2).await;
    let bad_rules = serde_json::to_value(HokmRuleSet {
        kot_points: 0,
        ..Default::default()
    })
    .unwrap();
    c2.send(json!({"v":1,"type":"create_room","game":"hokm","rules":bad_rules}))
        .await;
    let err = c2.recv_until(|m| m["type"] == "error").await;
    assert_eq!(err["code"], "invalid_rules");
}

#[tokio::test]
async fn host_leaves_waiting_room_notifies_members() {
    let (addr, _) = spawn_server().await;
    let (_, token1) = guest_login(&addr, "مهران").await;
    let (_, token2) = guest_login(&addr, "سارا").await;
    let mut c1 = Client::connect(&addr, &token1).await;
    let mut c2 = Client::connect(&addr, &token2).await;
    c1.send(json!({"v":1,"type":"create_room","game":"hokm"}))
        .await;
    let room = c1.recv_until(|m| m["type"] == "room_state").await;
    let code = room["code"].as_str().unwrap().to_string();
    c2.send(json!({"v":1,"type":"join_room","code":code})).await;
    c2.recv_until(|m| m["type"] == "room_state").await;
    // Host disconnects from the waiting room: the remaining member
    // must be told the room closed, not left waiting forever.
    drop(c1);
    let err = c2
        .recv_until(|m| m["type"] == "error" && m["code"] == "host_left")
        .await;
    assert_eq!(err["code"], "host_left");
}

#[tokio::test]
async fn join_room_accepts_persian_digit_code() {
    let (addr, _) = spawn_server().await;
    let (_, token1) = guest_login(&addr, "مهران").await;
    let (_, token2) = guest_login(&addr, "سارا").await;
    let mut c1 = Client::connect(&addr, &token1).await;
    let mut c2 = Client::connect(&addr, &token2).await;
    c1.send(json!({"v":1,"type":"create_room","game":"hokm"}))
        .await;
    let room = c1.recv_until(|m| m["type"] == "room_state").await;
    let code = room["code"].as_str().unwrap().to_string();
    // Same code with its digits typed in Persian (۳/۹ …).
    let persian: String = code
        .chars()
        .map(|c| match c {
            '0'..='9' => char::from_u32('۰' as u32 + (c as u32 - '0' as u32)).unwrap(),
            c => c,
        })
        .collect();
    // A code may randomly contain no digit at all; then the
    // Persian form is identical and the join still must work.
    if code.chars().any(|c| c.is_ascii_digit()) {
        assert_ne!(persian, code);
    }
    c2.send(json!({"v":1,"type":"join_room","code":persian})).await;
    let joined = c2.recv_until(|m| m["type"] == "room_state").await;
    assert_eq!(joined["code"], code);
}

#[tokio::test]
async fn illegal_action_duplicate_seq_and_reconnect_resync() {
    let (addr, _) = spawn_server().await;
    let (_, token) = guest_login(&addr, "مهران").await;
    let mut client = Client::connect(&addr, &token).await;
    let rules = serde_json::to_value(HokmRuleSet {
        match_target_points: 3,
        ..Default::default()
    })
    .unwrap();
    client
        .send(json!({
            "v":1,"type":"create_room","game":"hokm","rules":rules,
            "bot_fill":true,"turn_timeout_ms":30000,
        }))
        .await;
    client.recv_until(|m| m["type"] == "room_state").await;
    client.send(json!({"v":1,"type":"start_room"})).await;
    let state = client.recv_until(|m| m["type"] == "state").await;
    let my_seat = state["your_seat"].as_u64().unwrap() as u8;

    // Illegal: play a card we do not hold (or any card in trump phase).
    let own: HashSet<String> = {
        let mut set = HashSet::new();
        collect_cards(&state["view"]["own_hand"], &mut set);
        set
    };
    let foreign = hokm_engine::card::full_deck()
        .into_iter()
        .find(|c| {
            !own.contains(&format!(
                "{}-{}",
                serde_json::to_value(c.suit).unwrap().as_str().unwrap(),
                serde_json::to_value(c.rank).unwrap().as_str().unwrap()
            ))
        })
        .unwrap();
    client
        .act(json!({"kind":"play_card","card":serde_json::to_value(foreign).unwrap()}))
        .await;
    let err = client.recv_until(|m| m["type"] == "error").await;
    assert_eq!(err["code"], "illegal_action");

    // Wait for my turn, act legally, then resend the same seq: duplicate.
    // (Check the already-received state first: if I am حاکم, no new
    // state arrives until I choose حکم.)
    let mut acted_seq = None;
    let mut acted_intent = None;
    let mut last_state = client.last_state.take();
    while acted_seq.is_none() {
        let msg = match last_state.take() {
            Some(msg) => msg,
            None => client.recv().await,
        };
        if msg["type"] != "state" {
            continue;
        }
        let view: PlayerView = serde_json::from_value(msg["view"].clone()).unwrap();
        let my_turn = match &view.phase {
            ViewPhase::TrumpSelection => view.hakem == view.seat,
            ViewPhase::Playing { turn, .. } => *turn == view.seat,
            ViewPhase::MatchEnd { .. } => panic!("match ended before my turn"),
        };
        if my_turn {
            let intent = hokm_intent(choose_action(&view).unwrap());
            acted_intent = Some(intent.clone());
            acted_seq = Some(client.act(intent).await);
        }
    }
    let seq = acted_seq.unwrap();
    let ack = client
        .recv_until(|m| m["type"] == "ack" && m["seq"].as_u64() == Some(seq))
        .await;
    assert_eq!(ack["duplicate"], false);
    client
        .send(json!({"v":1,"type":"action","seq":seq,"action":acted_intent.unwrap()}))
        .await;
    let ack = client
        .recv_until(|m| m["type"] == "ack" && m["seq"].as_u64() == Some(seq))
        .await;
    assert_eq!(
        ack["duplicate"], true,
        "duplicate seq must be a no-op re-ack"
    );

    // Disconnect + reconnect with the same token: full resync, same seat.
    drop(client);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut client = Client::connect(&addr, &token).await;
    let state = client.recv_until(|m| m["type"] == "state").await;
    assert_eq!(state["your_seat"].as_u64().unwrap() as u8, my_seat);
    assert_no_leakage(&client.raw);
}

#[tokio::test]
async fn turn_timeout_auto_plays() {
    let (addr, _) =
        spawn_server_with_turn_timeout(Duration::from_millis(300)).await;
    let (_, token) = guest_login(&addr, "مهران").await;
    let mut client = Client::connect(&addr, &token).await;
    client
        .send(json!({
            "v":1,"type":"create_room","game":"hokm",
            "bot_fill":true,"turn_timeout_ms":300,
        }))
        .await;
    client.recv_until(|m| m["type"] == "room_state").await;
    client.send(json!({"v":1,"type":"start_room"})).await;

    // Never act: the server must auto-play my seat on timeout.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no auto-play observed"
        );
        let msg = client.recv().await;
        if msg["type"] != "state" {
            continue;
        }
        let my_seat = msg["your_seat"].as_u64().unwrap();
        let events = msg["events"].as_array().cloned().unwrap_or_default();
        let auto_played = events.iter().any(|e| {
            (e.get("CardPlayed").is_some() || e.get("TrumpChosen").is_some())
                && (e["CardPlayed"]["seat"].as_u64() == Some(my_seat)
                    || e["TrumpChosen"]["seat"].as_u64() == Some(my_seat))
        });
        if auto_played {
            break;
        }
    }
}

#[tokio::test]
async fn chat_relay_filter_quick_phrase_mute_report_and_rate_limit() {
    let (addr, repo) = spawn_server().await;
    let rules = serde_json::to_value(HokmRuleSet {
        match_target_points: 3,
        ..Default::default()
    })
    .unwrap();
    let (mut c1, mut c2) = create_and_join(&addr, "hokm", rules, 30_000).await;

    // Free text relayed with profanity filtered, sender seat/name attached.
    c1.send(json!({"v":1,"type":"chat","text":"سلام fuck یار"}))
        .await;
    let chat = c2.recv_until(|m| m["type"] == "chat").await;
    assert_eq!(chat["seat"], 0);
    assert_eq!(chat["display_name"], "مهران");
    assert_eq!(chat["kind"], "text");
    assert_eq!(chat["text"], "سلام *** یار");
    assert_no_leakage(&c2.raw);

    // Preset quick phrase relayed with canonical text.
    c2.send(json!({"v":1,"type":"quick_chat","phrase_id":"kot"}))
        .await;
    let chat = c1
        .recv_until(|m| m["type"] == "chat" && m["kind"] == "quick")
        .await;
    assert_eq!(chat["phrase_id"], "kot");
    assert!(chat["text"].as_str().unwrap().contains("کوت"));

    // Report stored via repository + acked.
    c2.send(json!({"v":1,"type":"report","seat":0,"reason":"بددهنی"}))
        .await;
    c2.recv_until(|m| m["type"] == "report_ack").await;
    assert_eq!(repo.report_count(), 1);

    // In-match chat via table actor; mute suppresses relay to the muter.
    c1.send(json!({"v":1,"type":"start_room"})).await;
    c1.recv_until(|m| m["type"] == "state").await;
    c2.recv_until(|m| m["type"] == "state").await;
    c2.send(json!({"v":1,"type":"mute","seat":0,"muted":true}))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    c1.send(json!({"v":1,"type":"chat","text":"این پیام نباید برسد"}))
        .await;
    // Sender still gets their own relay.
    c1.recv_until(|m| m["type"] == "chat" && m["text"] == "این پیام نباید برسد")
        .await;
    // Muter does not: ping/pong acts as a barrier.
    c2.send(json!({"v":1,"type":"ping"})).await;
    loop {
        let msg = c2.recv().await;
        assert!(
            !(msg["type"] == "chat" && msg["text"] == "این پیام نباید برسد"),
            "muted chat was relayed"
        );
        if msg["type"] == "pong" {
            break;
        }
    }

    // Chat rate limit: burst beyond the bucket is rejected.
    for i in 0..12 {
        c1.send(json!({"v":1,"type":"chat","text":format!("پیام {i}")}))
            .await;
    }
    let err = c1
        .recv_until(|m| m["type"] == "error" && m["code"] == "rate_limited")
        .await;
    assert_eq!(err["code"], "rate_limited");
}

/// Raises a user to XP level 3 by recording match wins
/// (chat posting gate, owner 2026-12-27).
async fn raise_to_level3(repo: &Arc<InMemoryRepo>, id: &str) {
    let uid: uuid::Uuid = id.parse().unwrap();
    for _ in 0..40 {
        if repo.rating(uid).await.unwrap().level() >= 3 { return; }
        repo.apply_match_rating(uuid::Uuid::new_v4(),
            &json!([id, "bot", "bot", "bot"]), 0).await.unwrap();
    }
    panic!("could not raise {id} to level 3");
}

#[tokio::test]
async fn lobby_chat_friends_and_invite() {
    let (addr, repo) = spawn_server().await;
    let (id1, tok1) = guest_login(&addr, "علی").await;
    let (id2, tok2) = guest_login(&addr, "رضا").await;
        register_username(&addr, &tok1, "ali_test").await;
    register_username(&addr, &tok2, "reza_test").await;
    raise_to_level3(&repo, &id1).await;
    raise_to_level3(&repo, &id2).await;
let mut c1 = Client::connect(&addr, &tok1).await;
    let mut c2 = Client::connect(&addr, &tok2).await;
    c1.send(json!({"v":1,"type":"lobby_join"})).await;
    c2.send(json!({"v":1,"type":"lobby_join"})).await;
    // Presence lists both humans plus whichever personas are
    // in their online hours right now (rotating presence).
    let presence = c1
        .recv_until(|m| {
            m["type"] == "lobby_presence"
                && m["users"]
                    .as_array()
                    .map(|u| {
                        u.iter().any(|x| x["user_id"] == id1.as_str())
                            && u.iter().any(|x| x["user_id"] == id2.as_str())
                    })
                    .unwrap_or(false)
        })
        .await;
    assert!(presence["users"].as_array().unwrap().len() >= 2);
    assert!(presence["online_count"].as_u64().unwrap() >= 2);
    // Filtered lobby chat reaches the other member.
    c1.send(json!({"v":1,"type":"lobby_chat","text":"سلام fuck"}))
        .await;
    let msg = c2.recv_until(|m| m["type"] == "lobby_chat").await;
    assert_eq!(msg["display_name"], "علی");
    assert!(msg["text"].as_str().unwrap().contains("***"));
    // Friend request -> accept -> both lists show each other online.
    c1.send(json!({"v":1,"type":"friend_request","user_id":id2}))
        .await;
    let req = c2
        .recv_until(|m| m["type"] == "friend_request_received")
        .await;
    assert_eq!(req["from"]["user_id"], id1.as_str());
    c2.send(json!({"v":1,"type":"friend_accept","user_id":id1}))
        .await;
    let list = c1
        .recv_until(|m| {
            m["type"] == "friend_list" && m["friends"].as_array().map(|f| f.len()).unwrap_or(0) == 1
        })
        .await;
    assert_eq!(list["friends"][0]["online"], true);
    // Invite needs a waiting room code.
    c1.send(json!({"v":1,"type":"create_room","game":"hokm"}))
        .await;
    let room = c1.recv_until(|m| m["type"] == "room_state").await;
    let code = room["code"].as_str().unwrap().to_string();
    c1.send(json!({"v":1,"type":"game_invite","user_id":id2}))
        .await;
    let invite = c2.recv_until(|m| m["type"] == "game_invite").await;
    assert_eq!(invite["code"], code.as_str());
    // Mute stops lobby messages for the muter.
    c2.send(json!({"v":1,"type":"lobby_mute","user_id":id1,"muted":true}))
        .await;
    c2.send(json!({"v":1,"type":"lobby_report","user_id":id1,"reason":"spam"}))
        .await;
    let ack = c2.recv_until(|m| m["type"] == "report_ack").await;
    assert_eq!(ack["type"], "report_ack");
}

#[tokio::test]
async fn lobby_cooldown_and_public_invite_join() {
    let (addr, repo) = spawn_server().await;
    let (id1, tok1) = guest_login(&addr, "علی").await;
    let (id2, tok2) = guest_login(&addr, "رضا").await;
    raise_to_level3(&repo, &id1).await;
    raise_to_level3(&repo, &id2).await;
        register_username(&addr, &tok1, "ali_cool").await;
    register_username(&addr, &tok2, "reza_cool").await;
let mut c1 = Client::connect(&addr, &tok1).await;
    let mut c2 = Client::connect(&addr, &tok2).await;
    c1.send(json!({"v":1,"type":"lobby_join"})).await;
    c2.send(json!({"v":1,"type":"lobby_join"})).await;
    // First lobby message passes; the next one inside 30s is refused
    // with a clear Persian wait message.
    c1.send(json!({"v":1,"type":"lobby_chat","text":"سلام"})).await;
    c2.recv_until(|m| m["type"] == "lobby_chat").await;
    c1.send(json!({"v":1,"type":"lobby_chat","text":"دوباره"})).await;
    let err = c1.recv_until(|m| m["type"] == "error").await;
    assert_eq!(err["code"], "rate_limited");
    assert!(err["message_fa"].as_str().unwrap().contains("ثانیه صبر کن"));
    // The other user (own cooldown) invites the whole lobby: a room
    // is created and the invite carries its join code + game.
    c2.send(json!({"v":1,"type":"lobby_invite","game":"shelem"})).await;
    let invite = c1.recv_until(|m| m["type"] == "lobby_invite").await;
    assert_eq!(invite["game"], "shelem");
    let code = invite["code"].as_str().unwrap().to_string();
    assert!(!code.is_empty());
    // One-tap join with that code seats the invitee in the room.
    c1.send(json!({"v":1,"type":"join_room","code":code})).await;
    let room = c1.recv_until(|m| m["type"] == "room_state").await;
    let humans = room["seats"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["kind"] == "human")
        .count();
    assert_eq!(humans, 2);
}

#[tokio::test]
async fn lobby_history_replays_on_rejoin_for_resync() {
    let (addr, repo) = spawn_server().await;
    let (id1, tok1) = guest_login(&addr, "علی").await;
    let (id2, tok2) = guest_login(&addr, "رضا").await;
    raise_to_level3(&repo, &id1).await;
    raise_to_level3(&repo, &id2).await;
        register_username(&addr, &tok1, "ali_hist").await;
    register_username(&addr, &tok2, "reza_hist").await;
let mut c1 = Client::connect(&addr, &tok1).await;
    let mut c2 = Client::connect(&addr, &tok2).await;
    c1.send(json!({"v":1,"type":"lobby_join"})).await;
    c2.send(json!({"v":1,"type":"lobby_join"})).await;
    c1.send(json!({"v":1,"type":"lobby_chat","text":"سلام"})).await;
    let live = c2.recv_until(|m| m["type"] == "lobby_chat").await;
    let live_id = live["id"].as_u64().expect("lobby message id");
    assert!(live_id > 0);
    // A user who was away (another app / reconnect) joins after
    // the fact and gets the recent history replayed with the
    // same id, so the client can resync without duplicates.
    let (id3, tok3) = guest_login(&addr, "سارا").await;
    raise_to_level3(&repo, &id3).await;
    let mut c3 = Client::connect(&addr, &tok3).await;
    c3.send(json!({"v":1,"type":"lobby_join"})).await;
    let replay = c3.recv_until(|m| m["type"] == "lobby_chat").await;
    assert_eq!(replay["id"].as_u64().unwrap(), live_id);
    assert_eq!(replay["text"], "سلام");
}

/// Owner 2026-12-27: public chat is open by default, gated at
/// XP level 3 for joining/reading/posting/inviting; the env kill switch
/// still closes it completely when explicitly off.
#[tokio::test]
async fn public_chat_kill_switch_still_closes() {
    assert!(ServerConfig::default().public_chat_enabled);
    let (addr, _) = spawn_server_with_public_chat(false).await;
    let (id1, tok1) = guest_login(&addr, "علی").await;
    let (id2, tok2) = guest_login(&addr, "رضا").await;
    register_username(&addr, &tok1, "ali_closed").await;
    register_username(&addr, &tok2, "reza_closed").await;
    let mut c1 = Client::connect(&addr, &tok1).await;
    let mut c2 = Client::connect(&addr, &tok2).await;
    for msg in [
        json!({"v":1,"type":"lobby_join"}),
        json!({"v":1,"type":"lobby_chat","text":"سلام"}),
        json!({"v":1,"type":"lobby_invite","game":"hokm"}),
    ] {
        c1.send(msg).await;
        let err = c1
            .recv_until(|m| m["type"] == "error" && m["code"] == "public_chat_closed")
            .await;
        assert!(err["message_fa"].as_str().unwrap().contains("بسته"));
    }
    // Nothing was relayed to the other user.
    c2.send(json!({"v":1,"type":"ping"})).await;
    loop {
        let msg = c2.recv().await;
        assert!(
            msg["type"] != "lobby_chat" && msg["type"] != "lobby_invite",
            "closed public chat relayed: {msg}"
        );
        if msg["type"] == "pong" {
            break;
        }
    }
    // Friend requests still work while public chat is closed.
    c1.send(json!({"v":1,"type":"friend_request","user_id":id2}))
        .await;
    let req = c2
        .recv_until(|m| m["type"] == "friend_request_received")
        .await;
    assert_eq!(req["from"]["user_id"], id1.as_str());
}

/// Owner 2026-12-27 («چت رو فعال کن ولی وقتی که از یه سطحی عبور
/// کرد کاربر» — level 3, no read below it): level 1 cannot join, read,
/// post or invite; level 3 can read and post.
#[tokio::test]
async fn public_chat_locked_below_level_3() {
    let (addr, repo) = spawn_server().await;
    let (id1, tok1) = guest_login(&addr, "علی").await;
    let (id2, tok2) = guest_login(&addr, "رضا").await;
    register_username(&addr, &tok1, "ali_lvl").await;
    register_username(&addr, &tok2, "reza_lvl").await;
    raise_to_level3(&repo, &id2).await;
    let mut c1 = Client::connect(&addr, &tok1).await;
    let mut c2 = Client::connect(&addr, &tok2).await;
    // Below level 3: joining (reading history/live) is refused too.
    c1.send(json!({"v":1,"type":"lobby_join"})).await;
    let err = c1
        .recv_until(|m| m["type"] == "error" && m["code"] == "chat_level_required")
        .await;
    assert!(err["message_fa"].as_str().unwrap().contains("سطح ۳"));
    c2.send(json!({"v":1,"type":"lobby_join"})).await;
    // Posting and inviting are refused for level 1 as well.
    for msg in [
        json!({"v":1,"type":"lobby_chat","text":"سلام"}),
        json!({"v":1,"type":"lobby_invite","game":"hokm"}),
    ] {
        c1.send(msg).await;
        let err = c1
            .recv_until(|m| m["type"] == "error" && m["code"] == "chat_level_required")
            .await;
        assert!(err["message_fa"].as_str().unwrap().contains("سطح ۳"));
    }
    // Level 3 posts and receives own message; level 1 gets nothing.
    c2.send(json!({"v":1,"type":"lobby_chat","text":"سلام بچه‌ها"})).await;
    let msg = c2.recv_until(|m| m["type"] == "lobby_chat").await;
    assert_eq!(msg["text"], "سلام بچه‌ها");
    let leaked = c1.recv_timeout(Duration::from_millis(700)).await;
    assert!(
        leaked.map_or(true, |m| m["type"] != "lobby_chat"),
        "level 1 must not receive public chat"
    );
}

/// Owner 2026-12-27 timer rule, all three online games: each
/// light is 15s (300ms here), expiry 1 = warning/light off,
/// expiry 2 = warning/light off, expiry 3 = thrown out of the
/// room completely (no spectator seat, bot owns the seat).
/// Also the chosen online target reaches the client.
#[tokio::test]
async fn turn_timer_three_lights_then_removed_all_games() {
    for (game, rules, target) in [
        (
            "hokm",
            serde_json::to_value(HokmRuleSet {
                match_target_points: 3,
                ..Default::default()
            })
            .unwrap(),
            3u64,
        ),
        (
            "shelem",
            serde_json::to_value(ShelemRuleSet {
                match_target_points: 330,
                ..Default::default()
            })
            .unwrap(),
            330,
        ),
        (
            "haft",
            serde_json::to_value(HaftVaChaharRuleSet {
                match_target_points: 62,
                ..Default::default()
            })
            .unwrap(),
            62,
        ),
    ] {
        let (addr, _) =
            spawn_server_with_turn_timeout(Duration::from_millis(300)).await;
        let (_, token) = guest_login(&addr, "مهران").await;
        let mut client = Client::connect(&addr, &token).await;
        client
            .send(json!({
                "v":1,"type":"create_room","game":game,"rules":rules,
                "bot_fill":true,"turn_timeout_ms":300,
            }))
            .await;
        client.recv_until(|m| m["type"] == "room_state").await;
        client.send(json!({"v":1,"type":"start_room"})).await;

        // Never act. Watch warnings climb 1 -> 2, then the
        // third expiry removes us from the room. Confirm the
        // chosen target is in every state view meanwhile.
        let mut saw_warnings: Vec<u64> = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{game}: never removed; warnings seen {saw_warnings:?}"
            );
            let msg = client.recv().await;
            if msg["type"] == "error" && msg["code"] == "removed_from_room" {
                break;
            }
            if msg["type"] != "state" {
                continue;
            }
            assert_eq!(
                msg["view"]["rules"]["match_target_points"].as_u64(),
                Some(target),
                "{game}: chosen target must reach the client"
            );
            let my_seat = msg["your_seat"].as_u64().unwrap() as usize;
            let warnings = msg["seats"][my_seat]["warnings"].as_u64().unwrap_or(0);
            if saw_warnings.last() != Some(&warnings) && warnings > 0 {
                saw_warnings.push(warnings);
            }
            // Every other seat keeps all three lights:
            // warnings stay 0 (personas report kind "human",
            // audit 2026-12-24, so check by seat, not kind).
            for seat in msg["seats"].as_array().unwrap() {
                if seat["seat"].as_u64() != Some(my_seat as u64) {
                    assert_eq!(seat["warnings"].as_u64().unwrap_or(0), 0);
                }
            }
            assert_ne!(
                msg["spectator"].as_bool(),
                Some(true),
                "{game}: no spectator seat under the new rule"
            );
        }
        assert_eq!(saw_warnings, vec![1, 2], "{game}: light sequence");

        // Removed: no seat anymore — moves are rejected as
        // not_in_room and no further state/chat reaches us.
        // (Registry cleanup is async; retry briefly.)
        let mut saw_not_in_room = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline && !saw_not_in_room {
            client
                .act(json!({"kind":"play_card","card":{"suit":"Spades","rank":"Ace"}}))
                .await;
            let msg = tokio::time::timeout(Duration::from_secs(3), client.recv()).await;
            let Ok(msg) = msg else { continue };
            assert_ne!(msg["type"], "state", "{game}: removed player gets no state");
            assert_ne!(msg["type"], "chat", "{game}: removed player gets no chat");
            if msg["type"] == "error" && msg["code"] == "not_in_room" {
                saw_not_in_room = true;
            }
        }
        assert!(saw_not_in_room, "{game}: removed move rejected");
    }
}

/// Owner 2026-12-18: leaving to another app pauses the match —
/// no bot moves, no turn advance, no timer expiry while away,
/// and a background resync must not unpause it.
#[tokio::test]
async fn away_pauses_match_and_resync_does_not_unpause() {
    let (addr, _) = spawn_server().await;
    let (_, token) = guest_login(&addr, "مهران").await;
    let mut client = Client::connect(&addr, &token).await;
    client
        .send(json!({
            "v":1,"type":"create_room","game":"hokm",
            "bot_fill":true,"turn_timeout_ms":300,
        }))
        .await;
    client.recv_until(|m| m["type"] == "room_state").await;
    client.send(json!({"v":1,"type":"start_room"})).await;
    client.recv_until(|m| m["type"] == "state").await;
    // Go to another app, then (buggy old client) resync in the
    // background: the match must stay paused either way.
    client
        .send(json!({"v":1,"type":"presence","away":true}))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    client.send(json!({"v":1,"type":"resync"})).await;
    let mut states = 0;
    let until = tokio::time::Instant::now() + Duration::from_millis(1600);
    while tokio::time::Instant::now() < until {
        let msg = tokio::time::timeout(Duration::from_millis(400), client.recv()).await;
        let Ok(msg) = msg else { continue };
        if msg["type"] == "state" {
            states += 1;
            let events = msg["events"].as_array().cloned().unwrap_or_default();
            assert!(
                events.is_empty(),
                "no move may happen while the user is away: {events:?}"
            );
            assert_ne!(msg["spectator"].as_bool(), Some(true));
            let my_seat = msg["your_seat"].as_u64().unwrap() as usize;
            assert_eq!(
                msg["seats"][my_seat]["warnings"].as_u64().unwrap_or(0),
                0,
                "timer must not expire while away"
            );
        }
    }
    assert!(states >= 1, "resync still answers with state");
    // Return: presence false resumes (state flows again).
    client
        .send(json!({"v":1,"type":"presence","away":false}))
        .await;
    client.recv_until(|m| m["type"] == "state").await;
}

/// Owner 2026-12-18: voluntary exit mid-match, all three
/// games — bot takes the seat, the leaver cannot re-enter the
/// same match, and play continues for the rest.
#[tokio::test]
async fn voluntary_leave_bot_takes_seat_no_reentry_all_games() {
    for game in ["hokm", "shelem", "haft"] {
        let (addr, _) =
            spawn_server_with_turn_timeout(Duration::from_millis(1_500)).await;
        // Short online targets only (long defaults are rejected).
        let rules = match game {
            "hokm" => serde_json::to_value(HokmRuleSet {
                match_target_points: 3,
                ..Default::default()
            })
            .unwrap(),
            "shelem" => serde_json::to_value(ShelemRuleSet {
                match_target_points: 330,
                ..Default::default()
            })
            .unwrap(),
            _ => serde_json::to_value(HaftVaChaharRuleSet {
                match_target_points: 62,
                ..Default::default()
            })
            .unwrap(),
        };
        let (mut c1, mut c2) = create_and_join(&addr, game, rules, 1_500).await;
        c1.send(json!({"v":1,"type":"start_room"})).await;
        let state = c1.recv_until(|m| m["type"] == "state").await;
        let my_seat = state["your_seat"].as_u64().unwrap() as usize;
        c2.recv_until(|m| m["type"] == "state").await;

        // c1 leaves voluntarily mid-match.
        c1.send(json!({"v":1,"type":"leave_room"})).await;

        // The rest see a persona in the seat (kind "human",
        // lights lit — indistinguishable, audit 2026-12-24)
        // and the match keeps moving without c1.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
        let mut saw_departed_seat = false;
        let mut saw_progress = false;
        while tokio::time::Instant::now() < deadline && !(saw_departed_seat && saw_progress) {
            let msg = c2.recv().await;
            if msg["type"] != "state" {
                continue;
            }
            if msg["seats"][my_seat]["kind"] == "human"
                && msg["seats"][my_seat]["warnings"].as_u64() == Some(0)
                && msg["seats"][my_seat]["afk"].as_bool() == Some(false)
                && msg["seats"][my_seat]["display_name"].as_str()
                    != Some("مهران")
            {
                saw_departed_seat = true;
            }
            if !msg["events"].as_array().map(|e| e.is_empty()).unwrap_or(true) {
                saw_progress = true;
            }
        }
        assert!(saw_departed_seat, "{game}: departed seat persona-filled");
        assert!(saw_progress, "{game}: match continues after leave");

        // Re-entering the same match is refused.
        // (Room code was in c1's room_state; fetch via a fresh
        // join attempt is impossible without it, so assert the
        // seat is gone: actions now fail as not-in-room.)
        c1.act(json!({"kind":"pass"})).await;
        let err = c1
            .recv_until(|m| m["type"] == "error")
            .await;
        assert!(
            err["code"] == "not_in_room" || err["code"] == "already_left",
            "{game}: leaver has no seat anymore: {err}"
        );
    }
}

/// Old socket dropping after a reconnect must not cut the
/// healthy seat; its queued action must not land either.
/// شاهی frames: server balance on connect and after entry.
#[tokio::test]
async fn old_socket_drop_keeps_new_seat_and_wallet_syncs() {
    let (addr, _) = spawn_server().await;
    let (_, token) = guest_login(&addr, "مهران").await;
    let mut old = Client::connect(&addr, &token).await;
    // Wallet sync on connect: starter balance from the server.
    let wallet = old.recv_until(|m| m["type"] == "wallet").await;
    assert_eq!(wallet["balance_shahi"], 200);
    old.send(json!({
        "v":1,"type":"create_room","game":"hokm","bot_fill":true,
    }))
    .await;
    old.recv_until(|m| m["type"] == "room_state").await;
    old.send(json!({"v":1,"type":"start_room"})).await;
    let state = old.recv_until(|m| m["type"] == "state").await;
    let my_seat = state["your_seat"].as_u64().unwrap() as usize;
    // Entry debit sync: 200 - 50.
    let wallet = old
        .recv_until(|m| m["type"] == "wallet" && m["balance_shahi"] == 150)
        .await;
    assert_eq!(wallet["balance_shahi"], 150);

    // Reconnect on a new socket while the old one is still open.
    let mut new = Client::connect(&addr, &token).await;
    new.recv_until(|m| m["type"] == "state").await;
    // Stale action from the old socket: must not be acked/applied.
    old.send(json!({
        "v":1,"type":"action","seq":999,
        "action":{"kind":"play_card","card":{"suit":"Spades","rank":"Ace"}},
    }))
    .await;
    // Old socket finally drops.
    drop(old);
    tokio::time::sleep(Duration::from_millis(400)).await;
    new.send(json!({"v":1,"type":"resync"})).await;
    let state = new.recv_until(|m| m["type"] == "state").await;
    assert_eq!(state["your_seat"].as_u64().unwrap() as usize, my_seat);
    assert_eq!(
        state["seats"][my_seat]["connected"], true,
        "old socket drop must not disconnect the healthy seat"
    );
    assert_eq!(state["seats"][my_seat]["warnings"], 0);
    assert!(
        !new.raw.iter().any(|f| f.contains("\"seq\":999")),
        "stale action must not be acked on the new socket"
    );
}

/// Disconnect in the quick-match queue must not seat a dead
/// player when another player's bot-fill timer fires; and an
/// explicit join-by-code supersedes a queue entry.
#[tokio::test]
async fn queue_disconnect_no_dead_seat_and_join_code_supersedes_queue() {
    let (addr, _) = spawn_server().await;
    // Join-by-code after queueing (previous game/queue left behind).
    let (_, host_token) = guest_login(&addr, "میزبان").await;
    let mut host = Client::connect(&addr, &host_token).await;
    host.send(json!({"v":1,"type":"create_room","game":"hokm"})).await;
    let room = host.recv_until(|m| m["type"] == "room_state").await;
    let code = room["code"].as_str().unwrap().to_string();
    let (_, guest_token) = guest_login(&addr, "مهمان").await;
    let mut guest = Client::connect(&addr, &guest_token).await;
    guest
        .send(json!({
            "v":1,"type":"quick_match","game":"shelem","bot_fill_timeout_ms":8000,
        }))
        .await;
    guest.recv_until(|m| m["type"] == "queue_state").await;
    guest
        .send(json!({"v":1,"type":"join_room","code":code}))
        .await;
    let room = guest.recv_until(|m| m["type"] == "room_state").await;
    assert_eq!(room["your_seat"], 1, "join by code after queueing seats the guest");

    // Dead queue entry: c1 queues and drops; c2's bot-fill must
    // seat c2 with bots only, never the dead c1.
    let (_, token1) = guest_login(&addr, "قطع‌شده").await;
    let mut c1 = Client::connect(&addr, &token1).await;
    c1.send(json!({
        "v":1,"type":"quick_match","game":"hokm","bot_fill_timeout_ms":8000,
    }))
    .await;
    c1.recv_until(|m| m["type"] == "queue_state").await;
    drop(c1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, token2) = guest_login(&addr, "رضا").await;
    let mut c2 = Client::connect(&addr, &token2).await;
    c2.send(json!({
        "v":1,"type":"quick_match","game":"hokm","bot_fill_timeout_ms":300,
    }))
    .await;
    let state = c2.recv_until(|m| m["type"] == "state").await;
    // Persona seats report kind "human" (audit 2026-12-24),
    // so check by name: only رضا is a real seated human.
    let seated_names: Vec<&str> = state["seats"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["display_name"].as_str())
        .collect();
    assert!(
        seated_names.contains(&"رضا")
            && !seated_names.contains(&"قطع‌شده"),
        "dead queue entry must not be seated: {state}"
    );
    // The dropped user can start fresh after reconnecting.
    let mut c1 = Client::connect(&addr, &token1).await;
    c1.send(json!({"v":1,"type":"create_room","game":"hokm"})).await;
    let room = c1.recv_until(|m| m["type"] == "room_state").await;
    assert_eq!(room["your_seat"], 0);
}

/// Match end pushes the server شاهی balance (prize credited
/// server-side; the client never adds it locally). Four humans
/// so no persona think-delay slows the match.
#[tokio::test]
async fn wallet_sync_after_match_end() {
    let (addr, _) = spawn_server().await;
    let mut clients = Vec::new();
    for name in ["مهران", "سارا", "رضا", "مریم"] {
        let (_, token) = guest_login(&addr, name).await;
        clients.push(Client::connect(&addr, &token).await);
    }
    clients[0]
        .send(json!({
            "v":1,"type":"create_room","game":"hokm","bot_fill":false,
            "rules":{"match_target_points":3,"player_count":4,"stake_entry":50},
        }))
        .await;
    let room = clients[0].recv_until(|m| m["type"] == "room_state").await;
    let code = room["code"].as_str().unwrap().to_string();
    for client in clients.iter_mut().skip(1) {
        client
            .send(json!({"v":1,"type":"join_room","code":code}))
            .await;
        client.recv_until(|m| m["type"] == "room_state").await;
    }
    // Fourth join fills the room and starts the match.
    let mut handles = Vec::new();
    for client in clients {
        handles.push(tokio::spawn(auto_play(client, "hokm")));
    }
    let mut first = None;
    for handle in handles {
        let (view, _raw, client) = handle.await.unwrap();
        assert!(view["phase"].get("MatchEnd").is_some());
        if first.is_none() {
            first = Some(client);
        }
    }
    let mut client = first.unwrap();
    // 200 starter - 50 entry = 150 on a loss, +100 prize = 250
    // on a win; either way the server pushes the final balance.
    let wallet = client.recv_until(|m| m["type"] == "wallet").await;
    let balance = wallet["balance_shahi"].as_i64().unwrap();
    assert!(
        balance == 150 || balance == 250,
        "final server balance pushed after match end: {balance}"
    );
}

/// Audit 2026-12-27: presence away in the waiting room must
/// not be lost when the host starts: the match starts paused,
/// no bot moves and no light burns until the player returns.
#[tokio::test]
async fn waiting_room_away_starts_paused() {
    let (addr, _) = spawn_server_with_turn_timeout(Duration::from_millis(300)).await;
    let rules = serde_json::to_value(HokmRuleSet {
        match_target_points: 3,
        ..Default::default()
    })
    .unwrap();
    let (mut c1, mut c2) = create_and_join(&addr, "hokm", rules, 300).await;
    c2.send(json!({"v":1,"type":"presence","away":true})).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    c1.send(json!({"v":1,"type":"start_room"})).await;
    let state = c1.recv_until(|m| m["type"] == "state").await;
    assert!(state["turn_deadline_ms"].is_null(), "paused at start: {state}");
    let until = tokio::time::Instant::now() + Duration::from_millis(1000);
    while tokio::time::Instant::now() < until {
        let msg = tokio::time::timeout(Duration::from_millis(300), c1.recv()).await;
        let Ok(msg) = msg else { continue };
        if msg["type"] == "state" {
            assert!(
                msg["events"].as_array().map_or(true, |e| e.is_empty()),
                "no bot move while guest away: {msg}"
            );
            assert_eq!(msg["seats"][1]["warnings"], 0, "no light burns while away");
            assert!(msg["turn_deadline_ms"].is_null(), "still paused: {msg}");
        }
    }
    c2.send(json!({"v":1,"type":"presence","away":false})).await;
    let state = c1
        .recv_until(|m| m["type"] == "state" && !m["turn_deadline_ms"].is_null())
        .await;
    assert_eq!(state["seats"][1]["connected"], true);
}

/// Audit 2026-12-27: presence away in the quick-match queue
/// carries into the formed match (paused, no lights burned).
#[tokio::test]
async fn queue_away_starts_paused() {
    let (addr, _) = spawn_server_with_turn_timeout(Duration::from_millis(300)).await;
    let (_, token) = guest_login(&addr, "مهران").await;
    let mut client = Client::connect(&addr, &token).await;
    client
        .send(json!({"v":1,"type":"quick_match","game":"hokm","bot_fill_timeout_ms":300}))
        .await;
    client
        .send(json!({"v":1,"type":"presence","away":true}))
        .await;
    let state = client.recv_until(|m| m["type"] == "state").await;
    let my_seat = state["your_seat"].as_u64().unwrap() as usize;
    assert!(state["turn_deadline_ms"].is_null(), "paused at start: {state}");
    let until = tokio::time::Instant::now() + Duration::from_millis(800);
    while tokio::time::Instant::now() < until {
        let msg = tokio::time::timeout(Duration::from_millis(300), client.recv()).await;
        let Ok(msg) = msg else { continue };
        if msg["type"] == "state" {
            assert!(
                msg["events"].as_array().map_or(true, |e| e.is_empty()),
                "no bot move while away: {msg}"
            );
            assert_eq!(msg["seats"][my_seat]["warnings"], 0);
        }
        assert_ne!(msg["code"], "turn_warning", "no light burns while away");
    }
    client
        .send(json!({"v":1,"type":"presence","away":false}))
        .await;
    client
        .recv_until(|m| m["type"] == "state" && !m["turn_deadline_ms"].is_null())
        .await;
}

/// Audit 2026-12-27: disconnect + socket reconnect while the
/// app is still in another app keeps the ORIGINAL 90s
/// deadline (1.2s here): removal lands on that deadline with
/// no turn warnings, not a restarted window / burned lights.
#[tokio::test]
async fn reconnect_while_away_keeps_original_deadline() {
    let (addr, _) = spawn_server_with_windows(
        Duration::from_millis(300),
        Duration::from_millis(1200),
    )
    .await;
    let (_, token) = guest_login(&addr, "مهران").await;
    let mut client = Client::connect(&addr, &token).await;
    client
        .send(json!({"v":1,"type":"create_room","game":"hokm","bot_fill":true}))
        .await;
    client.recv_until(|m| m["type"] == "room_state").await;
    client.send(json!({"v":1,"type":"start_room"})).await;
    client.recv_until(|m| m["type"] == "state").await;
    client
        .send(json!({"v":1,"type":"presence","away":true}))
        .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    drop(client);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut client = Client::connect(&addr, &token).await;
    let started = tokio::time::Instant::now();
    loop {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "never removed after reconnect while away"
        );
        let msg = client.recv().await;
        assert_ne!(
            msg["code"], "turn_warning",
            "no light may burn while away: {msg}"
        );
        if msg["type"] == "error" && msg["code"] == "removed_from_room" {
            break;
        }
    }
    assert!(
        started.elapsed() < Duration::from_millis(900),
        "original deadline kept, not restarted: {:?}",
        started.elapsed()
    );
}

/// Audit 2026-12-27: a stale socket's leave_room after a
/// reconnect must not throw the healthy seat out.
#[tokio::test]
async fn old_socket_leave_keeps_new_seat() {
    let (addr, _) = spawn_server().await;
    let (_, token) = guest_login(&addr, "مهران").await;
    let mut old = Client::connect(&addr, &token).await;
    old.send(json!({"v":1,"type":"create_room","game":"hokm","bot_fill":true}))
        .await;
    old.recv_until(|m| m["type"] == "room_state").await;
    old.send(json!({"v":1,"type":"start_room"})).await;
    let state = old.recv_until(|m| m["type"] == "state").await;
    let my_seat = state["your_seat"].as_u64().unwrap() as usize;
    let mut new = Client::connect(&addr, &token).await;
    new.recv_until(|m| m["type"] == "state").await;
    old.send(json!({"v":1,"type":"leave_room"})).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    new.send(json!({"v":1,"type":"resync"})).await;
    let state = new.recv_until(|m| m["type"] == "state").await;
    assert_eq!(state["your_seat"].as_u64().unwrap() as usize, my_seat);
    assert_eq!(state["seats"][my_seat]["connected"], true);
    assert_eq!(state["seats"][my_seat]["display_name"], "مهران");
}
