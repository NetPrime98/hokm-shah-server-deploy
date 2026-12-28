//! Two-server redundancy store (phase 2+3, docs/two-server-redundancy.md).
//!
//! Every account record exists on BOTH servers. The secondary
//! (Iran) mirrors the primary (Altare) into its local store and,
//! during a primary outage, keeps writing locally: each local
//! write is also queued in a persistent outbox (Postgres table
//! `sync_outbox`, migration 0022) keyed by a globally unique
//! dedup key (ledger reference, match id, message UUID, ...).
//! On reconnect the outbox is pushed to the primary and a
//! snapshot is pulled back; every apply is idempotent on its
//! dedup key, so a record is never counted/charged twice.

use crate::rating::RatingRecord;
use crate::repo::{
    AdminAudit, AdminRepository, CatalogItem, InMemoryRepo, LedgerEntry, MissionRepository,
    NewsItem, RatingRepository, RepoResult, ReportRecord, UserRecord, UserRepository,
    WalletRepository,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One queued local write waiting to reach the primary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxEntry {
    pub id: Uuid,
    pub kind: String,
    /// Globally unique idempotency key, e.g. `ledger:<user>:<reason>:<ref>`.
    pub dedup_key: String,
    pub payload: serde_json::Value,
    pub created_at: i64,
}

/// One public-lobby chat message with a global UUID (the wire
/// protocol still uses a per-server u64 id; dedup is by UUID).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSyncMessage {
    pub uuid: Uuid,
    pub user_id: Uuid,
    pub display_name: String,
    pub text: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncUser {
    pub user: UserRecord,
    pub last_seen_at: Option<i64>,
    pub banned: bool,
    pub ban_reason: Option<String>,
    pub ban_until: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XpGrantRow {
    pub user_id: Uuid,
    pub reference: String,
    pub amount: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InventoryRow {
    pub user_id: Uuid,
    pub item_id: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TempGrantRow {
    pub user_id: Uuid,
    pub item_id: String,
    pub expires_at: i64,
    pub reference: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TicketRow {
    pub user_id: Uuid,
    pub grant_reference: String,
    pub consume_reference: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserNewsRow {
    pub user_id: Uuid,
    pub kind: String,
    pub item: NewsItem,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionProgressRow {
    pub user_id: Uuid,
    pub day: String,
    pub counters: crate::missions::MissionCounters,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotProfileRow {
    pub user_id: Uuid,
    pub game: String,
    pub profile: hokm_engine::adaptive::BotProfile,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportRow {
    pub report: ReportRecord,
    pub status: String,
}

/// Full account-data snapshot exchanged between the two servers.
/// Current scale (thousands of users) makes a capped full
/// snapshot simpler and safer than watermark deltas; caps are
/// applied in the Postgres export and noted in the docs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncSnapshot {
    #[serde(default)]
    pub users: Vec<SyncUser>,
    #[serde(default)]
    pub ledger: Vec<LedgerEntry>,
    #[serde(default)]
    pub ratings: Vec<RatingRecord>,
    #[serde(default)]
    pub xp_grants: Vec<XpGrantRow>,
    #[serde(default)]
    pub rating_applied: Vec<Uuid>,
    #[serde(default)]
    pub inventory: Vec<InventoryRow>,
    #[serde(default)]
    pub temp_grants: Vec<TempGrantRow>,
    #[serde(default)]
    pub tickets: Vec<TicketRow>,
    #[serde(default)]
    pub catalog: Vec<CatalogItem>,
    #[serde(default)]
    pub news: Vec<NewsItem>,
    #[serde(default)]
    pub user_news: Vec<UserNewsRow>,
    #[serde(default)]
    pub mission_progress: Vec<MissionProgressRow>,
    #[serde(default)]
    pub mission_applied: Vec<Uuid>,
    #[serde(default)]
    pub wheel_spins: Vec<crate::wheel::WheelSpinRecord>,
    #[serde(default)]
    pub bot_profiles: Vec<BotProfileRow>,
    #[serde(default)]
    pub bot_learning_applied: Vec<Uuid>,
    #[serde(default)]
    pub reports: Vec<ReportRow>,
    #[serde(default)]
    pub audit: Vec<AdminAudit>,
    #[serde(default)]
    pub chat: Vec<ChatSyncMessage>,
}

/// Local store operations the sync layer needs beyond the
/// account traits. Implemented by the in-memory repo (tests)
/// and Postgres (production, both servers).
#[async_trait]
pub trait SyncRepository: Send + Sync {
    /// Upsert a user keeping its UUID. Username conflict with a
    /// different UUID resolves with a numeric suffix; identity
    /// fields (google/email/device) already owned by another
    /// UUID are dropped from the imported copy. Existing rows
    /// only take newer username/avatar/identity data, so a
    /// stale mirror never overwrites an outage change.
    async fn import_user(&self, user: &UserRecord) -> RepoResult<UserRecord>;
    /// Force-apply the primary's resolved copy (e.g. suffixed
    /// username after an outage import conflict).
    async fn apply_resolved_user(&self, user: &UserRecord) -> RepoResult<UserRecord>;
    async fn import_sync_user(&self, row: &SyncUser) -> RepoResult<UserRecord>;
    async fn list_sync_users(&self) -> RepoResult<Vec<SyncUser>>;
    /// Insert a ledger entry if new (dedup by id, or by
    /// user+reason+reference), applying its delta to the local
    /// balance. Returns true when inserted.
    async fn import_ledger_entry(&self, entry: &LedgerEntry) -> RepoResult<bool>;
    /// Merge a rating row: newer `updated_at` wins for points/
    /// wins/losses, XP never decreases.
    async fn import_rating(&self, record: &RatingRecord) -> RepoResult<()>;
    async fn import_xp_grant(&self, row: &XpGrantRow) -> RepoResult<bool>;
    async fn mark_rating_applied(&self, match_id: Uuid) -> RepoResult<()>;
    async fn mark_mission_applied(&self, match_id: Uuid) -> RepoResult<()>;
    async fn mark_bot_learning_applied(&self, match_id: Uuid) -> RepoResult<()>;
    async fn set_inventory(&self, user_id: Uuid, items: &[String]) -> RepoResult<()>;
    async fn import_temp_grant(&self, row: &TempGrantRow) -> RepoResult<()>;
    /// Upsert a ticket; a consumed state on either side wins
    /// (a ticket can never be resurrected by a stale mirror).
    async fn import_ticket(&self, row: &TicketRow) -> RepoResult<()>;
    async fn upsert_catalog_item(&self, item: &CatalogItem) -> RepoResult<()>;
    async fn import_news(&self, item: &NewsItem) -> RepoResult<()>;
    async fn import_user_news(&self, row: &UserNewsRow) -> RepoResult<()>;
    /// Mission counters merge by per-field max (the match-level
    /// outbox records are what make the totals exact).
    async fn import_mission_progress(&self, row: &MissionProgressRow) -> RepoResult<()>;
    async fn import_bot_profile(&self, row: &BotProfileRow) -> RepoResult<()>;
    async fn import_report(&self, row: &ReportRow) -> RepoResult<()>;
    async fn import_audit(&self, item: &AdminAudit) -> RepoResult<()>;
    /// Record a chat message; false when the UUID is known.
    async fn record_chat_message(&self, msg: &ChatSyncMessage) -> RepoResult<bool>;
    async fn list_chat_messages(&self, limit: i64) -> RepoResult<Vec<ChatSyncMessage>>;
    async fn outbox_push(&self, kind: &str, dedup_key: &str, payload: serde_json::Value)
        -> RepoResult<()>;
    async fn outbox_list(&self, limit: i64) -> RepoResult<Vec<OutboxEntry>>;
    async fn outbox_remove(&self, dedup_key: &str) -> RepoResult<()>;
    async fn sync_snapshot(&self) -> RepoResult<SyncSnapshot>;
}

/// A local account store: all account traits + sync store.
/// The in-memory and Postgres repos both qualify.
pub trait LocalAccountRepository:
    UserRepository
    + WalletRepository
    + RatingRepository
    + AdminRepository
    + MissionRepository
    + SyncRepository
{
}
impl<T> LocalAccountRepository for T where
    T: UserRepository
        + WalletRepository
        + RatingRepository
        + AdminRepository
        + MissionRepository
        + SyncRepository
{
}

/// Username with numeric suffix until free (`name`, `name2`, ...).
pub fn suffixed_username(base: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(base) {
        return base.to_string();
    }
    for n in 2..10_000 {
        let candidate = format!("{base}{n}");
        if !taken(&candidate) {
            return candidate;
        }
    }
    format!("{base}{}", Uuid::new_v4().simple())
}

// ---- In-memory implementation (tests / dev) ----

#[async_trait]
impl SyncRepository for InMemoryRepo {
    async fn import_user(&self, user: &UserRecord) -> RepoResult<UserRecord> {
        let mut users = self.users.lock().expect("repo lock");
        let identity_taken = |users: &std::collections::HashMap<Uuid, UserRecord>,
                              field: &Option<String>,
                              get: fn(&UserRecord) -> &Option<String>| {
            field.as_ref().is_some_and(|v| {
                users.values().any(|u| {
                    u.id != user.id
                        && get(u).as_deref().map(str::to_lowercase)
                            == Some(v.to_lowercase())
                })
            })
        };
        let mut incoming = user.clone();
        if identity_taken(&users, &incoming.google_sub, |u| &u.google_sub) {
            incoming.google_sub = None;
        }
        if identity_taken(&users, &incoming.email, |u| &u.email) {
            incoming.email = None;
        }
        if identity_taken(&users, &incoming.device_id, |u| &u.device_id) {
            incoming.device_id = None;
        }
        if let Some(existing) = users.get(&user.id).cloned() {
            let mut merged = existing.clone();
            merged.created_at = merged.created_at.min(incoming.created_at);
            if merged.google_sub.is_none() {
                merged.google_sub = incoming.google_sub.clone();
            }
            if merged.email.is_none() {
                merged.email = incoming.email.clone();
            }
            if merged.device_id.is_none() {
                merged.device_id = incoming.device_id.clone();
            }
            let incoming_newer = incoming.username_changed_at.unwrap_or(0)
                >= existing.username_changed_at.unwrap_or(0);
            if incoming.username.is_some() && (existing.username.is_none() || incoming_newer) {
                let taken = |name: &str| {
                    users.values().any(|u| {
                        u.id != user.id
                            && u.username
                                .as_deref()
                                .map(|n| n.eq_ignore_ascii_case(name))
                                .unwrap_or(false)
                    })
                };
                let name = suffixed_username(incoming.username.as_deref().unwrap(), taken);
                merged.display_name = name.clone();
                merged.username = Some(name);
                merged.username_changed_at = incoming.username_changed_at;
                merged.avatar_id = incoming.avatar_id;
            } else if existing.username.is_none() && incoming.avatar_id != 1 {
                merged.avatar_id = incoming.avatar_id;
                if merged.display_name == "بازیکن" {
                    merged.display_name = incoming.display_name.clone();
                }
            }
            users.insert(merged.id, merged.clone());
            return Ok(merged);
        }
        if let Some(name) = incoming.username.clone() {
            let taken = |candidate: &str| {
                users.values().any(|u| {
                    u.username
                        .as_deref()
                        .map(|n| n.eq_ignore_ascii_case(candidate))
                        .unwrap_or(false)
                })
            };
            let resolved = suffixed_username(&name, taken);
            if resolved != name {
                incoming.display_name = resolved.clone();
                incoming.username = Some(resolved);
            }
        }
        users.insert(incoming.id, incoming.clone());
        drop(users);
        // Welcome letter once, like a fresh registration.
        let mut rows = self.user_news.lock().expect("repo lock");
        if !rows.iter().any(|(u, k, _)| *u == incoming.id && k == "welcome") {
            rows.push((
                incoming.id,
                "welcome".to_string(),
                NewsItem {
                    id: Uuid::new_v4(),
                    title: crate::repo::WELCOME_NEWS_TITLE.to_string(),
                    body: crate::repo::WELCOME_NEWS_BODY.to_string(),
                    created_at: crate::repo::now_unix(),
                    publish_at: None,
                    expires_at: None,
                },
            ));
        }
        Ok(incoming)
    }

    async fn apply_resolved_user(&self, user: &UserRecord) -> RepoResult<UserRecord> {
        let mut users = self.users.lock().expect("repo lock");
        let mut resolved = user.clone();
        if let Some(existing) = users.get(&user.id) {
            resolved.created_at = existing.created_at.min(user.created_at);
            if resolved.username.is_none() {
                resolved.username = existing.username.clone();
                resolved.username_changed_at = existing.username_changed_at;
                resolved.display_name = existing.display_name.clone();
            }
            if resolved.google_sub.is_none() {
                resolved.google_sub = existing.google_sub.clone();
            }
            if resolved.email.is_none() {
                resolved.email = existing.email.clone();
            }
            if resolved.device_id.is_none() {
                resolved.device_id = existing.device_id.clone();
            }
        }
        users.insert(resolved.id, resolved.clone());
        Ok(resolved)
    }

    async fn import_sync_user(&self, row: &SyncUser) -> RepoResult<UserRecord> {
        let user = self.import_user(&row.user).await?;
        if let Some(seen) = row.last_seen_at {
            let mut last = self.last_seen.lock().expect("repo lock");
            let entry = last.entry(user.id).or_insert(seen);
            *entry = (*entry).max(seen);
        }
        if row.banned {
            self.banned.lock().expect("repo lock").insert(user.id);
            self.ban_info
                .lock()
                .expect("repo lock")
                .insert(user.id, (row.ban_reason.clone(), row.ban_until));
        }
        Ok(user)
    }

    async fn list_sync_users(&self) -> RepoResult<Vec<SyncUser>> {
        let users = self.users.lock().expect("repo lock");
        let last = self.last_seen.lock().expect("repo lock");
        let banned = self.banned.lock().expect("repo lock");
        let ban_info = self.ban_info.lock().expect("repo lock");
        Ok(users
            .values()
            .map(|u| {
                let (reason, until) = ban_info.get(&u.id).cloned().unwrap_or((None, None));
                SyncUser {
                    user: u.clone(),
                    last_seen_at: last.get(&u.id).copied(),
                    banned: banned.contains(&u.id),
                    ban_reason: reason,
                    ban_until: until,
                }
            })
            .collect())
    }

    async fn import_ledger_entry(&self, entry: &LedgerEntry) -> RepoResult<bool> {
        let mut ledger = self.ledger.lock().expect("repo lock");
        let duplicate = ledger.iter().any(|e| {
            e.id == entry.id
                || (entry.reference.is_some()
                    && e.user_id == entry.user_id
                    && e.reason == entry.reason
                    && e.reference == entry.reference)
        });
        if duplicate {
            return Ok(false);
        }
        let mut wallets = self.wallets.lock().expect("repo lock");
        let balance = wallets.get(&entry.user_id).copied().unwrap_or(0) + entry.delta_shahi;
        wallets.insert(entry.user_id, balance);
        let mut stored = entry.clone();
        stored.balance_after = balance;
        ledger.push(stored);
        Ok(true)
    }

    async fn import_rating(&self, record: &RatingRecord) -> RepoResult<()> {
        let mut ratings = self.ratings.lock().expect("repo lock");
        match ratings.get_mut(&record.user_id) {
            Some(existing) => {
                let xp = existing.xp().max(record.xp());
                if record.updated_at >= existing.updated_at {
                    *existing = record.clone();
                }
                existing.xp = xp;
            }
            None => {
                ratings.insert(record.user_id, record.clone());
            }
        }
        Ok(())
    }

    async fn import_xp_grant(&self, row: &XpGrantRow) -> RepoResult<bool> {
        Ok(self
            .xp_applied
            .lock()
            .expect("repo lock")
            .insert((row.user_id, row.reference.clone())))
    }
    async fn mark_rating_applied(&self, match_id: Uuid) -> RepoResult<()> {
        self.rating_applied.lock().expect("repo lock").insert(match_id);
        Ok(())
    }
    async fn mark_mission_applied(&self, match_id: Uuid) -> RepoResult<()> {
        self.mission_applied.lock().expect("repo lock").insert(match_id);
        Ok(())
    }
    async fn mark_bot_learning_applied(&self, match_id: Uuid) -> RepoResult<()> {
        self.bot_learning_applied
            .lock()
            .expect("repo lock")
            .insert(match_id);
        Ok(())
    }

    async fn set_inventory(&self, user_id: Uuid, items: &[String]) -> RepoResult<()> {
        self.inventory
            .lock()
            .expect("repo lock")
            .insert(user_id, items.to_vec());
        Ok(())
    }

    async fn import_temp_grant(&self, row: &TempGrantRow) -> RepoResult<()> {
        let mut grants = self.temp_grants.lock().expect("repo lock");
        if !grants
            .iter()
            .any(|g| g.user_id == row.user_id && g.reference == row.reference)
        {
            grants.push(crate::repo::TempGrant {
                user_id: row.user_id,
                item_id: row.item_id.clone(),
                expires_at: row.expires_at,
                reference: row.reference.clone(),
            });
        }
        Ok(())
    }

    async fn import_ticket(&self, row: &TicketRow) -> RepoResult<()> {
        let mut tickets = self.entry_tickets.lock().expect("repo lock");
        match tickets
            .iter_mut()
            .find(|t| t.user_id == row.user_id && t.grant_reference == row.grant_reference)
        {
            Some(existing) => {
                if existing.consume_reference.is_none() {
                    existing.consume_reference = row.consume_reference.clone();
                }
            }
            None => tickets.push(crate::repo::EntryTicket {
                user_id: row.user_id,
                grant_reference: row.grant_reference.clone(),
                consume_reference: row.consume_reference.clone(),
            }),
        }
        Ok(())
    }

    async fn upsert_catalog_item(&self, item: &CatalogItem) -> RepoResult<()> {
        self.catalog
            .lock()
            .expect("repo lock")
            .insert(item.id.clone(), item.clone());
        Ok(())
    }

    async fn import_news(&self, item: &NewsItem) -> RepoResult<()> {
        let mut rows = self.news.lock().expect("repo lock");
        match rows.iter_mut().find(|n| n.id == item.id) {
            Some(existing) => *existing = item.clone(),
            None => rows.push(item.clone()),
        }
        Ok(())
    }

    async fn import_user_news(&self, row: &UserNewsRow) -> RepoResult<()> {
        let mut rows = self.user_news.lock().expect("repo lock");
        if !rows
            .iter()
            .any(|(u, k, _)| *u == row.user_id && *k == row.kind)
        {
            rows.push((row.user_id, row.kind.clone(), row.item.clone()));
        }
        Ok(())
    }

    async fn import_mission_progress(&self, row: &MissionProgressRow) -> RepoResult<()> {
        let mut progress = self.mission_progress.lock().expect("repo lock");
        let entry = progress
            .entry((row.user_id, row.day.clone()))
            .or_default();
        entry.played = entry.played.max(row.counters.played);
        entry.won = entry.won.max(row.counters.won);
        entry.won_hokm = entry.won_hokm.max(row.counters.won_hokm);
        entry.won_shelem = entry.won_shelem.max(row.counters.won_shelem);
        entry.won_haft = entry.won_haft.max(row.counters.won_haft);
        Ok(())
    }

    async fn import_bot_profile(&self, row: &BotProfileRow) -> RepoResult<()> {
        let mut profiles = self.bot_profiles.lock().expect("repo lock");
        let entry = profiles
            .entry((row.user_id, row.game.clone()))
            .or_default();
        if row.profile.games >= entry.games {
            *entry = row.profile.clone();
        }
        Ok(())
    }

    async fn import_report(&self, row: &ReportRow) -> RepoResult<()> {
        let mut reports = self.reports.lock().expect("repo lock");
        if !reports.iter().any(|r| r.id == row.report.id) {
            reports.push(row.report.clone());
        }
        drop(reports);
        self.report_status
            .lock()
            .expect("repo lock")
            .insert(row.report.id, row.status.clone());
        Ok(())
    }

    async fn import_audit(&self, item: &AdminAudit) -> RepoResult<()> {
        let mut rows = self.audit.lock().expect("repo lock");
        if !rows.iter().any(|a| a.id == item.id) {
            rows.push(item.clone());
        }
        Ok(())
    }

    async fn record_chat_message(&self, msg: &ChatSyncMessage) -> RepoResult<bool> {
        let mut rows = self.chat_messages.lock().expect("repo lock");
        if rows.iter().any(|m| m.uuid == msg.uuid) {
            return Ok(false);
        }
        rows.push(msg.clone());
        rows.sort_by_key(|m| m.created_at);
        while rows.len() > 500 {
            rows.remove(0);
        }
        Ok(true)
    }

    async fn list_chat_messages(&self, limit: i64) -> RepoResult<Vec<ChatSyncMessage>> {
        let rows = self.chat_messages.lock().expect("repo lock");
        let start = rows.len().saturating_sub(limit.clamp(1, 500) as usize);
        Ok(rows[start..].to_vec())
    }

    async fn outbox_push(
        &self,
        kind: &str,
        dedup_key: &str,
        payload: serde_json::Value,
    ) -> RepoResult<()> {
        let mut rows = self.sync_outbox.lock().expect("repo lock");
        // Same dedup key queued again (e.g. user_import after
        // set_username): latest payload wins, still one entry.
        if let Some(existing) = rows.iter_mut().find(|e| e.dedup_key == dedup_key) {
            existing.kind = kind.to_string();
            existing.payload = payload;
            return Ok(());
        }
        {
            rows.push(OutboxEntry {
                id: Uuid::new_v4(),
                kind: kind.to_string(),
                dedup_key: dedup_key.to_string(),
                payload,
                created_at: crate::repo::now_unix(),
            });
        }
        Ok(())
    }

    async fn outbox_list(&self, limit: i64) -> RepoResult<Vec<OutboxEntry>> {
        let rows = self.sync_outbox.lock().expect("repo lock");
        Ok(rows.iter().take(limit.clamp(1, 5000) as usize).cloned().collect())
    }

    async fn outbox_remove(&self, dedup_key: &str) -> RepoResult<()> {
        self.sync_outbox
            .lock()
            .expect("repo lock")
            .retain(|e| e.dedup_key != dedup_key);
        Ok(())
    }

    async fn sync_snapshot(&self) -> RepoResult<SyncSnapshot> {
        let mut ledger = self.ledger.lock().expect("repo lock").clone();
        ledger.sort_by_key(|e| e.created_at);
        let users = self.list_sync_users().await?;
        let catalog = self.catalog().await?;
        let chat = self.list_chat_messages(200).await?;
        Ok(SyncSnapshot {
            users,
            ledger,
            ratings: self.ratings.lock().expect("repo lock").values().cloned().collect(),
            xp_grants: self
                .xp_applied
                .lock()
                .expect("repo lock")
                .iter()
                .map(|(user_id, reference)| XpGrantRow {
                    user_id: *user_id,
                    reference: reference.clone(),
                    amount: 0,
                })
                .collect(),
            rating_applied: self
                .rating_applied
                .lock()
                .expect("repo lock")
                .iter()
                .copied()
                .collect(),
            inventory: self
                .inventory
                .lock()
                .expect("repo lock")
                .iter()
                .flat_map(|(user_id, items)| {
                    items.iter().map(move |item_id| InventoryRow {
                        user_id: *user_id,
                        item_id: item_id.clone(),
                    })
                })
                .collect(),
            temp_grants: self
                .temp_grants
                .lock()
                .expect("repo lock")
                .iter()
                .map(|g| TempGrantRow {
                    user_id: g.user_id,
                    item_id: g.item_id.clone(),
                    expires_at: g.expires_at,
                    reference: g.reference.clone(),
                })
                .collect(),
            tickets: self
                .entry_tickets
                .lock()
                .expect("repo lock")
                .iter()
                .map(|t| TicketRow {
                    user_id: t.user_id,
                    grant_reference: t.grant_reference.clone(),
                    consume_reference: t.consume_reference.clone(),
                })
                .collect(),
            catalog,
            news: self.news.lock().expect("repo lock").clone(),
            user_news: self
                .user_news
                .lock()
                .expect("repo lock")
                .iter()
                .map(|(user_id, kind, item)| UserNewsRow {
                    user_id: *user_id,
                    kind: kind.clone(),
                    item: item.clone(),
                })
                .collect(),
            mission_progress: self
                .mission_progress
                .lock()
                .expect("repo lock")
                .iter()
                .map(|((user_id, day), counters)| MissionProgressRow {
                    user_id: *user_id,
                    day: day.clone(),
                    counters: *counters,
                })
                .collect(),
            mission_applied: self
                .mission_applied
                .lock()
                .expect("repo lock")
                .iter()
                .copied()
                .collect(),
            wheel_spins: self.wheel_spins.lock().expect("repo lock").clone(),
            bot_profiles: self
                .bot_profiles
                .lock()
                .expect("repo lock")
                .iter()
                .map(|((user_id, game), profile)| BotProfileRow {
                    user_id: *user_id,
                    game: game.clone(),
                    profile: profile.clone(),
                })
                .collect(),
            bot_learning_applied: self
                .bot_learning_applied
                .lock()
                .expect("repo lock")
                .iter()
                .copied()
                .collect(),
            reports: {
                let status = self.report_status.lock().expect("repo lock");
                self.reports
                    .lock()
                    .expect("repo lock")
                    .iter()
                    .map(|report| ReportRow {
                        report: report.clone(),
                        status: status
                            .get(&report.id)
                            .cloned()
                            .unwrap_or_else(|| "open".into()),
                    })
                    .collect()
            },
            audit: self.audit.lock().expect("repo lock").clone(),
            chat,
        })
    }
}
