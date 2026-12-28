//! Two-server account sync (docs/two-server-sync.md).
//!
//! One server is PRIMARY for account data (users, شاهی wallet,
//! شمار بازیکن rating, inventory). The other server is SECONDARY:
//! it runs gameplay locally (rooms/queues/chat) but forwards every
//! account read/write to the primary's `/internal/*` API, guarded
//! by a shared `SYNC_SECRET`. Both servers share the same
//! `JWT_SECRET`, so a token issued by either is valid on both and
//! the app can switch servers without re-login.
//!
//! Why primary = the foreign (Altare) server: the Iran VPS cannot
//! be reached from outside (inbound blocked/filtered), but it can
//! call out over HTTPS. So Iran -> Altare sync works, Altare ->
//! Iran would not. Account data must live where both can reach it.
//!
//! Money safety: wallet credit/debit and rating apply are
//! idempotent on the primary (ledger unique index /
//! rating_applied_matches), so the client retries them safely.
//! Non-idempotent calls (create_user, set_username) are not retried.

use crate::client_logs::{LogRecord, LogRepository};
use crate::rating::RatingRecord;
use crate::repo::{
    LedgerEntry, RatingRepository, RepoError, RepoResult, UserRecord, UserRepository,
    WalletRepository,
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
}

impl RemoteAccountRepo {
    pub fn new(base_url: &str, secret: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            secret: secret.to_string(),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(8))
                .build()
                .expect("reqwest client"),
        }
    }

    /// POST JSON, parse JSON response. `retries` extra attempts on
    /// network errors / 5xx — only for idempotent operations.
    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: serde_json::Value,
        retries: u32,
    ) -> RepoResult<T> {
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
                    return Err(RepoError(format!("primary unreachable: {err}")));
                }
            }
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> RepoResult<T> {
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
                    return Err(RepoError(format!("primary unreachable: {err}")));
                }
            }
        }
    }
}


impl RemoteAccountRepo {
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
/// Missions counters/claims stay primary-only for now (money
/// claim path); see docs/two-server-redundancy.md phases.
pub struct FallbackMissionRepo {
    remote: std::sync::Arc<RemoteAccountRepo>,
    local: std::sync::Arc<dyn MissionRepository>,
}

impl FallbackMissionRepo {
    pub fn new(
        remote: std::sync::Arc<RemoteAccountRepo>,
        local: std::sync::Arc<dyn MissionRepository>,
    ) -> Self {
        Self { remote, local }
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
        // Local first (idempotent on match_id) so progress made
        // on this server survives a primary outage, then push.
        let _ = self
            .local
            .record_match_missions(match_id, game, players, winner_team, day_key)
            .await;
        self.remote
            .record_match_missions(match_id, game, players, winner_team, day_key)
            .await
    }

    async fn mission_counters(
        &self,
        user_id: Uuid,
        day_keys: &[String],
    ) -> RepoResult<crate::missions::MissionCounters> {
        match self.remote.mission_counters(user_id, day_keys).await {
            Ok(c) => Ok(c),
            // Primary down: show locally recorded progress rather
            // than an error. Claims still need the primary.
            Err(_) => self.local.mission_counters(user_id, day_keys).await,
        }
    }

    async fn wheel_spins(
        &self,
        user_id: Uuid,
        day_key: &str,
    ) -> RepoResult<Vec<crate::wheel::WheelSpinRecord>> {
        let local = self.local.wheel_spins(user_id, day_key).await?;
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
        match self.remote.record_wheel_spin(record).await {
            Ok(done) => {
                if done {
                    let _ = self.local.record_wheel_spin(record).await;
                }
                Ok(done)
            }
            // Primary unreachable (or response lost after it
            // recorded: same reference reconciles later, never
            // double-counted). Record locally so the wheel works.
            Err(_) => self.local.record_wheel_spin(record).await,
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
