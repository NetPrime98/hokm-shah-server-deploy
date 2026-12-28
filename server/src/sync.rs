//! Two-server account sync (docs/two-server-redundancy.md).
//!
//! Iran is PRIMARY for account data (users, شاهی wallet, شمار
//! بازیکن rating, inventory, news, shop, chat): every read/write
//! lands on Iran's local store first and never waits on the peer.
//! Altare is the mirror/fallback: its local copy serves fallback
//! traffic when Iran is unreachable, and Iran reconciles with it
//! in the background. The physical sync direction stays
//! Iran-initiated (Iran -> Altare push + snapshot pull) because
//! Altare -> Iran inbound is unreliable; the data flow is still
//! two-way, so fallback writes made on Altare are pulled by Iran
//! on the next reconcile. Both servers share the same
//! `JWT_SECRET`, so a token issued by either is valid on both.
//!
//! Env compatibility: Iran keeps its existing
//! `PRIMARY_SERVER_URL=<Altare>` + `SYNC_SECRET`; this binary
//! interprets that URL as the peer/mirror, so the auto-update
//! package flips roles with no env edit. Altare keeps only
//! `SYNC_SECRET` and its `/internal/*` API. Iran only uses
//! pre-existing `/internal/*` endpoints and outbox kinds, so an
//! old Altare binary still accepts sync during the transition.
//!
//! Money safety: every record carries a globally unique
//! reference (ledger reference, match id, claim reference,
//! message UUID, ...); push, diff and pull applies are all
//! idempotent on it, so a claim/purchase/spin is never counted
//! or charged twice, whichever server it started on.
//!
//! `FallbackAccountRepo` (remote-first) is the previous
//! secondary behaviour, kept for tests/rollback comparison; the
//! production wiring in `main` uses `LocalPrimaryAccountRepo`.

use crate::client_logs::{LogRecord, LogRepository};
use crate::rating::RatingRecord;
use crate::repo::{
    AdminRepository, LedgerEntry, RatingRepository, RepoError, RepoResult, UserRecord,
    UserRepository, WalletRepository,
};
use crate::sync_store::{
    ChatSyncMessage, LocalAccountRepository, OutboxEntry, SyncSnapshot,
};
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use std::time::Duration;
use uuid::Uuid;

/// Header carrying the shared sync secret on `/internal/*` calls.
pub const SYNC_HEADER: &str = "x-sync-secret";

/// Remote account repositories: implements the user/wallet/rating
/// traits by calling the primary server. One instance serves all
/// three traits (clone the Arc).
pub struct RemoteAccountRepo {
    base_url: String,
    secret: String,
    client: reqwest::Client,
    /// Circuit breaker: after a network failure, calls fail
    /// fast for a few seconds so outage fallback to the local
    /// mirror is immediate instead of paying retry timeouts
    /// on every operation.
    down_until: std::sync::Mutex<Option<std::time::Instant>>,
}

impl RemoteAccountRepo {
    pub fn new(base_url: &str, secret: &str) -> Self {
        Self::with_timeout(base_url, secret, Duration::from_secs(8))
    }

    pub fn with_timeout(base_url: &str, secret: &str, timeout: Duration) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            secret: secret.to_string(),
            client: reqwest::Client::builder()
                .timeout(timeout)
                .build()
                .expect("reqwest client"),
            down_until: std::sync::Mutex::new(None),
        }
    }

    fn breaker_open(&self) -> bool {
        self.down_until
            .lock()
            .expect("breaker lock")
            .is_some_and(|until| std::time::Instant::now() < until)
    }
    fn mark_down(&self) {
        *self.down_until.lock().expect("breaker lock") =
            Some(std::time::Instant::now() + Duration::from_secs(30));
    }
    fn mark_up(&self) {
        *self.down_until.lock().expect("breaker lock") = None;
    }

    /// POST JSON, parse JSON response. `retries` extra attempts on
    /// network errors / 5xx — only for idempotent operations.
    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: serde_json::Value,
        retries: u32,
    ) -> RepoResult<T> {
        if self.breaker_open() {
            return Err(RepoError("primary unreachable: circuit breaker".into()));
        }
        let mut attempt = 0;
        loop {
            let result = self
                .client
                .post(format!("{}{path}", self.base_url))
                .header(SYNC_HEADER, &self.secret)
                .json(&body)
                .send()
                .await;
            match result {
                Ok(resp) if resp.status().is_success() => {
                    self.mark_up();
                    return resp
                        .json::<T>()
                        .await
                        .map_err(|e| RepoError(format!("primary bad response: {e}")));
                }
                Ok(resp) => {
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    // Preserve the primary's coarse error string
                    // (username_taken, insufficient شاهی balance…)
                    // so callers keep their existing handling.
                    let msg = serde_json::from_str::<serde_json::Value>(&text)
                        .ok()
                        .and_then(|v| {
                            v.get("error").and_then(|e| e.as_str()).map(str::to_string)
                        })
                        .unwrap_or_else(|| format!("primary {status}: {text}"));
                    if status.is_server_error() && attempt < retries {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(300 * attempt as u64)).await;
                        continue;
                    }
                    return Err(RepoError(msg));
                }
                Err(err) => {
                    if attempt < retries {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(300 * attempt as u64)).await;
                        continue;
                    }
                    self.mark_down();
                    return Err(RepoError(format!("primary unreachable: {err}")));
                }
            }
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> RepoResult<T> {
        if self.breaker_open() {
            return Err(RepoError("primary unreachable: circuit breaker".into()));
        }
        // Reads are always safe to retry.
        let mut attempt = 0;
        loop {
            let result = self
                .client
                .get(format!("{}{path}", self.base_url))
                .header(SYNC_HEADER, &self.secret)
                .send()
                .await;
            match result {
                Ok(resp) if resp.status().is_success() => {
                    self.mark_up();
                    return resp
                        .json::<T>()
                        .await
                        .map_err(|e| RepoError(format!("primary bad response: {e}")));
                }
                Ok(resp) => {
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    if status.is_server_error() && attempt < 2 {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(300 * attempt as u64)).await;
                        continue;
                    }
                    return Err(RepoError(format!("primary {status}: {text}")));
                }
                Err(err) => {
                    if attempt < 2 {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(300 * attempt as u64)).await;
                        continue;
                    }
                    self.mark_down();
                    return Err(RepoError(format!("primary unreachable: {err}")));
                }
            }
        }
    }
}


/// Result of pushing outbox entries to the primary.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SyncPushResult {
    #[serde(default)]
    pub acked: Vec<String>,
    /// Users as resolved on the primary (username suffixes).
    #[serde(default)]
    pub users: Vec<UserRecord>,
    #[serde(default)]
    pub errors: Vec<String>,
}

impl RemoteAccountRepo {
    pub async fn import_user(&self, user: &UserRecord) -> RepoResult<UserRecord> {
        self.post("/internal/users/import", serde_json::json!({ "user": user }), 2).await
    }
    pub async fn sync_push(&self, entries: &[OutboxEntry]) -> RepoResult<SyncPushResult> {
        self.post("/internal/sync/push", serde_json::json!({ "entries": entries }), 2).await
    }
    pub async fn sync_snapshot(&self) -> RepoResult<SyncSnapshot> {
        self.get("/internal/sync/snapshot").await
    }
    pub async fn chat_push(&self, messages: &[ChatSyncMessage]) -> RepoResult<Vec<Uuid>> {
        let resp: serde_json::Value = self
            .post("/internal/chat/messages", serde_json::json!({ "messages": messages }), 2)
            .await?;
        Ok(resp.get("acked").and_then(|v| v.as_array()).map(|a| {
            a.iter().filter_map(|v| v.as_str()?.parse().ok()).collect()
        }).unwrap_or_default())
    }
    pub async fn chat_pull(&self, limit: i64) -> RepoResult<Vec<ChatSyncMessage>> {
        self.get(&format!("/internal/chat/messages?limit={limit}")).await
    }
    async fn admin_call<T: DeserializeOwned>(
        &self, method: &str, args: serde_json::Value, retries: u32,
    ) -> RepoResult<T> {
        self.post("/internal/admin/call",
            serde_json::json!({ "method": method, "args": args }), retries).await
    }
}

#[async_trait]
impl UserRepository for RemoteAccountRepo {
    async fn create_user(&self, display_name: &str) -> RepoResult<UserRecord> {
        self.post(
            "/internal/users/create",
            serde_json::json!({ "display_name": display_name }),
            0,
        )
        .await
    }

    async fn get_user(&self, id: Uuid) -> RepoResult<Option<UserRecord>> {
        self.get(&format!("/internal/users/{id}")).await
    }

    async fn get_or_create_google_user(
        &self,
        google_sub: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        self.post(
            "/internal/users/google",
            serde_json::json!({ "google_sub": google_sub, "display_name": display_name }),
            2,
        )
        .await
    }

    async fn get_or_create_device_user(
        &self,
        device_id: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        self.post(
            "/internal/users/device",
            serde_json::json!({ "device_id": device_id, "display_name": display_name }),
            2,
        )
        .await
    }

    async fn get_or_create_email_user(
        &self,
        email: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        self.post(
            "/internal/users/email",
            serde_json::json!({ "email": email, "display_name": display_name }),
            2,
        )
        .await
    }

    async fn username_taken(&self, username: &str, except: Option<Uuid>) -> RepoResult<bool> {
        let except = except.map(|id| id.to_string()).unwrap_or_default();
        let resp: serde_json::Value = self
            .get(&format!(
                "/internal/users/username-taken?username={}&except={except}",
                urlencoding(username)
            ))
            .await?;
        Ok(resp.get("taken").and_then(|v| v.as_bool()).unwrap_or(false))
    }

    async fn set_username(
        &self,
        id: Uuid,
        username: &str,
        avatar_id: i64,
    ) -> RepoResult<UserRecord> {
        self.post(
            "/internal/users/username",
            serde_json::json!({ "id": id, "username": username, "avatar_id": avatar_id }),
            0,
        )
        .await
    }

    async fn set_avatar(&self, id: Uuid, avatar_id: i64) -> RepoResult<UserRecord> {
        self.post(
            "/internal/users/avatar",
            serde_json::json!({ "id": id, "avatar_id": avatar_id }),
            0,
        )
        .await
    }

    async fn find_google_user(&self, google_sub: &str) -> RepoResult<Option<UserRecord>> {
        self.get(&format!("/internal/users/by-google?sub={}", urlencoding(google_sub))).await
    }

    async fn find_email_user(&self, email: &str) -> RepoResult<Option<UserRecord>> {
        self.get(&format!("/internal/users/by-email?email={}", urlencoding(email))).await
    }

    async fn find_device_user(&self, device_id: &str) -> RepoResult<Option<UserRecord>> {
        self.get(&format!("/internal/users/by-device?device_id={}", urlencoding(device_id))).await
    }

    async fn find_username_user(&self, username: &str) -> RepoResult<Option<UserRecord>> {
        self.get(&format!("/internal/users/by-username?username={}", urlencoding(username))).await
    }

    async fn update_user_identity(&self, user: &UserRecord) -> RepoResult<UserRecord> {
        self.post("/internal/users/update-identity", serde_json::json!({ "user": user }), 0).await
    }
}

#[async_trait]
impl WalletRepository for RemoteAccountRepo {
    async fn balance(&self, user_id: Uuid) -> RepoResult<i64> {
        let resp: serde_json::Value = self.get(&format!("/internal/wallet/{user_id}/balance")).await?;
        Ok(resp.get("balance_shahi").and_then(|v| v.as_i64()).unwrap_or(0))
    }

    async fn credit(
        &self,
        user_id: Uuid,
        amount_shahi: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        let resp: serde_json::Value = self
            .post(
                "/internal/wallet/credit",
                serde_json::json!({
                    "user_id": user_id, "amount_shahi": amount_shahi,
                    "reason": reason, "reference": reference,
                }),
                // Idempotent when a reference is present (all
                // production call sites pass one).
                if reference.is_some() { 3 } else { 0 },
            )
            .await?;
        Ok(resp.get("balance_shahi").and_then(|v| v.as_i64()).unwrap_or(0))
    }

    async fn debit(
        &self,
        user_id: Uuid,
        amount_shahi: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        let resp: serde_json::Value = self
            .post(
                "/internal/wallet/debit",
                serde_json::json!({
                    "user_id": user_id, "amount_shahi": amount_shahi,
                    "reason": reason, "reference": reference,
                }),
                if reference.is_some() { 3 } else { 0 },
            )
            .await?;
        Ok(resp.get("balance_shahi").and_then(|v| v.as_i64()).unwrap_or(0))
    }

    async fn ledger(&self, user_id: Uuid) -> RepoResult<Vec<LedgerEntry>> {
        self.get(&format!("/internal/wallet/{user_id}/ledger")).await
    }

    async fn grant_item(&self, user_id: Uuid, item_id: &str) -> RepoResult<()> {
        let _: serde_json::Value = self
            .post(
                "/internal/wallet/grant-item",
                serde_json::json!({ "user_id": user_id, "item_id": item_id }),
                2,
            )
            .await?;
        Ok(())
    }

    async fn inventory(&self, user_id: Uuid) -> RepoResult<Vec<String>> {
        self.get(&format!("/internal/wallet/{user_id}/inventory")).await
    }

    async fn permanent_inventory(&self, user_id: Uuid) -> RepoResult<Vec<String>> {
        self.get(&format!("/internal/wallet/{user_id}/permanent-inventory"))
            .await
    }

    async fn grant_temp_item(
        &self,
        user_id: Uuid,
        item_id: &str,
        expires_at: i64,
        reference: &str,
    ) -> RepoResult<()> {
        let _: serde_json::Value = self
            .post(
                "/internal/wallet/grant-temp-item",
                serde_json::json!({
                    "user_id": user_id, "item_id": item_id,
                    "expires_at": expires_at, "reference": reference,
                }),
                2, // idempotent on reference
            )
            .await?;
        Ok(())
    }

    async fn grant_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<()> {
        let _: serde_json::Value = self
            .post(
                "/internal/wallet/entry-ticket/grant",
                serde_json::json!({ "user_id": user_id, "reference": reference }),
                2, // idempotent on reference
            )
            .await?;
        Ok(())
    }

    async fn entry_ticket_count(&self, user_id: Uuid) -> RepoResult<i64> {
        let resp: serde_json::Value = self
            .post(
                "/internal/wallet/entry-ticket/count",
                serde_json::json!({ "user_id": user_id }),
                2,
            )
            .await?;
        Ok(resp.get("count").and_then(|v| v.as_i64()).unwrap_or(0))
    }

    async fn consume_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<bool> {
        let resp: serde_json::Value = self
            .post(
                "/internal/wallet/entry-ticket/consume",
                serde_json::json!({ "user_id": user_id, "reference": reference }),
                3, // idempotent on the entry reference
            )
            .await?;
        Ok(resp.get("consumed").and_then(|v| v.as_bool()).unwrap_or(false))
    }

    async fn release_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<bool> {
        let resp: serde_json::Value = self
            .post(
                "/internal/wallet/entry-ticket/release",
                serde_json::json!({ "user_id": user_id, "reference": reference }),
                2, // idempotent: a replay just finds nothing to restore
            )
            .await?;
        Ok(resp.get("released").and_then(|v| v.as_bool()).unwrap_or(false))
    }
    async fn catalog_item(&self, item_id: &str)
        -> RepoResult<Option<crate::repo::CatalogItem>> {
        self.admin_call("catalog_item",
            serde_json::json!({ "item_id": item_id }), 2).await
    }
    async fn catalog(&self) -> RepoResult<Vec<crate::repo::CatalogItem>> {
        self.admin_call("catalog", serde_json::json!({}), 2).await
    }

    async fn purchase_item(
        &self,
        user_id: Uuid,
        item_id: &str,
        price_shahi: i64,
    ) -> RepoResult<(i64, bool)> {
        let resp: serde_json::Value = self.post(
            "/internal/wallet/purchase-item",
            serde_json::json!({
                "user_id": user_id, "item_id": item_id, "price_shahi": price_shahi,
            }),
            2, // idempotent: already-owned returns without charging
        ).await?;
        Ok((
            resp.get("balance_shahi").and_then(|v| v.as_i64()).unwrap_or(0),
            resp.get("already_owned").and_then(|v| v.as_bool()).unwrap_or(false),
        ))
    }
}

#[async_trait]
impl RatingRepository for RemoteAccountRepo {
    async fn rating(&self, user_id: Uuid) -> RepoResult<RatingRecord> {
        self.get(&format!("/internal/rating/{user_id}")).await
    }

    async fn add_xp(&self, user_id: Uuid, amount: i64, reference: &str) -> RepoResult<i64> {
        let resp: serde_json::Value = self
            .post(
                "/internal/rating/add-xp",
                serde_json::json!({
                    "user_id": user_id, "amount_xp": amount,
                    "reference": reference,
                }),
                3, // idempotent on reference
            )
            .await?;
        Ok(resp.get("xp").and_then(|v| v.as_i64()).unwrap_or(0))
    }

    async fn apply_match_rating(
        &self,
        match_id: Uuid,
        players: &serde_json::Value,
        winner_team: i16,
    ) -> RepoResult<Vec<(Uuid, i64)>> {
        let resp: serde_json::Value = self
            .post(
                "/internal/rating/apply",
                serde_json::json!({
                    "match_id": match_id, "players": players,
                    "winner_team": winner_team,
                }),
                3, // idempotent on match_id
            )
            .await?;
        let changes = resp
            .get("changes")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| {
                        let id = c.get(0)?.as_str()?.parse::<Uuid>().ok()?;
                        let delta = c.get(1)?.as_i64()?;
                        Some((id, delta))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(changes)
    }

    async fn leaderboard(&self, limit: usize) -> RepoResult<Vec<RatingRecord>> {
        self.get(&format!("/internal/rating/leaderboard?limit={limit}"))
            .await
    }

    async fn merge_rating(&self, canonical: Uuid, other: Uuid) -> RepoResult<()> {
        let _: serde_json::Value = self.post(
            "/internal/rating/merge",
            serde_json::json!({ "canonical_id": canonical, "other_id": other }),
            0,
        ).await?;
        Ok(())
    }

    async fn bot_profile(
        &self,
        user_id: Uuid,
        game: &str,
    ) -> RepoResult<hokm_engine::adaptive::BotProfile> {
        self.get(&format!("/internal/bot-profile/{user_id}?game={game}"))
            .await
    }

    async fn apply_bot_learning(
        &self,
        match_id: Uuid,
        game: &str,
        players: &serde_json::Value,
        winner_team: i16,
        scores: &serde_json::Value,
        action_log: &serde_json::Value,
    ) -> RepoResult<()> {
        let _: serde_json::Value = self
            .post(
                "/internal/bot-learning/apply",
                serde_json::json!({
                    "match_id": match_id, "game": game,
                    "players": players, "winner_team": winner_team,
                    "scores": scores, "action_log": action_log,
                }),
                3, // idempotent on match_id
            )
            .await?;
        Ok(())
    }
}

/// Minimal percent-encoding for a query value (usernames may be
/// Persian). Avoids pulling a new dependency for one call site.
fn urlencoding(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Bug/crash logs live on the PRIMARY (foreign) server, like the
/// account data: a secondary forwards each batch to
/// `/internal/client-logs` so the owner reads one log, whichever
/// server the app happened to reach. Inserts are idempotent on row
/// id (Postgres ON CONFLICT / in-memory dedup), so retries are safe.
#[async_trait]
impl LogRepository for RemoteAccountRepo {
    async fn insert_logs(&self, logs: Vec<LogRecord>) -> RepoResult<usize> {
        if logs.is_empty() {
            return Ok(0);
        }
        #[derive(serde::Deserialize)]
        struct Accepted {
            accepted: usize,
        }
        let body = serde_json::json!({ "logs": logs });
        let resp: Accepted = self.post("/internal/client-logs", body, 2).await?;
        Ok(resp.accepted)
    }

    async fn list_logs(
        &self,
        _limit: i64,
        _since: Option<i64>,
        _category: Option<&str>,
    ) -> RepoResult<Vec<LogRecord>> {
        // Reads happen on the primary via /admin/api/logs; the
        // admin surface is closed on a secondary.
        Err(RepoError("logs are read on the primary server".into()))
    }
}

// ماموریت روزانه: progress lives on the primary like wallet/rating.
use crate::repo::MissionRepository;

#[async_trait]
impl MissionRepository for RemoteAccountRepo {
    async fn record_match_missions(
        &self,
        match_id: Uuid,
        game: &str,
        players: &serde_json::Value,
        winner_team: i16,
        day_key: &str,
    ) -> RepoResult<()> {
        let _: serde_json::Value = self
            .post(
                "/internal/missions/record",
                serde_json::json!({
                    "match_id": match_id, "game": game,
                    "players": players, "winner_team": winner_team,
                    "day": day_key,
                }),
                3, // idempotent on match_id
            )
            .await?;
        Ok(())
    }

    async fn mission_counters(
        &self,
        user_id: Uuid,
        day_keys: &[String],
    ) -> RepoResult<crate::missions::MissionCounters> {
        self.post(
            "/internal/missions/counters",
            serde_json::json!({ "user_id": user_id, "days": day_keys }),
            2,
        )
        .await
    }

    async fn wheel_spins(
        &self,
        user_id: Uuid,
        day_key: &str,
    ) -> RepoResult<Vec<crate::wheel::WheelSpinRecord>> {
        self.post(
            "/internal/wheel/spins",
            serde_json::json!({ "user_id": user_id, "day": day_key }),
            2,
        )
        .await
    }

    async fn record_wheel_spin(
        &self,
        record: &crate::wheel::WheelSpinRecord,
    ) -> RepoResult<bool> {
        // Idempotent on reference + (user, day, spin_index).
        self.post("/internal/wheel/record", serde_json::json!(record), 3)
            .await
    }
}

/// چرخ شانس on BOTH servers (owner 2026-12-28: «میخام روی هردو
/// سرور باشه اومدیم سرور خارجی قطع شد بعد چیکار کنیم»).
///
/// The secondary (Iran) keeps a local mirror of wheel spins:
/// - primary reachable: spins read/write go to the primary and
///   are mirrored locally; local-only spins (recorded during an
///   outage) are pushed to the primary and merged by reference,
///   so a spin is never counted or granted twice.
/// - primary down: reads/writes use the local mirror, so the
///   wheel keeps working on the Iran server. Prize grants that
///   need the primary (شاهی/XP/items/ticket) fail soft in
///   `wheel_spin_response` and are re-applied idempotently on
///   the next wheel read once the primary is back (اشرفی is
///   client-side and applies immediately).
/// In LocalPrimary mode (Iran-primary) missions/wheel are
/// local-authoritative like everything else: record locally,
/// queue the push, read locally; peer fallback progress/spins
/// merge in on reconcile by match_id/reference, never double.
pub struct FallbackMissionRepo {
    remote: std::sync::Arc<RemoteAccountRepo>,
    local: std::sync::Arc<dyn LocalAccountRepository>,
    mode: SyncMode,
}

impl FallbackMissionRepo {
    pub fn new(
        remote: std::sync::Arc<RemoteAccountRepo>,
        local: std::sync::Arc<dyn LocalAccountRepository>,
    ) -> Self {
        Self { remote, local, mode: SyncMode::Secondary }
    }

    pub fn new_local_primary(
        remote: std::sync::Arc<RemoteAccountRepo>,
        local: std::sync::Arc<dyn LocalAccountRepository>,
    ) -> Self {
        Self { remote, local, mode: SyncMode::LocalPrimary }
    }

    fn local_primary(&self) -> bool {
        self.mode == SyncMode::LocalPrimary
    }
}

#[async_trait]
impl MissionRepository for FallbackMissionRepo {
    async fn record_match_missions(
        &self,
        match_id: Uuid,
        game: &str,
        players: &serde_json::Value,
        winner_team: i16,
        day_key: &str,
    ) -> RepoResult<()> {
        if self.local_primary() {
            self.local
                .record_match_missions(match_id, game, players, winner_team, day_key)
                .await?;
            let _ = self.local.outbox_push(
                "mission_record",
                &format!("mission_record:{match_id}"),
                serde_json::json!({
                    "match_id": match_id, "game": game, "players": players,
                    "winner_team": winner_team, "day": day_key,
                }),
            ).await;
            return Ok(());
        }
        // Local first (idempotent on match_id) so progress made
        // on this server survives a primary outage, then push.
        let _ = self
            .local
            .record_match_missions(match_id, game, players, winner_team, day_key)
            .await;
        match self
            .remote
            .record_match_missions(match_id, game, players, winner_team, day_key)
            .await
        {
            Ok(()) => Ok(()),
            Err(err) if is_primary_down(&err) => {
                // Outage: progress is local + queued; reconcile
                // pushes it by match_id exactly once.
                let _ = self.local.outbox_push(
                    "mission_record",
                    &format!("mission_record:{match_id}"),
                    serde_json::json!({
                        "match_id": match_id, "game": game, "players": players,
                        "winner_team": winner_team, "day": day_key,
                    }),
                ).await;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    async fn mission_counters(
        &self,
        user_id: Uuid,
        day_keys: &[String],
    ) -> RepoResult<crate::missions::MissionCounters> {
        if self.local_primary() {
            return self.local.mission_counters(user_id, day_keys).await;
        }
        match self.remote.mission_counters(user_id, day_keys).await {
            Ok(c) => {
                // Mirror per-day counters so an outage still
                // shows (and can claim) primary-recorded progress.
                for day in day_keys {
                    if let Ok(day_counters) =
                        self.remote.mission_counters(user_id, std::slice::from_ref(day)).await
                    {
                        let _ = self.local.import_mission_progress(
                            &crate::sync_store::MissionProgressRow {
                                user_id, day: day.clone(), counters: day_counters,
                            },
                        ).await;
                    }
                }
                Ok(c)
            }
            // Primary down: local mirror. Claims credit through
            // the fallback wallet, so they work in an outage too.
            Err(_) => self.local.mission_counters(user_id, day_keys).await,
        }
    }

    async fn wheel_spins(
        &self,
        user_id: Uuid,
        day_key: &str,
    ) -> RepoResult<Vec<crate::wheel::WheelSpinRecord>> {
        let local = self.local.wheel_spins(user_id, day_key).await?;
        if self.local_primary() {
            return Ok(local);
        }
        match self.remote.wheel_spins(user_id, day_key).await {
            Ok(mut remote) => {
                // Reconcile: push outage spins up, mirror primary
                // spins down, merge by reference (idempotency key).
                for spin in &local {
                    if !remote.iter().any(|s| s.reference == spin.reference) {
                        let _ = self.remote.record_wheel_spin(spin).await;
                        remote.push(spin.clone());
                    }
                }
                for spin in &remote {
                    let _ = self.local.record_wheel_spin(spin).await;
                }
                remote.sort_by_key(|s| s.spin_index);
                Ok(remote)
            }
            Err(_) => Ok(local),
        }
    }

    async fn record_wheel_spin(
        &self,
        record: &crate::wheel::WheelSpinRecord,
    ) -> RepoResult<bool> {
        if self.local_primary() {
            let done = self.local.record_wheel_spin(record).await?;
            let _ = self.local.outbox_push(
                "wheel_spin",
                &format!("wheel_spin:{}", record.reference),
                serde_json::json!(record),
            ).await;
            return Ok(done);
        }
        match self.remote.record_wheel_spin(record).await {
            Ok(done) => {
                if done {
                    let _ = self.local.record_wheel_spin(record).await;
                }
                Ok(done)
            }
            // Primary unreachable (or response lost after it
            // recorded: same reference reconciles later, never
            // double-counted). Record locally + queue the push.
            Err(_) => {
                let done = self.local.record_wheel_spin(record).await?;
                let _ = self.local.outbox_push(
                    "wheel_spin",
                    &format!("wheel_spin:{}", record.reference),
                    serde_json::json!(record),
                ).await;
                Ok(done)
            }
        }
    }
}

#[async_trait]
impl crate::repo::AdminRepository for RemoteAccountRepo {
    async fn admin_stats(&self, now: i64) -> RepoResult<crate::repo::AdminStats> {
        self.admin_call("stats", serde_json::json!({ "now": now }), 2).await
    }
    async fn admin_list_users(&self, query: &str, limit: i64, offset: i64, sort: &str, filter: &str)
        -> RepoResult<Vec<crate::repo::AdminUser>> {
        self.admin_call("users", serde_json::json!({
            "q": query, "limit": limit, "offset": offset, "sort": sort, "filter": filter }), 2).await
    }
    async fn admin_trends(&self, now: i64, days: i64) -> RepoResult<Vec<crate::repo::AdminTrendDay>> {
        self.admin_call("trends", serde_json::json!({ "now": now, "days": days }), 2).await
    }
    async fn admin_user_detail(&self, id: Uuid) -> RepoResult<Option<crate::repo::AdminUserDetail>> {
        self.admin_call("user_detail", serde_json::json!({ "id": id }), 2).await
    }
    async fn admin_reports(&self, limit: i64) -> RepoResult<Vec<crate::repo::AdminReport>> {
        self.admin_call("reports", serde_json::json!({ "limit": limit }), 2).await
    }
    async fn admin_set_report_status(&self, id: Uuid, status: &str) -> RepoResult<bool> {
        self.admin_call("report_status", serde_json::json!({ "id": id, "status": status }), 0).await
    }
    async fn admin_audit_list(&self, limit: i64) -> RepoResult<Vec<crate::repo::AdminAudit>> {
        self.admin_call("audit_list", serde_json::json!({ "limit": limit }), 2).await
    }
    async fn admin_audit_add(&self, action: &str, detail: &str) -> RepoResult<()> {
        let _: serde_json::Value = self.admin_call("audit_add",
            serde_json::json!({ "action": action, "detail": detail }), 0).await?;
        Ok(())
    }
    async fn admin_set_banned(&self, id: Uuid, banned: bool, reason: Option<&str>, until: Option<i64>)
        -> RepoResult<bool> {
        self.admin_call("set_banned", serde_json::json!({
            "id": id, "banned": banned, "reason": reason, "until": until }), 0).await
    }
    async fn admin_is_banned(&self, id: Uuid) -> RepoResult<bool> {
        self.admin_call("is_banned", serde_json::json!({ "id": id }), 2).await
    }
    async fn admin_touch_last_seen(&self, id: Uuid, now: i64) -> RepoResult<()> {
        let _: serde_json::Value = self.admin_call("touch",
            serde_json::json!({ "id": id, "now": now }), 0).await?;
        Ok(())
    }
    async fn list_news(&self, limit: i64) -> RepoResult<Vec<crate::repo::NewsItem>> {
        self.admin_call("list_news", serde_json::json!({ "limit": limit }), 2).await
    }
    async fn admin_list_news(&self, limit: i64) -> RepoResult<Vec<crate::repo::NewsItem>> {
        self.admin_call("admin_list_news", serde_json::json!({ "limit": limit }), 2).await
    }
    async fn create_news(&self, title: &str, body: &str, publish_at: Option<i64>, expires_at: Option<i64>)
        -> RepoResult<crate::repo::NewsItem> {
        self.admin_call("create_news", serde_json::json!({
            "title": title, "body": body, "publish_at": publish_at, "expires_at": expires_at }), 0).await
    }
    async fn delete_news(&self, id: Uuid) -> RepoResult<bool> {
        self.admin_call("delete_news", serde_json::json!({ "id": id }), 0).await
    }
    async fn list_user_news(&self, user_id: Uuid, limit: i64)
        -> RepoResult<Vec<crate::repo::NewsItem>> {
        self.admin_call("list_user_news",
            serde_json::json!({ "user_id": user_id, "limit": limit }), 2).await
    }
    async fn admin_shop(&self) -> RepoResult<crate::repo::AdminShop> {
        self.admin_call("shop", serde_json::json!({}), 2).await
    }
    async fn admin_shop_set_price(&self, item_id: &str, price: i64) -> RepoResult<bool> {
        self.admin_call("shop_set_price",
            serde_json::json!({ "item_id": item_id, "price": price }), 0).await
    }
    async fn admin_shop_set_active(&self, item_id: &str, active: bool) -> RepoResult<bool> {
        self.admin_call("shop_set_active",
            serde_json::json!({ "item_id": item_id, "active": active }), 0).await
    }
    async fn admin_shop_grant(&self, user_id: Uuid, item_id: &str) -> RepoResult<bool> {
        self.admin_call("shop_grant",
            serde_json::json!({ "user_id": user_id, "item_id": item_id }), 0).await
    }
    async fn admin_shop_refund(&self, ledger_id: Uuid) -> RepoResult<(Uuid, String, i64)> {
        self.admin_call("shop_refund",
            serde_json::json!({ "ledger_id": ledger_id }), 0).await
    }
}

// ---- Phase 2+3: full fallback account repo ----
//
// The secondary mirrors every account record locally and keeps
// working when the primary is down:
// - primary up: writes go to the primary, then mirror locally;
//   any queued outage writes are reconciled first so balances
//   never diverge silently.
// - primary down (network error / 5xx only — business errors
//   like username_taken or insufficient balance still fail):
//   writes apply to the local mirror against the mirrored
//   balance (fail-closed on insufficient funds) and queue in
//   the persistent outbox with their idempotency reference.
// - reconnect: `reconcile()` pushes the outbox, pushes any
//   local-only records found by diffing snapshots, then pulls
//   the primary snapshot into the mirror. Every apply is
//   idempotent, so nothing is charged/counted twice. A shop
//   purchase pushes as a purchase (charge+grant once), never
//   also as its ledger entry.

/// True when the primary could not be reached / is failing,
/// as opposed to a business rejection that must propagate.
pub fn is_primary_down(err: &RepoError) -> bool {
    let msg = &err.0;
    msg.contains("primary unreachable")
        || msg.contains("primary bad response")
        || (msg.starts_with("primary 5") && msg.as_bytes().get(9).is_some_and(|b| b.is_ascii_digit()))
}

#[derive(Debug, Default, Clone)]
pub struct ReconcileReport {
    pub pushed: usize,
    pub pulled_users: usize,
    pub pulled_ledger: usize,
    pub remaining_outbox: usize,
    pub errors: Vec<String>,
}

/// Which side is authoritative for account data. `Secondary` is
/// the old remote-first behaviour (peer authoritative, local
/// mirror/outage fallback). `LocalPrimary` is Iran-primary:
/// local authoritative, peer is mirror/fallback, reconcile pull
/// must not overwrite local catalog/news/inventory/identity with
/// a stale peer snapshot, and local-origin catalog/news/shop/
/// admin changes push via outbox/diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    Secondary,
    LocalPrimary,
}

pub struct FallbackAccountRepo {
    remote: std::sync::Arc<RemoteAccountRepo>,
    local: std::sync::Arc<dyn LocalAccountRepository>,
    mode: SyncMode,
    reconcile_lock: tokio::sync::Mutex<()>,
    last_reconcile_attempt: std::sync::Mutex<Option<std::time::Instant>>,
}

impl FallbackAccountRepo {
    pub fn new(
        remote: std::sync::Arc<RemoteAccountRepo>,
        local: std::sync::Arc<dyn LocalAccountRepository>,
    ) -> Self {
        Self::with_mode(remote, local, SyncMode::Secondary)
    }

    pub fn with_mode(
        remote: std::sync::Arc<RemoteAccountRepo>,
        local: std::sync::Arc<dyn LocalAccountRepository>,
        mode: SyncMode,
    ) -> Self {
        Self {
            remote,
            local,
            mode,
            reconcile_lock: tokio::sync::Mutex::new(()),
            last_reconcile_attempt: std::sync::Mutex::new(None),
        }
    }

    pub fn mode(&self) -> SyncMode {
        self.mode
    }

    pub fn local(&self) -> std::sync::Arc<dyn LocalAccountRepository> {
        self.local.clone()
    }
    pub fn remote(&self) -> std::sync::Arc<RemoteAccountRepo> {
        self.remote.clone()
    }

    async fn queue(&self, kind: &str, dedup_key: String, payload: serde_json::Value) {
        let _ = self.local.outbox_push(kind, &dedup_key, payload).await;
    }

    async fn ensure_local_user(&self, user_id: Uuid) {
        if self.local.get_user(user_id).await.ok().flatten().is_none() {
            let placeholder = UserRecord {
                id: user_id,
                display_name: "بازیکن".to_string(),
                username: None,
                google_sub: None,
                email: None,
                device_id: None,
                avatar_id: 1,
                created_at: crate::repo::now_unix(),
                username_changed_at: None,
            };
            let _ = self.local.import_user(&placeholder).await;
        }
    }

    /// If outage writes are queued, try to reconcile before a
    /// primary write so the primary balance/rating includes
    /// them. Failure (still down) is fine: caller falls back.
    async fn reconcile_if_queued(&self) {
        // Throttled: during a long outage every wallet read
        // must not pay a full dead-primary reconcile attempt.
        {
            let mut last = self.last_reconcile_attempt.lock().expect("reconcile clock");
            if last.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(20)) {
                return;
            }
            *last = Some(std::time::Instant::now());
        }
        if let Ok(entries) = self.local.outbox_list(1).await {
            if !entries.is_empty() {
                let _ = self.reconcile().await;
            }
        }
    }

    async fn mirror_user(&self, user: &UserRecord) {
        let _ = self.local.import_user(user).await;
    }

    /// LocalPrimary pull guard: true when importing this peer
    /// user would overwrite a local username that is at least
    /// as new, with no missing identity field to fill.
    /// (import_user applies username/avatar on
    /// `username_changed_at >=`, so an equal-timestamp stale
    /// peer username would otherwise win over the primary.
    /// Avatar-only divergence still pulls: active-active, an
    /// Altare-origin avatar change propagates, and an
    /// Iran-origin one was queued and pushed before the pull.)
    async fn local_identity_would_be_overwritten(
        &self,
        row: &crate::sync_store::SyncUser,
    ) -> bool {
        let Ok(Some(local)) = self.local.get_user(row.user.id).await else {
            return false;
        };
        let fills_identity = (local.google_sub.is_none() && row.user.google_sub.is_some())
            || (local.email.is_none() && row.user.email.is_some())
            || (local.device_id.is_none() && row.user.device_id.is_some())
            || (local.username.is_none() && row.user.username.is_some());
        if fills_identity {
            return false;
        }
        row.user.username.is_some()
            && local.username.is_some()
            && row.user.username_changed_at.unwrap_or(0)
                <= local.username_changed_at.unwrap_or(0)
            && row.user.username != local.username
    }

    async fn mirror_ledger(&self, user_id: Uuid) {
        if let Ok(entries) = self.remote.ledger(user_id).await {
            for entry in &entries {
                let _ = self.local.import_ledger_entry(entry).await;
            }
        }
    }

    /// Push queued + local-only records to the primary, then
    /// pull its snapshot into the local mirror. Safe to call
    /// any time; a dead primary returns Err and changes nothing
    /// destructive.
    pub async fn reconcile(&self) -> RepoResult<ReconcileReport> {
        let _guard = self.reconcile_lock.lock().await;
        let mut report = ReconcileReport::default();

        // 1) Push the persistent outbox (ordered, idempotent).
        let entries = self.local.outbox_list(1000).await?;
        if !entries.is_empty() {
            let result = self.remote.sync_push(&entries).await?;
            for key in &result.acked {
                let _ = self.local.outbox_remove(key).await;
            }
            report.pushed += result.acked.len();
            report.errors.extend(result.errors);
            for user in &result.users {
                let _ = self.local.apply_resolved_user(user).await;
            }
        }

        // 2) Diff local vs peer snapshot: push local-only
        // records that never reached the outbox (crash window,
        // phase-1 wheel/mission records, reports, chat...). In
        // LocalPrimary mode the diff also pushes local-authority
        // catalog/news/inventory/identity divergence, so a stale
        // peer copy is corrected instead of pulled back.
        let remote_snapshot = self.remote.sync_snapshot().await?;
        let local_snapshot = self.local.sync_snapshot().await?;
        let diff = diff_entries(&local_snapshot, &remote_snapshot, self.mode);
        if !diff.is_empty() {
            let result = self.remote.sync_push(&diff).await?;
            report.pushed += result.acked.len();
            report.errors.extend(result.errors);
            for user in &result.users {
                let _ = self.local.apply_resolved_user(user).await;
            }
        }

        // 3) Pull the (now current) peer snapshot. Additive,
        // reference-idempotent records (ledger, xp, tickets,
        // wheel, chat, ...) always merge: that is how fallback
        // writes made on the peer reach the primary exactly once.
        let snapshot = self.remote.sync_snapshot().await?;
        let remaining = self.local.outbox_list(1).await.map(|v| v.len()).unwrap_or(0);
        report.remaining_outbox = self
            .local
            .outbox_list(5000)
            .await
            .map(|v| v.len())
            .unwrap_or(0);
        // Destructive replaces (inventory/news deletion, ban
        // state, and in LocalPrimary mode catalog/news content)
        // only when nothing is still queued and no push failed:
        // a queued local purchase/grant/price/news-delete must
        // not be wiped or resurrected by a stale peer snapshot.
        // When clean, local-authority changes were pushed in
        // steps 1-2 first, so the snapshot cannot be stale
        // relative to them.
        let clean = remaining == 0 && report.errors.is_empty();
        report.pulled_users = snapshot.users.len();
        for row in &snapshot.users {
            if self.mode == SyncMode::LocalPrimary
                && self.local_identity_would_be_overwritten(row).await
            {
                // Local identity/username/avatar is authoritative
                // and at least as new: a stale peer copy must not
                // overwrite it. Ban still merges (additive).
                if row.banned {
                    let _ = self
                        .local
                        .admin_set_banned(row.user.id, true, row.ban_reason.as_deref(), row.ban_until)
                        .await;
                }
            } else {
                let _ = self.local.import_sync_user(row).await;
            }
            if clean && !row.banned {
                // Exact ban state once pushes are acked: a peer
                // unban propagates, and a local ban was pushed in
                // steps 1-2 so it is already reflected here.
                let _ = self.local.admin_set_banned(row.user.id, false, None, None).await;
            }
        }
        for entry in &snapshot.ledger {
            if self.local.import_ledger_entry(entry).await.unwrap_or(false) {
                report.pulled_ledger += 1;
            }
        }
        for record in &snapshot.ratings {
            let _ = self.local.import_rating(record).await;
        }
        for row in &snapshot.xp_grants {
            let _ = self.local.import_xp_grant(row).await;
        }
        for id in &snapshot.rating_applied {
            let _ = self.local.mark_rating_applied(*id).await;
        }
        for id in &snapshot.mission_applied {
            let _ = self.local.mark_mission_applied(*id).await;
        }
        for id in &snapshot.bot_learning_applied {
            let _ = self.local.mark_bot_learning_applied(*id).await;
        }
        if clean {
            let mut by_user: std::collections::HashMap<Uuid, Vec<String>> =
                std::collections::HashMap::new();
            for row in &snapshot.inventory {
                by_user.entry(row.user_id).or_default().push(row.item_id.clone());
            }
            for row in &snapshot.users {
                let items = by_user.get(&row.user.id).cloned().unwrap_or_default();
                let _ = self.local.set_inventory(row.user.id, &items).await;
            }
        } else {
            for row in &snapshot.inventory {
                let _ = self.local.grant_item(row.user_id, &row.item_id).await;
            }
        }
        for row in &snapshot.temp_grants {
            let _ = self.local.import_temp_grant(row).await;
        }
        for row in &snapshot.tickets {
            let _ = self.local.import_ticket(row).await;
        }
        // Catalog/news content: in LocalPrimary mode the local
        // copy is authoritative, so only adopt the peer copy
        // when clean (local changes were pushed first; what
        // remains different is a peer-origin fallback change or
        // a new item). A stale peer snapshot taken while local
        // price/news changes are still queued never overwrites.
        if self.mode == SyncMode::Secondary || clean {
            for item in &snapshot.catalog {
                let _ = self.local.upsert_catalog_item(item).await;
            }
            for item in &snapshot.news {
                let _ = self.local.import_news(item).await;
            }
        }
        if clean {
            let remote_ids: std::collections::HashSet<Uuid> =
                snapshot.news.iter().map(|n| n.id).collect();
            if let Ok(local_news) = self.local.admin_list_news(100).await {
                for item in local_news {
                    if !remote_ids.contains(&item.id) {
                        let _ = self.local.delete_news(item.id).await;
                    }
                }
            }
        }
        for row in &snapshot.user_news {
            let _ = self.local.import_user_news(row).await;
        }
        for row in &snapshot.mission_progress {
            let _ = self.local.import_mission_progress(row).await;
        }
        for spin in &snapshot.wheel_spins {
            let _ = self.local.record_wheel_spin(spin).await;
        }
        for row in &snapshot.bot_profiles {
            let _ = self.local.import_bot_profile(row).await;
        }
        for row in &snapshot.reports {
            let _ = self.local.import_report(row).await;
        }
        for item in &snapshot.audit {
            let _ = self.local.import_audit(item).await;
        }
        for msg in &snapshot.chat {
            let _ = self.local.record_chat_message(msg).await;
        }
        Ok(report)
    }
}

/// Local-only records as push entries. Ledger shop_purchase /
/// shop_refund rows push as purchase/refund (charge+grant /
/// credit+remove once), never also as a raw ledger delta.
fn diff_entries(
    local: &SyncSnapshot,
    remote: &SyncSnapshot,
    mode: SyncMode,
) -> Vec<OutboxEntry> {
    let local_primary = mode == SyncMode::LocalPrimary;
    let mut out: Vec<OutboxEntry> = Vec::new();
    let mut push = |kind: &str, dedup_key: String, payload: serde_json::Value| {
        if !out.iter().any(|e: &OutboxEntry| e.dedup_key == dedup_key) {
            out.push(OutboxEntry {
                id: Uuid::new_v4(),
                kind: kind.to_string(),
                dedup_key,
                payload,
                created_at: crate::repo::now_unix(),
            });
        }
    };
    let remote_users: std::collections::HashMap<Uuid, &crate::sync_store::SyncUser> =
        remote.users.iter().map(|u| (u.user.id, u)).collect();
    for row in &local.users {
        let newer = match remote_users.get(&row.user.id) {
            None => true,
            Some(r) => {
                row.user.username_changed_at.unwrap_or(0)
                    > r.user.username_changed_at.unwrap_or(0)
                    || (row.user.username.is_some() && r.user.username.is_none())
                    || (row.user.google_sub.is_some() && r.user.google_sub.is_none())
                    || (row.user.email.is_some() && r.user.email.is_none())
                    || (row.user.device_id.is_some() && r.user.device_id.is_none())
                    // LocalPrimary: local username wins an
                    // equal-timestamp divergence (suffix
                    // resolution adopted locally). Avatar-only
                    // divergence does not diff-push: an
                    // Altare-origin avatar change must not be
                    // reverted; Iran avatar changes queue
                    // user_import in the outbox instead.
                    || (local_primary
                        && row.user.username.is_some()
                        && row.user.username_changed_at.unwrap_or(0)
                            >= r.user.username_changed_at.unwrap_or(0)
                        && row.user.username != r.user.username)
            }
        };
        // Placeholder mirrors (no identity/username) never push
        // over a real primary account.
        let placeholder = row.user.username.is_none()
            && row.user.google_sub.is_none()
            && row.user.email.is_none()
            && row.user.device_id.is_none();
        if newer && !(placeholder && remote_users.contains_key(&row.user.id)) {
            push(
                "user_import",
                format!("user_import:{}", row.user.id),
                serde_json::json!({ "user": row.user }),
            );
        }
        if row.banned {
            if let Some(r) = remote_users.get(&row.user.id) {
                if !r.banned {
                    push(
                        "ban",
                        format!("ban:{}", row.user.id),
                        serde_json::json!({
                            "user_id": row.user.id, "banned": true,
                            "reason": row.ban_reason, "until": row.ban_until,
                        }),
                    );
                }
            }
        }
    }
    let remote_ledger: std::collections::HashSet<String> = remote
        .ledger
        .iter()
        .map(|e| ledger_key(e))
        .collect();
    for entry in &local.ledger {
        if remote_ledger.contains(&ledger_key(entry)) {
            continue;
        }
        match entry.reason.as_str() {
            "shop_purchase" => push(
                "purchase",
                format!("purchase:{}:{}", entry.user_id, entry.reference.clone().unwrap_or_default()),
                serde_json::json!({
                    "user_id": entry.user_id,
                    "item_id": entry.reference.clone().unwrap_or_default(),
                    "price_shahi": -entry.delta_shahi,
                }),
            ),
            "shop_refund" => push(
                "shop_refund",
                format!("shop_refund:{}", entry.reference.clone().unwrap_or_default()),
                serde_json::json!({
                    "ledger_id": entry.reference.clone().unwrap_or_default(),
                    "user_id": entry.user_id,
                    "amount_shahi": entry.delta_shahi,
                }),
            ),
            _ => push(
                "ledger",
                format!("ledger:{}", ledger_key(entry)),
                serde_json::json!({ "entry": entry }),
            ),
        }
    }
    let remote_temp: std::collections::HashSet<(Uuid, String)> = remote
        .temp_grants
        .iter()
        .map(|g| (g.user_id, g.reference.clone()))
        .collect();
    for row in &local.temp_grants {
        if !remote_temp.contains(&(row.user_id, row.reference.clone())) {
            push(
                "grant_temp",
                format!("grant_temp:{}:{}", row.user_id, row.reference),
                serde_json::json!(row),
            );
        }
    }
    let remote_tickets: std::collections::HashMap<(Uuid, String), &crate::sync_store::TicketRow> =
        remote.tickets.iter().map(|t| ((t.user_id, t.grant_reference.clone()), t)).collect();
    for row in &local.tickets {
        match remote_tickets.get(&(row.user_id, row.grant_reference.clone())) {
            None => {
                push(
                    "ticket_grant",
                    format!("ticket_grant:{}:{}", row.user_id, row.grant_reference),
                    serde_json::json!({ "user_id": row.user_id, "reference": row.grant_reference }),
                );
                if let Some(consume) = &row.consume_reference {
                    push(
                        "ticket_consume",
                        format!("ticket_consume:{}:{}", row.user_id, consume),
                        serde_json::json!({ "user_id": row.user_id, "reference": consume }),
                    );
                }
            }
            Some(r) if r.consume_reference.is_none() && row.consume_reference.is_some() => {
                let consume = row.consume_reference.clone().unwrap();
                push(
                    "ticket_consume",
                    format!("ticket_consume:{}:{}", row.user_id, consume),
                    serde_json::json!({ "user_id": row.user_id, "reference": consume }),
                );
            }
            _ => {}
        }
    }
    let remote_xp: std::collections::HashSet<(Uuid, String)> = remote
        .xp_grants
        .iter()
        .map(|g| (g.user_id, g.reference.clone()))
        .collect();
    for row in &local.xp_grants {
        if row.amount > 0 && !remote_xp.contains(&(row.user_id, row.reference.clone())) {
            push(
                "xp",
                format!("xp:{}:{}", row.user_id, row.reference),
                serde_json::json!({
                    "user_id": row.user_id, "amount_xp": row.amount,
                    "reference": row.reference,
                }),
            );
        }
    }
    let remote_news: std::collections::HashSet<Uuid> =
        remote.news.iter().map(|n| n.id).collect();
    for item in &local.news {
        // Only absent news diff-pushes. Same-id content
        // divergence is NOT diff-pushed in either mode:
        // active-active, an Altare-origin news edit must pull
        // in, not be reverted by a stale Iran copy. Iran-origin
        // create/edit/delete queue news_import/news_delete in
        // the outbox and push first, so Iran wins a true
        // both-sides conflict.
        if !remote_news.contains(&item.id) {
            push(
                "news_import",
                format!("news_import:{}", item.id),
                serde_json::json!({ "item": item }),
            );
        }
    }
    if local_primary {
        // Catalog price/active is NOT diff-pushed: active-active,
        // an Altare-origin price change must pull in (clean pull
        // adopts it), not be reverted by a stale Iran copy.
        // Iran-origin price/active changes queue
        // catalog_price/catalog_active in the outbox and push
        // before the pull, so Iran wins a both-sides conflict
        // and a stale peer snapshot never overwrites them.
        // Inventory grants that never reached the outbox (crash
        // window) push as grant_item, unless the peer ledger
        // shows that item was refunded there (a stale local
        // copy must not resurrect a refunded item).
        let refunded_items: std::collections::HashSet<(Uuid, String)> = {
            let purchase_item_by_ledger: std::collections::HashMap<String, (Uuid, String)> =
                remote
                    .ledger
                    .iter()
                    .filter(|e| e.reason == "shop_purchase")
                    .filter_map(|e| {
                        e.reference
                            .clone()
                            .map(|item| (e.id.to_string(), (e.user_id, item)))
                    })
                    .collect();
            remote
                .ledger
                .iter()
                .filter(|e| e.reason == "shop_refund")
                .filter_map(|e| e.reference.as_ref())
                .filter_map(|ledger_id| purchase_item_by_ledger.get(ledger_id).cloned())
                .collect()
        };
        let remote_inventory: std::collections::HashSet<(Uuid, &str)> = remote
            .inventory
            .iter()
            .map(|r| (r.user_id, r.item_id.as_str()))
            .collect();
        for row in &local.inventory {
            if !remote_inventory.contains(&(row.user_id, row.item_id.as_str()))
                && !refunded_items.contains(&(row.user_id, row.item_id.clone()))
            {
                push(
                    "grant_item",
                    format!("grant_item:{}:{}", row.user_id, row.item_id),
                    serde_json::json!({ "user_id": row.user_id, "item_id": row.item_id }),
                );
            }
        }
    }
    let remote_wheel: std::collections::HashSet<String> =
        remote.wheel_spins.iter().map(|s| s.reference.clone()).collect();
    for spin in &local.wheel_spins {
        if !remote_wheel.contains(&spin.reference) {
            push(
                "wheel_spin",
                format!("wheel_spin:{}", spin.reference),
                serde_json::json!(spin),
            );
        }
    }
    let remote_reports: std::collections::HashSet<Uuid> =
        remote.reports.iter().map(|r| r.report.id).collect();
    for row in &local.reports {
        if !remote_reports.contains(&row.report.id) {
            push(
                "report_import",
                format!("report_import:{}", row.report.id),
                serde_json::json!(row),
            );
        }
    }
    let remote_audit: std::collections::HashSet<Uuid> =
        remote.audit.iter().map(|a| a.id).collect();
    for item in &local.audit {
        if !remote_audit.contains(&item.id) {
            push(
                "audit_import",
                format!("audit_import:{}", item.id),
                serde_json::json!(item),
            );
        }
    }
    let remote_chat: std::collections::HashSet<Uuid> =
        remote.chat.iter().map(|m| m.uuid).collect();
    for msg in &local.chat {
        if !remote_chat.contains(&msg.uuid) {
            push(
                "chat",
                format!("chat:{}", msg.uuid),
                serde_json::json!(msg),
            );
        }
    }
    out
}

fn ledger_key(entry: &LedgerEntry) -> String {
    match &entry.reference {
        Some(reference) => format!("{}:{}:{}", entry.user_id, entry.reason, reference),
        None => format!("id:{}", entry.id),
    }
}

#[async_trait]
impl UserRepository for FallbackAccountRepo {
    async fn create_user(&self, display_name: &str) -> RepoResult<UserRecord> {
        match self.remote.create_user(display_name).await {
            Ok(user) => {
                self.mirror_user(&user).await;
                Ok(user)
            }
            Err(err) if is_primary_down(&err) => {
                let user = self.local.create_user(display_name).await?;
                self.queue(
                    "user_import",
                    format!("user_import:{}", user.id),
                    serde_json::json!({ "user": user }),
                )
                .await;
                Ok(user)
            }
            Err(err) => Err(err),
        }
    }

    async fn get_user(&self, id: Uuid) -> RepoResult<Option<UserRecord>> {
        match self.remote.get_user(id).await {
            Ok(Some(user)) => {
                self.mirror_user(&user).await;
                Ok(Some(user))
            }
            Ok(None) => self.local.get_user(id).await,
            Err(_) => self.local.get_user(id).await,
        }
    }

    async fn get_or_create_google_user(
        &self,
        google_sub: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        self.reconcile_if_queued().await;
        match self.remote.get_or_create_google_user(google_sub, display_name).await {
            Ok(user) => {
                self.mirror_user(&user).await;
                Ok(user)
            }
            Err(err) if is_primary_down(&err) => {
                let user = self.local.get_or_create_google_user(google_sub, display_name).await?;
                self.queue("user_import", format!("user_import:{}", user.id),
                    serde_json::json!({ "user": user })).await;
                Ok(user)
            }
            Err(err) => Err(err),
        }
    }

    async fn get_or_create_device_user(
        &self,
        device_id: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        self.reconcile_if_queued().await;
        match self.remote.get_or_create_device_user(device_id, display_name).await {
            Ok(user) => {
                self.mirror_user(&user).await;
                Ok(user)
            }
            Err(err) if is_primary_down(&err) => {
                let user = self.local.get_or_create_device_user(device_id, display_name).await?;
                self.queue("user_import", format!("user_import:{}", user.id),
                    serde_json::json!({ "user": user })).await;
                Ok(user)
            }
            Err(err) => Err(err),
        }
    }

    async fn get_or_create_email_user(
        &self,
        email: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        self.reconcile_if_queued().await;
        match self.remote.get_or_create_email_user(email, display_name).await {
            Ok(user) => {
                self.mirror_user(&user).await;
                Ok(user)
            }
            Err(err) if is_primary_down(&err) => {
                let user = self.local.get_or_create_email_user(email, display_name).await?;
                self.queue("user_import", format!("user_import:{}", user.id),
                    serde_json::json!({ "user": user })).await;
                Ok(user)
            }
            Err(err) => Err(err),
        }
    }

    async fn username_taken(&self, username: &str, except: Option<Uuid>) -> RepoResult<bool> {
        match self.remote.username_taken(username, except).await {
            Ok(taken) => Ok(taken),
            Err(_) => self.local.username_taken(username, except).await,
        }
    }

    async fn set_username(
        &self,
        id: Uuid,
        username: &str,
        avatar_id: i64,
    ) -> RepoResult<UserRecord> {
        self.reconcile_if_queued().await;
        match self.remote.set_username(id, username, avatar_id).await {
            Ok(user) => {
                let _ = self.local.apply_resolved_user(&user).await;
                Ok(user)
            }
            Err(err) if is_primary_down(&err) => {
                self.ensure_local_user(id).await;
                let user = self.local.set_username(id, username, avatar_id).await?;
                self.queue("user_import", format!("user_import:{}", user.id),
                    serde_json::json!({ "user": user })).await;
                Ok(user)
            }
            Err(err) => Err(err),
        }
    }

    async fn set_avatar(&self, id: Uuid, avatar_id: i64) -> RepoResult<UserRecord> {
        match self.remote.set_avatar(id, avatar_id).await {
            Ok(user) => {
                self.mirror_user(&user).await;
                Ok(user)
            }
            Err(err) if is_primary_down(&err) => {
                self.ensure_local_user(id).await;
                let user = self.local.set_avatar(id, avatar_id).await?;
                self.queue("user_import", format!("user_import:{}", user.id),
                    serde_json::json!({ "user": user })).await;
                Ok(user)
            }
            Err(err) => Err(err),
        }
    }

    async fn find_google_user(&self, google_sub: &str) -> RepoResult<Option<UserRecord>> {
        match self.remote.find_google_user(google_sub).await {
            Ok(Some(user)) => {
                self.mirror_user(&user).await;
                Ok(Some(user))
            }
            Ok(None) => self.local.find_google_user(google_sub).await,
            Err(_) => self.local.find_google_user(google_sub).await,
        }
    }

    async fn find_email_user(&self, email: &str) -> RepoResult<Option<UserRecord>> {
        match self.remote.find_email_user(email).await {
            Ok(Some(user)) => {
                self.mirror_user(&user).await;
                Ok(Some(user))
            }
            Ok(None) => self.local.find_email_user(email).await,
            Err(_) => self.local.find_email_user(email).await,
        }
    }

    async fn find_device_user(&self, device_id: &str) -> RepoResult<Option<UserRecord>> {
        match self.remote.find_device_user(device_id).await {
            Ok(Some(user)) => {
                self.mirror_user(&user).await;
                Ok(Some(user))
            }
            Ok(None) => self.local.find_device_user(device_id).await,
            Err(_) => self.local.find_device_user(device_id).await,
        }
    }

    async fn find_username_user(&self, username: &str) -> RepoResult<Option<UserRecord>> {
        match self.remote.find_username_user(username).await {
            Ok(Some(user)) => {
                self.mirror_user(&user).await;
                Ok(Some(user))
            }
            Ok(None) => self.local.find_username_user(username).await,
            Err(_) => self.local.find_username_user(username).await,
        }
    }

    async fn update_user_identity(&self, user: &UserRecord) -> RepoResult<UserRecord> {
        self.reconcile_if_queued().await;
        match self.remote.update_user_identity(user).await {
            Ok(updated) => {
                let _ = self.local.apply_resolved_user(&updated).await;
                Ok(updated)
            }
            Err(err) if is_primary_down(&err) => {
                self.ensure_local_user(user.id).await;
                let updated = self.local.update_user_identity(user).await?;
                self.queue("user_import", format!("user_import:{}", updated.id),
                    serde_json::json!({ "user": updated })).await;
                Ok(updated)
            }
            Err(err) => Err(err),
        }
    }
}

#[async_trait]
impl WalletRepository for FallbackAccountRepo {
    async fn balance(&self, user_id: Uuid) -> RepoResult<i64> {
        self.reconcile_if_queued().await;
        match self.remote.balance(user_id).await {
            Ok(balance) => {
                self.mirror_ledger(user_id).await;
                Ok(balance)
            }
            Err(_) => self.local.balance(user_id).await,
        }
    }

    async fn credit(
        &self,
        user_id: Uuid,
        amount_shahi: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        self.delta(user_id, amount_shahi, reason, reference).await
    }

    async fn debit(
        &self,
        user_id: Uuid,
        amount_shahi: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        self.delta(user_id, -amount_shahi, reason, reference).await
    }

    async fn ledger(&self, user_id: Uuid) -> RepoResult<Vec<LedgerEntry>> {
        self.reconcile_if_queued().await;
        match self.remote.ledger(user_id).await {
            Ok(entries) => {
                for entry in &entries {
                    let _ = self.local.import_ledger_entry(entry).await;
                }
                // Local-only entries (still queued/conflicted)
                // stay visible: the ledger is the union.
                let mut merged = entries;
                if let Ok(local_entries) = self.local.ledger(user_id).await {
                    for entry in local_entries {
                        if !merged.iter().any(|e| ledger_key(e) == ledger_key(&entry)) {
                            merged.push(entry);
                        }
                    }
                }
                merged.sort_by_key(|e| e.created_at);
                Ok(merged)
            }
            Err(_) => self.local.ledger(user_id).await,
        }
    }

    async fn grant_item(&self, user_id: Uuid, item_id: &str) -> RepoResult<()> {
        match self.remote.grant_item(user_id, item_id).await {
            Ok(()) => {
                self.ensure_local_user(user_id).await;
                self.local.grant_item(user_id, item_id).await
            }
            Err(err) if is_primary_down(&err) => {
                self.ensure_local_user(user_id).await;
                self.local.grant_item(user_id, item_id).await?;
                self.queue("grant_item", format!("grant_item:{user_id}:{item_id}"),
                    serde_json::json!({ "user_id": user_id, "item_id": item_id })).await;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    async fn inventory(&self, user_id: Uuid) -> RepoResult<Vec<String>> {
        self.reconcile_if_queued().await;
        match self.remote.inventory(user_id).await {
            Ok(items) => {
                self.ensure_local_user(user_id).await;
                if let Ok(permanent) = self.remote.permanent_inventory(user_id).await {
                    let queued = self.local.outbox_list(1).await
                        .map(|v| !v.is_empty()).unwrap_or(false);
                    if queued {
                        for item in &permanent {
                            let _ = self.local.grant_item(user_id, item).await;
                        }
                    } else {
                        let _ = self.local.set_inventory(user_id, &permanent).await;
                    }
                }
                Ok(items)
            }
            Err(_) => self.local.inventory(user_id).await,
        }
    }

    async fn permanent_inventory(&self, user_id: Uuid) -> RepoResult<Vec<String>> {
        match self.remote.permanent_inventory(user_id).await {
            Ok(items) => {
                self.ensure_local_user(user_id).await;
                let queued = self.local.outbox_list(1).await
                    .map(|v| !v.is_empty()).unwrap_or(false);
                if queued {
                    for item in &items {
                        let _ = self.local.grant_item(user_id, item).await;
                    }
                } else {
                    let _ = self.local.set_inventory(user_id, &items).await;
                }
                Ok(items)
            }
            Err(_) => self.local.permanent_inventory(user_id).await,
        }
    }

    async fn grant_temp_item(
        &self,
        user_id: Uuid,
        item_id: &str,
        expires_at: i64,
        reference: &str,
    ) -> RepoResult<()> {
        match self.remote.grant_temp_item(user_id, item_id, expires_at, reference).await {
            Ok(()) => self.local.grant_temp_item(user_id, item_id, expires_at, reference).await,
            Err(err) if is_primary_down(&err) => {
                self.local.grant_temp_item(user_id, item_id, expires_at, reference).await?;
                self.queue("grant_temp", format!("grant_temp:{user_id}:{reference}"),
                    serde_json::json!({
                        "user_id": user_id, "item_id": item_id,
                        "expires_at": expires_at, "reference": reference,
                    })).await;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    async fn grant_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<()> {
        match self.remote.grant_entry_ticket(user_id, reference).await {
            Ok(()) => self.local.grant_entry_ticket(user_id, reference).await,
            Err(err) if is_primary_down(&err) => {
                self.local.grant_entry_ticket(user_id, reference).await?;
                self.queue("ticket_grant", format!("ticket_grant:{user_id}:{reference}"),
                    serde_json::json!({ "user_id": user_id, "reference": reference })).await;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    async fn entry_ticket_count(&self, user_id: Uuid) -> RepoResult<i64> {
        self.reconcile_if_queued().await;
        match self.remote.entry_ticket_count(user_id).await {
            Ok(count) => Ok(count),
            Err(_) => self.local.entry_ticket_count(user_id).await,
        }
    }

    async fn consume_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<bool> {
        self.reconcile_if_queued().await;
        match self.remote.consume_entry_ticket(user_id, reference).await {
            Ok(consumed) => {
                if consumed {
                    let _ = self.local.consume_entry_ticket(user_id, reference).await;
                }
                Ok(consumed)
            }
            Err(err) if is_primary_down(&err) => {
                let consumed = self.local.consume_entry_ticket(user_id, reference).await?;
                if consumed {
                    self.queue("ticket_consume",
                        format!("ticket_consume:{user_id}:{reference}"),
                        serde_json::json!({ "user_id": user_id, "reference": reference })).await;
                }
                Ok(consumed)
            }
            Err(err) => Err(err),
        }
    }

    async fn release_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<bool> {
        match self.remote.release_entry_ticket(user_id, reference).await {
            Ok(released) => {
                if released {
                    let _ = self.local.release_entry_ticket(user_id, reference).await;
                }
                Ok(released)
            }
            Err(err) if is_primary_down(&err) => {
                let released = self.local.release_entry_ticket(user_id, reference).await?;
                if released {
                    self.queue("ticket_release",
                        format!("ticket_release:{user_id}:{reference}"),
                        serde_json::json!({ "user_id": user_id, "reference": reference })).await;
                }
                Ok(released)
            }
            Err(err) => Err(err),
        }
    }

    async fn catalog_item(
        &self,
        item_id: &str,
    ) -> RepoResult<Option<crate::repo::CatalogItem>> {
        match self.remote.catalog_item(item_id).await {
            Ok(item) => {
                if let Some(item) = &item {
                    let _ = self.local.upsert_catalog_item(item).await;
                }
                Ok(item)
            }
            Err(_) => self.local.catalog_item(item_id).await,
        }
    }

    async fn catalog(&self) -> RepoResult<Vec<crate::repo::CatalogItem>> {
        match self.remote.catalog().await {
            Ok(items) => {
                for item in &items {
                    let _ = self.local.upsert_catalog_item(item).await;
                }
                Ok(items)
            }
            Err(_) => self.local.catalog().await,
        }
    }

    async fn purchase_item(
        &self,
        user_id: Uuid,
        item_id: &str,
        price_shahi: i64,
    ) -> RepoResult<(i64, bool)> {
        self.reconcile_if_queued().await;
        match self.remote.purchase_item(user_id, item_id, price_shahi).await {
            Ok((balance, already_owned)) => {
                self.ensure_local_user(user_id).await;
                if already_owned {
                    let _ = self.local.grant_item(user_id, item_id).await;
                } else {
                    // Mirror the charge as the same ledger entry
                    // (reason+reference), never a second charge.
                    let entry = LedgerEntry {
                        id: Uuid::new_v4(),
                        user_id,
                        delta_shahi: -price_shahi,
                        balance_after: balance,
                        reason: "shop_purchase".to_string(),
                        reference: Some(item_id.to_string()),
                        created_at: crate::repo::now_unix(),
                    };
                    let _ = self.local.import_ledger_entry(&entry).await;
                    let _ = self.local.grant_item(user_id, item_id).await;
                }
                Ok((balance, already_owned))
            }
            Err(err) if is_primary_down(&err) => {
                self.ensure_local_user(user_id).await;
                // Local mirror purchase: fail-closed on the
                // mirrored balance, charge+grant atomically.
                let result = self.local.purchase_item(user_id, item_id, price_shahi).await?;
                if !result.1 {
                    self.queue("purchase", format!("purchase:{user_id}:{item_id}"),
                        serde_json::json!({
                            "user_id": user_id, "item_id": item_id,
                            "price_shahi": price_shahi,
                        })).await;
                }
                Ok(result)
            }
            Err(err) => Err(err),
        }
    }
}

impl FallbackAccountRepo {
    async fn delta(
        &self,
        user_id: Uuid,
        delta: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        if delta == 0 {
            return Err(RepoError("zero شاهی delta".into()));
        }
        self.reconcile_if_queued().await;
        // A reference is what makes the entry idempotent on
        // both servers; generate one when the caller has none.
        let reference = reference
            .map(str::to_string)
            .unwrap_or_else(|| format!("sync:{}", Uuid::new_v4()));
        let remote_result = if delta > 0 {
            self.remote.credit(user_id, delta, reason, Some(&reference)).await
        } else {
            self.remote.debit(user_id, -delta, reason, Some(&reference)).await
        };
        match remote_result {
            Ok(balance) => {
                self.ensure_local_user(user_id).await;
                let entry = LedgerEntry {
                    id: Uuid::new_v4(),
                    user_id,
                    delta_shahi: delta,
                    balance_after: balance,
                    reason: reason.to_string(),
                    reference: Some(reference),
                    created_at: crate::repo::now_unix(),
                };
                let _ = self.local.import_ledger_entry(&entry).await;
                Ok(balance)
            }
            Err(err) if is_primary_down(&err) => {
                self.ensure_local_user(user_id).await;
                let balance = if delta > 0 {
                    self.local.credit(user_id, delta, reason, Some(&reference)).await?
                } else {
                    // Fail-closed against the mirrored balance.
                    self.local.debit(user_id, -delta, reason, Some(&reference)).await?
                };
                if let Ok(entries) = self.local.ledger(user_id).await {
                    if let Some(entry) = entries.iter().find(|e| {
                        e.reason == reason && e.reference.as_deref() == Some(reference.as_str())
                    }) {
                        self.queue(
                            "ledger",
                            format!("ledger:{}", ledger_key(entry)),
                            serde_json::json!({ "entry": entry }),
                        )
                        .await;
                    }
                }
                Ok(balance)
            }
            Err(err) => Err(err),
        }
    }
}

#[async_trait]
impl RatingRepository for FallbackAccountRepo {
    async fn rating(&self, user_id: Uuid) -> RepoResult<RatingRecord> {
        self.reconcile_if_queued().await;
        match self.remote.rating(user_id).await {
            Ok(record) => {
                self.ensure_local_user(user_id).await;
                let _ = self.local.import_rating(&record).await;
                Ok(record)
            }
            Err(_) => self.local.rating(user_id).await,
        }
    }

    async fn add_xp(&self, user_id: Uuid, amount: i64, reference: &str) -> RepoResult<i64> {
        self.reconcile_if_queued().await;
        match self.remote.add_xp(user_id, amount, reference).await {
            Ok(xp) => {
                self.ensure_local_user(user_id).await;
                let _ = self.local.add_xp(user_id, amount, reference).await;
                Ok(xp)
            }
            Err(err) if is_primary_down(&err) => {
                self.ensure_local_user(user_id).await;
                let xp = self.local.add_xp(user_id, amount, reference).await?;
                self.queue("xp", format!("xp:{user_id}:{reference}"),
                    serde_json::json!({
                        "user_id": user_id, "amount_xp": amount, "reference": reference,
                    })).await;
                Ok(xp)
            }
            Err(err) => Err(err),
        }
    }

    async fn apply_match_rating(
        &self,
        match_id: Uuid,
        players: &serde_json::Value,
        winner_team: i16,
    ) -> RepoResult<Vec<(Uuid, i64)>> {
        self.reconcile_if_queued().await;
        match self.remote.apply_match_rating(match_id, players, winner_team).await {
            Ok(changes) => {
                let _ = self.local.mark_rating_applied(match_id).await;
                for (_, user_id) in crate::repo::human_seats(players) {
                    self.ensure_local_user(user_id).await;
                    if let Ok(record) = self.remote.rating(user_id).await {
                        let _ = self.local.import_rating(&record).await;
                    }
                }
                Ok(changes)
            }
            Err(err) if is_primary_down(&err) => {
                for (_, user_id) in crate::repo::human_seats(players) {
                    self.ensure_local_user(user_id).await;
                }
                let changes = self
                    .local
                    .apply_match_rating(match_id, players, winner_team)
                    .await?;
                self.queue("rating_match", format!("rating_match:{match_id}"),
                    serde_json::json!({
                        "match_id": match_id, "players": players,
                        "winner_team": winner_team,
                    })).await;
                Ok(changes)
            }
            Err(err) => Err(err),
        }
    }

    async fn leaderboard(&self, limit: usize) -> RepoResult<Vec<RatingRecord>> {
        self.reconcile_if_queued().await;
        match self.remote.leaderboard(limit).await {
            Ok(rows) => {
                for record in &rows {
                    self.ensure_local_user(record.user_id).await;
                    let _ = self.local.import_rating(record).await;
                }
                Ok(rows)
            }
            Err(_) => self.local.leaderboard(limit).await,
        }
    }

    async fn merge_rating(&self, canonical: Uuid, other: Uuid) -> RepoResult<()> {
        match self.remote.merge_rating(canonical, other).await {
            Ok(()) => self.local.merge_rating(canonical, other).await,
            Err(err) if is_primary_down(&err) => {
                self.local.merge_rating(canonical, other).await?;
                self.queue("rating_merge", format!("rating_merge:{canonical}:{other}"),
                    serde_json::json!({ "canonical_id": canonical, "other_id": other })).await;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    async fn bot_profile(
        &self,
        user_id: Uuid,
        game: &str,
    ) -> RepoResult<hokm_engine::adaptive::BotProfile> {
        match self.remote.bot_profile(user_id, game).await {
            Ok(profile) => {
                self.ensure_local_user(user_id).await;
                let _ = self.local.import_bot_profile(&crate::sync_store::BotProfileRow {
                    user_id,
                    game: game.to_string(),
                    profile: profile.clone(),
                }).await;
                Ok(profile)
            }
            Err(_) => self.local.bot_profile(user_id, game).await,
        }
    }

    async fn apply_bot_learning(
        &self,
        match_id: Uuid,
        game: &str,
        players: &serde_json::Value,
        winner_team: i16,
        scores: &serde_json::Value,
        action_log: &serde_json::Value,
    ) -> RepoResult<()> {
        match self
            .remote
            .apply_bot_learning(match_id, game, players, winner_team, scores, action_log)
            .await
        {
            Ok(()) => {
                for (_, user_id) in crate::repo::human_seats(players) {
                    self.ensure_local_user(user_id).await;
                }
                self.local
                    .apply_bot_learning(match_id, game, players, winner_team, scores, action_log)
                    .await
            }
            Err(err) if is_primary_down(&err) => {
                for (_, user_id) in crate::repo::human_seats(players) {
                    self.ensure_local_user(user_id).await;
                }
                self.local
                    .apply_bot_learning(match_id, game, players, winner_team, scores, action_log)
                    .await?;
                self.queue("bot_learning", format!("bot_learning:{match_id}"),
                    serde_json::json!({
                        "match_id": match_id, "game": game, "players": players,
                        "winner_team": winner_team, "scores": scores,
                        "action_log": action_log,
                    })).await;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
}

#[async_trait]
impl AdminRepository for FallbackAccountRepo {
    async fn admin_stats(&self, now: i64) -> RepoResult<crate::repo::AdminStats> {
        match self.remote.admin_stats(now).await {
            Ok(stats) => Ok(stats),
            Err(_) => self.local.admin_stats(now).await,
        }
    }
    async fn admin_list_users(
        &self,
        query: &str,
        limit: i64,
        offset: i64,
        sort: &str,
        filter: &str,
    ) -> RepoResult<Vec<crate::repo::AdminUser>> {
        match self.remote.admin_list_users(query, limit, offset, sort, filter).await {
            Ok(users) => {
                for u in &users {
                    let _ = self.local.import_sync_user(&crate::sync_store::SyncUser {
                        user: UserRecord {
                            id: u.id,
                            display_name: u.display_name.clone(),
                            username: u.username.clone(),
                            google_sub: None,
                            email: u.email.clone(),
                            device_id: None,
                            avatar_id: u.avatar_id,
                            created_at: u.created_at,
                            username_changed_at: None,
                        },
                        last_seen_at: u.last_seen_at,
                        banned: u.banned,
                        ban_reason: u.ban_reason.clone(),
                        ban_until: u.ban_until,
                    }).await;
                }
                Ok(users)
            }
            Err(_) => self.local.admin_list_users(query, limit, offset, sort, filter).await,
        }
    }
    async fn admin_trends(
        &self,
        now: i64,
        days: i64,
    ) -> RepoResult<Vec<crate::repo::AdminTrendDay>> {
        match self.remote.admin_trends(now, days).await {
            Ok(rows) => Ok(rows),
            Err(_) => self.local.admin_trends(now, days).await,
        }
    }
    async fn admin_user_detail(
        &self,
        id: Uuid,
    ) -> RepoResult<Option<crate::repo::AdminUserDetail>> {
        match self.remote.admin_user_detail(id).await {
            Ok(detail) => Ok(detail),
            Err(_) => self.local.admin_user_detail(id).await,
        }
    }
    async fn admin_reports(&self, limit: i64) -> RepoResult<Vec<crate::repo::AdminReport>> {
        match self.remote.admin_reports(limit).await {
            Ok(rows) => Ok(rows),
            Err(_) => self.local.admin_reports(limit).await,
        }
    }
    async fn admin_set_report_status(&self, id: Uuid, status: &str) -> RepoResult<bool> {
        match self.remote.admin_set_report_status(id, status).await {
            Ok(done) => {
                let _ = self.local.admin_set_report_status(id, status).await;
                Ok(done)
            }
            Err(err) if is_primary_down(&err) => {
                let done = self.local.admin_set_report_status(id, status).await?;
                self.queue("report_status", format!("report_status:{id}:{status}"),
                    serde_json::json!({ "id": id, "status": status })).await;
                Ok(done)
            }
            Err(err) => Err(err),
        }
    }
    async fn admin_audit_list(&self, limit: i64) -> RepoResult<Vec<crate::repo::AdminAudit>> {
        match self.remote.admin_audit_list(limit).await {
            Ok(rows) => {
                for item in &rows {
                    let _ = self.local.import_audit(item).await;
                }
                Ok(rows)
            }
            Err(_) => self.local.admin_audit_list(limit).await,
        }
    }
    async fn admin_audit_add(&self, action: &str, detail: &str) -> RepoResult<()> {
        // One audit row with one UUID on both servers: write
        // locally, queue the push, reconcile in the background.
        let item = crate::repo::AdminAudit {
            id: Uuid::new_v4(),
            action: action.to_string(),
            detail: detail.to_string(),
            created_at: crate::repo::now_unix(),
        };
        self.local.import_audit(&item).await?;
        self.queue("audit_import", format!("audit_import:{}", item.id),
            serde_json::json!(item)).await;
        Ok(())
    }
    async fn admin_set_banned(
        &self,
        id: Uuid,
        banned: bool,
        reason: Option<&str>,
        until: Option<i64>,
    ) -> RepoResult<bool> {
        match self.remote.admin_set_banned(id, banned, reason, until).await {
            Ok(done) => {
                self.ensure_local_user(id).await;
                let _ = self.local.admin_set_banned(id, banned, reason, until).await;
                Ok(done)
            }
            Err(err) if is_primary_down(&err) => {
                self.ensure_local_user(id).await;
                let done = self.local.admin_set_banned(id, banned, reason, until).await?;
                self.queue("ban", format!("ban:{id}:{}:{}", banned, crate::repo::now_unix()),
                    serde_json::json!({
                        "user_id": id, "banned": banned, "reason": reason, "until": until,
                    })).await;
                Ok(done)
            }
            Err(err) => Err(err),
        }
    }
    async fn admin_is_banned(&self, id: Uuid) -> RepoResult<bool> {
        match self.remote.admin_is_banned(id).await {
            Ok(banned) => Ok(banned),
            Err(_) => self.local.admin_is_banned(id).await,
        }
    }
    async fn admin_touch_last_seen(&self, id: Uuid, now: i64) -> RepoResult<()> {
        self.ensure_local_user(id).await;
        let _ = self.local.admin_touch_last_seen(id, now).await;
        match self.remote.admin_touch_last_seen(id, now).await {
            Ok(()) => Ok(()),
            Err(err) if is_primary_down(&err) => {
                self.queue("touch", format!("touch:{id}"),
                    serde_json::json!({ "user_id": id, "now": now })).await;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
    async fn list_news(&self, limit: i64) -> RepoResult<Vec<crate::repo::NewsItem>> {
        self.reconcile_if_queued().await;
        match self.remote.list_news(limit).await {
            Ok(items) => {
                for item in &items {
                    let _ = self.local.import_news(item).await;
                }
                Ok(items)
            }
            Err(_) => self.local.list_news(limit).await,
        }
    }
    async fn admin_list_news(&self, limit: i64) -> RepoResult<Vec<crate::repo::NewsItem>> {
        self.reconcile_if_queued().await;
        match self.remote.admin_list_news(limit).await {
            Ok(items) => {
                for item in &items {
                    let _ = self.local.import_news(item).await;
                }
                Ok(items)
            }
            Err(_) => self.local.admin_list_news(limit).await,
        }
    }
    async fn create_news(
        &self,
        title: &str,
        body: &str,
        publish_at: Option<i64>,
        expires_at: Option<i64>,
    ) -> RepoResult<crate::repo::NewsItem> {
        match self.remote.create_news(title, body, publish_at, expires_at).await {
            Ok(item) => {
                let _ = self.local.import_news(&item).await;
                Ok(item)
            }
            Err(err) if is_primary_down(&err) => {
                let item = self.local.create_news(title, body, publish_at, expires_at).await?;
                self.queue("news_import", format!("news_import:{}", item.id),
                    serde_json::json!({ "item": item })).await;
                Ok(item)
            }
            Err(err) => Err(err),
        }
    }
    async fn delete_news(&self, id: Uuid) -> RepoResult<bool> {
        match self.remote.delete_news(id).await {
            Ok(done) => {
                let _ = self.local.delete_news(id).await;
                Ok(done)
            }
            Err(err) if is_primary_down(&err) => {
                let _ = self.local.delete_news(id).await;
                self.queue("news_delete", format!("news_delete:{id}"),
                    serde_json::json!({ "id": id })).await;
                // Queued: the primary copy dies on reconcile
                // even if it was never mirrored here.
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }
    async fn list_user_news(
        &self,
        user_id: Uuid,
        limit: i64,
    ) -> RepoResult<Vec<crate::repo::NewsItem>> {
        match self.remote.list_user_news(user_id, limit).await {
            Ok(items) => {
                self.ensure_local_user(user_id).await;
                for item in &items {
                    let kind = if item.title == crate::repo::WELCOME_NEWS_TITLE {
                        "welcome"
                    } else {
                        "personal"
                    };
                    let _ = self.local.import_user_news(&crate::sync_store::UserNewsRow {
                        user_id,
                        kind: kind.to_string(),
                        item: item.clone(),
                    }).await;
                }
                Ok(items)
            }
            Err(_) => self.local.list_user_news(user_id, limit).await,
        }
    }
    async fn admin_shop(&self) -> RepoResult<crate::repo::AdminShop> {
        match self.remote.admin_shop().await {
            Ok(shop) => {
                for row in &shop.items {
                    let _ = self.local.upsert_catalog_item(&row.item).await;
                }
                Ok(shop)
            }
            Err(_) => self.local.admin_shop().await,
        }
    }
    async fn admin_shop_set_price(&self, item_id: &str, price: i64) -> RepoResult<bool> {
        match self.remote.admin_shop_set_price(item_id, price).await {
            Ok(done) => {
                let _ = self.local.admin_shop_set_price(item_id, price).await;
                Ok(done)
            }
            Err(err) if is_primary_down(&err) => {
                let done = self.local.admin_shop_set_price(item_id, price).await?;
                self.queue("catalog_price",
                    format!("catalog_price:{item_id}:{price}"),
                    serde_json::json!({ "item_id": item_id, "price": price })).await;
                Ok(done)
            }
            Err(err) => Err(err),
        }
    }
    async fn admin_shop_set_active(&self, item_id: &str, active: bool) -> RepoResult<bool> {
        match self.remote.admin_shop_set_active(item_id, active).await {
            Ok(done) => {
                let _ = self.local.admin_shop_set_active(item_id, active).await;
                Ok(done)
            }
            Err(err) if is_primary_down(&err) => {
                let done = self.local.admin_shop_set_active(item_id, active).await?;
                self.queue("catalog_active",
                    format!("catalog_active:{item_id}:{active}"),
                    serde_json::json!({ "item_id": item_id, "active": active })).await;
                Ok(done)
            }
            Err(err) => Err(err),
        }
    }
    async fn admin_shop_grant(&self, user_id: Uuid, item_id: &str) -> RepoResult<bool> {
        match self.remote.admin_shop_grant(user_id, item_id).await {
            Ok(done) => {
                self.ensure_local_user(user_id).await;
                let _ = self.local.grant_item(user_id, item_id).await;
                Ok(done)
            }
            Err(err) if is_primary_down(&err) => {
                self.ensure_local_user(user_id).await;
                let done = self.local.admin_shop_grant(user_id, item_id).await?;
                self.queue("grant_item", format!("grant_item:{user_id}:{item_id}"),
                    serde_json::json!({ "user_id": user_id, "item_id": item_id })).await;
                Ok(done)
            }
            Err(err) => Err(err),
        }
    }
    async fn admin_shop_refund(&self, ledger_id: Uuid) -> RepoResult<(Uuid, String, i64)> {
        self.reconcile_if_queued().await;
        match self.remote.admin_shop_refund(ledger_id).await {
            Ok((user_id, item_id, amount)) => {
                // Mirror: same refund ledger reference + item removal.
                self.ensure_local_user(user_id).await;
                let entry = LedgerEntry {
                    id: Uuid::new_v4(),
                    user_id,
                    delta_shahi: amount,
                    balance_after: 0,
                    reason: "shop_refund".to_string(),
                    reference: Some(ledger_id.to_string()),
                    created_at: crate::repo::now_unix(),
                };
                let _ = self.local.import_ledger_entry(&entry).await;
                if let Ok(items) = self.local.permanent_inventory(user_id).await {
                    let kept: Vec<String> =
                        items.into_iter().filter(|i| i != &item_id).collect();
                    let _ = self.local.set_inventory(user_id, &kept).await;
                }
                Ok((user_id, item_id, amount))
            }
            Err(err) if is_primary_down(&err) => {
                let (user_id, item_id, amount) =
                    self.local.admin_shop_refund(ledger_id).await?;
                self.queue("shop_refund", format!("shop_refund:{ledger_id}"),
                    serde_json::json!({
                        "ledger_id": ledger_id.to_string(), "user_id": user_id,
                        "item_id": item_id, "amount_shahi": amount,
                    })).await;
                Ok((user_id, item_id, amount))
            }
            Err(err) => Err(err),
        }
    }
}

// ---- Iran-primary: local-authoritative account repo ----
//
// Every read/write lands on the local store; the peer is never
// called synchronously, so a dead/slow peer cannot block login,
// wallet, shop, news, rating or admin. Each write also queues
// an outbox entry (pre-existing kinds only, so an old peer
// binary applies them unchanged) and the background reconcile
// pushes outbox + diff, then pulls the peer snapshot merging
// fallback writes by reference exactly once. See
// docs/two-server-redundancy.md.

pub struct LocalPrimaryAccountRepo {
    inner: FallbackAccountRepo,
}

impl LocalPrimaryAccountRepo {
    pub fn new(
        remote: std::sync::Arc<RemoteAccountRepo>,
        local: std::sync::Arc<dyn LocalAccountRepository>,
    ) -> Self {
        Self {
            inner: FallbackAccountRepo::with_mode(remote, local, SyncMode::LocalPrimary),
        }
    }

    pub fn local(&self) -> std::sync::Arc<dyn LocalAccountRepository> {
        self.inner.local()
    }
    pub fn remote(&self) -> std::sync::Arc<RemoteAccountRepo> {
        self.inner.remote()
    }
    /// Push outbox + local-authority diff to the peer, then pull
    /// and merge its snapshot. Iran-initiated; safe any time.
    pub async fn reconcile(&self) -> RepoResult<ReconcileReport> {
        self.inner.reconcile().await
    }

    async fn queue_user(&self, user: &UserRecord) {
        self.inner
            .queue(
                "user_import",
                format!("user_import:{}", user.id),
                serde_json::json!({ "user": user }),
            )
            .await;
    }
}

#[async_trait]
impl UserRepository for LocalPrimaryAccountRepo {
    async fn create_user(&self, display_name: &str) -> RepoResult<UserRecord> {
        let user = self.inner.local.create_user(display_name).await?;
        self.queue_user(&user).await;
        Ok(user)
    }
    async fn get_user(&self, id: Uuid) -> RepoResult<Option<UserRecord>> {
        self.inner.local.get_user(id).await
    }
    async fn get_or_create_google_user(
        &self,
        google_sub: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        let user = self
            .inner
            .local
            .get_or_create_google_user(google_sub, display_name)
            .await?;
        self.queue_user(&user).await;
        Ok(user)
    }
    async fn get_or_create_device_user(
        &self,
        device_id: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        let user = self
            .inner
            .local
            .get_or_create_device_user(device_id, display_name)
            .await?;
        self.queue_user(&user).await;
        Ok(user)
    }
    async fn get_or_create_email_user(
        &self,
        email: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        let user = self
            .inner
            .local
            .get_or_create_email_user(email, display_name)
            .await?;
        self.queue_user(&user).await;
        Ok(user)
    }
    async fn username_taken(&self, username: &str, except: Option<Uuid>) -> RepoResult<bool> {
        self.inner.local.username_taken(username, except).await
    }
    async fn set_username(
        &self,
        id: Uuid,
        username: &str,
        avatar_id: i64,
    ) -> RepoResult<UserRecord> {
        self.inner.ensure_local_user(id).await;
        let user = self.inner.local.set_username(id, username, avatar_id).await?;
        self.queue_user(&user).await;
        Ok(user)
    }
    async fn set_avatar(&self, id: Uuid, avatar_id: i64) -> RepoResult<UserRecord> {
        self.inner.ensure_local_user(id).await;
        let user = self.inner.local.set_avatar(id, avatar_id).await?;
        self.queue_user(&user).await;
        Ok(user)
    }
    async fn find_google_user(&self, google_sub: &str) -> RepoResult<Option<UserRecord>> {
        self.inner.local.find_google_user(google_sub).await
    }
    async fn find_email_user(&self, email: &str) -> RepoResult<Option<UserRecord>> {
        self.inner.local.find_email_user(email).await
    }
    async fn find_device_user(&self, device_id: &str) -> RepoResult<Option<UserRecord>> {
        self.inner.local.find_device_user(device_id).await
    }
    async fn find_username_user(&self, username: &str) -> RepoResult<Option<UserRecord>> {
        self.inner.local.find_username_user(username).await
    }
    async fn update_user_identity(&self, user: &UserRecord) -> RepoResult<UserRecord> {
        self.inner.ensure_local_user(user.id).await;
        let updated = self.inner.local.update_user_identity(user).await?;
        self.queue_user(&updated).await;
        Ok(updated)
    }
}

impl LocalPrimaryAccountRepo {
    async fn delta(
        &self,
        user_id: Uuid,
        delta: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        if delta == 0 {
            return Err(RepoError("zero شاهی delta".into()));
        }
        // A reference is what makes the entry idempotent on both
        // servers; generate one when the caller has none.
        let reference = reference
            .map(str::to_string)
            .unwrap_or_else(|| format!("sync:{}", Uuid::new_v4()));
        self.inner.ensure_local_user(user_id).await;
        let balance = if delta > 0 {
            self.inner.local.credit(user_id, delta, reason, Some(&reference)).await?
        } else {
            // Fail-closed against the authoritative local balance.
            self.inner.local.debit(user_id, -delta, reason, Some(&reference)).await?
        };
        if let Ok(entries) = self.inner.local.ledger(user_id).await {
            if let Some(entry) = entries.iter().find(|e| {
                e.reason == reason && e.reference.as_deref() == Some(reference.as_str())
            }) {
                self.inner
                    .queue(
                        "ledger",
                        format!("ledger:{}", ledger_key(entry)),
                        serde_json::json!({ "entry": entry }),
                    )
                    .await;
            }
        }
        Ok(balance)
    }
}

#[async_trait]
impl WalletRepository for LocalPrimaryAccountRepo {
    async fn balance(&self, user_id: Uuid) -> RepoResult<i64> {
        self.inner.local.balance(user_id).await
    }
    async fn credit(
        &self,
        user_id: Uuid,
        amount_shahi: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        self.delta(user_id, amount_shahi, reason, reference).await
    }
    async fn debit(
        &self,
        user_id: Uuid,
        amount_shahi: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        self.delta(user_id, -amount_shahi, reason, reference).await
    }
    async fn ledger(&self, user_id: Uuid) -> RepoResult<Vec<LedgerEntry>> {
        self.inner.local.ledger(user_id).await
    }
    async fn grant_item(&self, user_id: Uuid, item_id: &str) -> RepoResult<()> {
        self.inner.ensure_local_user(user_id).await;
        self.inner.local.grant_item(user_id, item_id).await?;
        self.inner
            .queue(
                "grant_item",
                format!("grant_item:{user_id}:{item_id}"),
                serde_json::json!({ "user_id": user_id, "item_id": item_id }),
            )
            .await;
        Ok(())
    }
    async fn inventory(&self, user_id: Uuid) -> RepoResult<Vec<String>> {
        self.inner.local.inventory(user_id).await
    }
    async fn permanent_inventory(&self, user_id: Uuid) -> RepoResult<Vec<String>> {
        self.inner.local.permanent_inventory(user_id).await
    }
    async fn grant_temp_item(
        &self,
        user_id: Uuid,
        item_id: &str,
        expires_at: i64,
        reference: &str,
    ) -> RepoResult<()> {
        self.inner.ensure_local_user(user_id).await;
        self.inner
            .local
            .grant_temp_item(user_id, item_id, expires_at, reference)
            .await?;
        self.inner
            .queue(
                "grant_temp",
                format!("grant_temp:{user_id}:{reference}"),
                serde_json::json!({
                    "user_id": user_id, "item_id": item_id,
                    "expires_at": expires_at, "reference": reference,
                }),
            )
            .await;
        Ok(())
    }
    async fn grant_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<()> {
        self.inner.ensure_local_user(user_id).await;
        self.inner.local.grant_entry_ticket(user_id, reference).await?;
        self.inner
            .queue(
                "ticket_grant",
                format!("ticket_grant:{user_id}:{reference}"),
                serde_json::json!({ "user_id": user_id, "reference": reference }),
            )
            .await;
        Ok(())
    }
    async fn entry_ticket_count(&self, user_id: Uuid) -> RepoResult<i64> {
        self.inner.local.entry_ticket_count(user_id).await
    }
    async fn consume_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<bool> {
        let consumed = self.inner.local.consume_entry_ticket(user_id, reference).await?;
        if consumed {
            self.inner
                .queue(
                    "ticket_consume",
                    format!("ticket_consume:{user_id}:{reference}"),
                    serde_json::json!({ "user_id": user_id, "reference": reference }),
                )
                .await;
        }
        Ok(consumed)
    }
    async fn release_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<bool> {
        let released = self.inner.local.release_entry_ticket(user_id, reference).await?;
        if released {
            self.inner
                .queue(
                    "ticket_release",
                    format!("ticket_release:{user_id}:{reference}"),
                    serde_json::json!({ "user_id": user_id, "reference": reference }),
                )
                .await;
        }
        Ok(released)
    }
    async fn catalog_item(
        &self,
        item_id: &str,
    ) -> RepoResult<Option<crate::repo::CatalogItem>> {
        self.inner.local.catalog_item(item_id).await
    }
    async fn catalog(&self) -> RepoResult<Vec<crate::repo::CatalogItem>> {
        self.inner.local.catalog().await
    }
    async fn purchase_item(
        &self,
        user_id: Uuid,
        item_id: &str,
        price_shahi: i64,
    ) -> RepoResult<(i64, bool)> {
        self.inner.ensure_local_user(user_id).await;
        // Charge+grant atomically on the authoritative balance;
        // pushes as a purchase (never also as its ledger entry).
        let result = self.inner.local.purchase_item(user_id, item_id, price_shahi).await?;
        if !result.1 {
            self.inner
                .queue(
                    "purchase",
                    format!("purchase:{user_id}:{item_id}"),
                    serde_json::json!({
                        "user_id": user_id, "item_id": item_id,
                        "price_shahi": price_shahi,
                    }),
                )
                .await;
        }
        Ok(result)
    }
}

#[async_trait]
impl RatingRepository for LocalPrimaryAccountRepo {
    async fn rating(&self, user_id: Uuid) -> RepoResult<RatingRecord> {
        self.inner.local.rating(user_id).await
    }
    async fn add_xp(&self, user_id: Uuid, amount: i64, reference: &str) -> RepoResult<i64> {
        self.inner.ensure_local_user(user_id).await;
        let xp = self.inner.local.add_xp(user_id, amount, reference).await?;
        self.inner
            .queue(
                "xp",
                format!("xp:{user_id}:{reference}"),
                serde_json::json!({
                    "user_id": user_id, "amount_xp": amount, "reference": reference,
                }),
            )
            .await;
        Ok(xp)
    }
    async fn apply_match_rating(
        &self,
        match_id: Uuid,
        players: &serde_json::Value,
        winner_team: i16,
    ) -> RepoResult<Vec<(Uuid, i64)>> {
        for (_, user_id) in crate::repo::human_seats(players) {
            self.inner.ensure_local_user(user_id).await;
        }
        let changes = self
            .inner
            .local
            .apply_match_rating(match_id, players, winner_team)
            .await?;
        self.inner
            .queue(
                "rating_match",
                format!("rating_match:{match_id}"),
                serde_json::json!({
                    "match_id": match_id, "players": players,
                    "winner_team": winner_team,
                }),
            )
            .await;
        Ok(changes)
    }
    async fn leaderboard(&self, limit: usize) -> RepoResult<Vec<RatingRecord>> {
        self.inner.local.leaderboard(limit).await
    }
    async fn merge_rating(&self, canonical: Uuid, other: Uuid) -> RepoResult<()> {
        self.inner.local.merge_rating(canonical, other).await?;
        self.inner
            .queue(
                "rating_merge",
                format!("rating_merge:{canonical}:{other}"),
                serde_json::json!({ "canonical_id": canonical, "other_id": other }),
            )
            .await;
        Ok(())
    }
    async fn bot_profile(
        &self,
        user_id: Uuid,
        game: &str,
    ) -> RepoResult<hokm_engine::adaptive::BotProfile> {
        self.inner.local.bot_profile(user_id, game).await
    }
    async fn apply_bot_learning(
        &self,
        match_id: Uuid,
        game: &str,
        players: &serde_json::Value,
        winner_team: i16,
        scores: &serde_json::Value,
        action_log: &serde_json::Value,
    ) -> RepoResult<()> {
        for (_, user_id) in crate::repo::human_seats(players) {
            self.inner.ensure_local_user(user_id).await;
        }
        self.inner
            .local
            .apply_bot_learning(match_id, game, players, winner_team, scores, action_log)
            .await?;
        self.inner
            .queue(
                "bot_learning",
                format!("bot_learning:{match_id}"),
                serde_json::json!({
                    "match_id": match_id, "game": game, "players": players,
                    "winner_team": winner_team, "scores": scores,
                    "action_log": action_log,
                }),
            )
            .await;
        Ok(())
    }
}

#[async_trait]
impl AdminRepository for LocalPrimaryAccountRepo {
    async fn admin_stats(&self, now: i64) -> RepoResult<crate::repo::AdminStats> {
        self.inner.local.admin_stats(now).await
    }
    async fn admin_list_users(
        &self,
        query: &str,
        limit: i64,
        offset: i64,
        sort: &str,
        filter: &str,
    ) -> RepoResult<Vec<crate::repo::AdminUser>> {
        self.inner.local.admin_list_users(query, limit, offset, sort, filter).await
    }
    async fn admin_trends(
        &self,
        now: i64,
        days: i64,
    ) -> RepoResult<Vec<crate::repo::AdminTrendDay>> {
        self.inner.local.admin_trends(now, days).await
    }
    async fn admin_user_detail(
        &self,
        id: Uuid,
    ) -> RepoResult<Option<crate::repo::AdminUserDetail>> {
        self.inner.local.admin_user_detail(id).await
    }
    async fn admin_reports(&self, limit: i64) -> RepoResult<Vec<crate::repo::AdminReport>> {
        self.inner.local.admin_reports(limit).await
    }
    async fn admin_set_report_status(&self, id: Uuid, status: &str) -> RepoResult<bool> {
        let done = self.inner.local.admin_set_report_status(id, status).await?;
        self.inner
            .queue(
                "report_status",
                format!("report_status:{id}"),
                serde_json::json!({ "id": id, "status": status }),
            )
            .await;
        Ok(done)
    }
    async fn admin_audit_list(&self, limit: i64) -> RepoResult<Vec<crate::repo::AdminAudit>> {
        self.inner.local.admin_audit_list(limit).await
    }
    async fn admin_audit_add(&self, action: &str, detail: &str) -> RepoResult<()> {
        // One audit row with one UUID on both servers.
        let item = crate::repo::AdminAudit {
            id: Uuid::new_v4(),
            action: action.to_string(),
            detail: detail.to_string(),
            created_at: crate::repo::now_unix(),
        };
        self.inner.local.import_audit(&item).await?;
        self.inner
            .queue(
                "audit_import",
                format!("audit_import:{}", item.id),
                serde_json::json!(item),
            )
            .await;
        Ok(())
    }
    async fn admin_set_banned(
        &self,
        id: Uuid,
        banned: bool,
        reason: Option<&str>,
        until: Option<i64>,
    ) -> RepoResult<bool> {
        self.inner.ensure_local_user(id).await;
        let done = self.inner.local.admin_set_banned(id, banned, reason, until).await?;
        // Latest ban state wins: one queued entry per user.
        self.inner
            .queue(
                "ban",
                format!("ban:{id}"),
                serde_json::json!({
                    "user_id": id, "banned": banned, "reason": reason, "until": until,
                }),
            )
            .await;
        Ok(done)
    }
    async fn admin_is_banned(&self, id: Uuid) -> RepoResult<bool> {
        self.inner.local.admin_is_banned(id).await
    }
    async fn admin_touch_last_seen(&self, id: Uuid, now: i64) -> RepoResult<()> {
        self.inner.ensure_local_user(id).await;
        self.inner.local.admin_touch_last_seen(id, now).await?;
        self.inner
            .queue(
                "touch",
                format!("touch:{id}"),
                serde_json::json!({ "user_id": id, "now": now }),
            )
            .await;
        Ok(())
    }
    async fn list_news(&self, limit: i64) -> RepoResult<Vec<crate::repo::NewsItem>> {
        self.inner.local.list_news(limit).await
    }
    async fn admin_list_news(&self, limit: i64) -> RepoResult<Vec<crate::repo::NewsItem>> {
        self.inner.local.admin_list_news(limit).await
    }
    async fn create_news(
        &self,
        title: &str,
        body: &str,
        publish_at: Option<i64>,
        expires_at: Option<i64>,
    ) -> RepoResult<crate::repo::NewsItem> {
        let item = self.inner.local.create_news(title, body, publish_at, expires_at).await?;
        self.inner
            .queue(
                "news_import",
                format!("news_import:{}", item.id),
                serde_json::json!({ "item": item }),
            )
            .await;
        Ok(item)
    }
    async fn delete_news(&self, id: Uuid) -> RepoResult<bool> {
        let _ = self.inner.local.delete_news(id).await;
        // Queued even when not present locally: the peer copy
        // (fallback-created, not yet pulled) must die too, and
        // the queued delete stops a stale pull resurrecting it.
        self.inner
            .queue(
                "news_delete",
                format!("news_delete:{id}"),
                serde_json::json!({ "id": id }),
            )
            .await;
        Ok(true)
    }
    async fn list_user_news(
        &self,
        user_id: Uuid,
        limit: i64,
    ) -> RepoResult<Vec<crate::repo::NewsItem>> {
        self.inner.local.list_user_news(user_id, limit).await
    }
    async fn admin_shop(&self) -> RepoResult<crate::repo::AdminShop> {
        self.inner.local.admin_shop().await
    }
    async fn admin_shop_set_price(&self, item_id: &str, price: i64) -> RepoResult<bool> {
        let done = self.inner.local.admin_shop_set_price(item_id, price).await?;
        // Latest price wins: one queued entry per item.
        self.inner
            .queue(
                "catalog_price",
                format!("catalog_price:{item_id}"),
                serde_json::json!({ "item_id": item_id, "price": price }),
            )
            .await;
        Ok(done)
    }
    async fn admin_shop_set_active(&self, item_id: &str, active: bool) -> RepoResult<bool> {
        let done = self.inner.local.admin_shop_set_active(item_id, active).await?;
        self.inner
            .queue(
                "catalog_active",
                format!("catalog_active:{item_id}"),
                serde_json::json!({ "item_id": item_id, "active": active }),
            )
            .await;
        Ok(done)
    }
    async fn admin_shop_grant(&self, user_id: Uuid, item_id: &str) -> RepoResult<bool> {
        self.inner.ensure_local_user(user_id).await;
        let done = self.inner.local.admin_shop_grant(user_id, item_id).await?;
        self.inner
            .queue(
                "grant_item",
                format!("grant_item:{user_id}:{item_id}"),
                serde_json::json!({ "user_id": user_id, "item_id": item_id }),
            )
            .await;
        Ok(done)
    }
    async fn admin_shop_refund(&self, ledger_id: Uuid) -> RepoResult<(Uuid, String, i64)> {
        let (user_id, item_id, amount) =
            self.inner.local.admin_shop_refund(ledger_id).await?;
        self.inner
            .queue(
                "shop_refund",
                format!("shop_refund:{ledger_id}"),
                serde_json::json!({
                    "ledger_id": ledger_id.to_string(), "user_id": user_id,
                    "item_id": item_id, "amount_shahi": amount,
                }),
            )
            .await;
        Ok((user_id, item_id, amount))
    }
}

/// Bug/crash logs with outage fallback: primary down, logs land
/// in the local store and reconcile pushes them later (dedup by
/// row id on the primary).
pub struct FallbackLogRepo {
    remote: std::sync::Arc<RemoteAccountRepo>,
    local: std::sync::Arc<dyn LogRepository>,
    mode: SyncMode,
}

impl FallbackLogRepo {
    pub fn new(
        remote: std::sync::Arc<RemoteAccountRepo>,
        local: std::sync::Arc<dyn LogRepository>,
    ) -> Self {
        Self { remote, local, mode: SyncMode::Secondary }
    }

    /// Iran-primary: logs land locally first (never wait on the
    /// peer); `reconcile_logs` still copies them to the mirror.
    pub fn new_local_primary(
        remote: std::sync::Arc<RemoteAccountRepo>,
        local: std::sync::Arc<dyn LogRepository>,
    ) -> Self {
        Self { remote, local, mode: SyncMode::LocalPrimary }
    }
    pub async fn reconcile_logs(&self) -> RepoResult<usize> {
        let rows = self.local.list_logs(500, None, None).await?;
        if rows.is_empty() {
            return Ok(0);
        }
        self.remote.insert_logs(rows).await
    }
}

#[async_trait]
impl LogRepository for FallbackLogRepo {
    async fn insert_logs(&self, logs: Vec<LogRecord>) -> RepoResult<usize> {
        if self.mode == SyncMode::LocalPrimary {
            return self.local.insert_logs(logs).await;
        }
        match self.remote.insert_logs(logs.clone()).await {
            Ok(accepted) => {
                let _ = self.local.insert_logs(logs).await;
                Ok(accepted)
            }
            Err(err) if is_primary_down(&err) => self.local.insert_logs(logs).await,
            Err(err) => Err(err),
        }
    }
    async fn list_logs(
        &self,
        limit: i64,
        since: Option<i64>,
        category: Option<&str>,
    ) -> RepoResult<Vec<LogRecord>> {
        self.local.list_logs(limit, since, category).await
    }
    async fn prune_logs(&self) -> RepoResult<()> {
        self.local.prune_logs().await
    }
}
