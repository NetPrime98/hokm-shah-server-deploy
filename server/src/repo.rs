//! Persistence: repository traits with in-memory implementations.
//!
//! Postgres (sqlx) and Redis implementations live in `postgres.rs` /
//! `redis_store.rs` behind cargo features and are selected by env vars in
//! `main`. Tests and local dev use the in-memory versions, so the whole
//! suite runs with no external services.
//!
//! The match seed and action log are stored server-side only, for audit
//! and replay. They must never be sent to a client.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use hokm_engine::adaptive::BotProfile;
use uuid::Uuid;

/// A registered (or guest) user.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRecord {
    pub id: Uuid,
    pub display_name: String,
    /// Unique chosen username (after Google sign-in); None until set.
    pub username: Option<String>,
    /// Google `sub` claim for Google-registered users.
    pub google_sub: Option<String>,
    /// Verified email for email-code sign-in.
    pub email: Option<String>,
    /// Persistent device identity for guest sign-in (same phone =
    /// same account/wallet across restarts).
    pub device_id: Option<String>,
    /// Avatar id chosen at registration.
    pub avatar_id: i64,
    /// Unix seconds.
    pub created_at: i64,
    /// Last username change (unix seconds); 30-day change limit.
    pub username_changed_at: Option<i64>,
}

/// A finished match: result plus the seed + action log for replay/audit.
/// Server-side only — contains hidden information by design.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchRecord {
    pub id: Uuid,
    /// "hokm", "shelem" or "haft" (هفت و چهار).
    pub game: String,
    pub room_code: Option<String>,
    /// The room's RuleSet as JSON.
    pub rules: serde_json::Value,
    /// Match seed, hex. NEVER send to clients.
    pub seed_hex: String,
    /// Full action log (engine actions with seat + source).
    pub action_log: serde_json::Value,
    /// Winning team index (0 = seats 0&2, 1 = seats 1&3), if finished.
    pub winner_team: Option<i16>,
    /// Final scores by team index, as JSON.
    pub scores: serde_json::Value,
    /// Seat occupants as JSON (user ids / "bot").
    pub players: serde_json::Value,
    /// Unix seconds.
    pub started_at: i64,
    /// Unix seconds.
    pub finished_at: i64,
}

/// Repository errors are deliberately coarse; details go to server logs.
#[derive(Debug)]
pub struct RepoError(pub String);

impl std::fmt::Display for RepoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "repository error: {}", self.0)
    }
}

impl std::error::Error for RepoError {}

pub type RepoResult<T> = Result<T, RepoError>;

/// جنسیت پروفایل از شناسهٔ عکس: مردان ۱۰۱..۱۵۸، بانوان ۲۰۱..۲۵۸.
pub fn avatar_gender(id: i64) -> Option<&'static str> {
    if (101..=158).contains(&id) {
        Some("men")
    } else if (201..=258).contains(&id) {
        Some("women")
    } else {
        None
    }
}

/// جنسیت انتخاب‌شده در ثبت‌نام ثابت است (owner 2026-12-22):
/// سرور تغییر جنسیت بعد از ثبت را قبول نمی‌کند. حرکت لول‌به‌لول
/// روی همان خط آزاد است؛ کاربر بدون جنسیت یک بار انتخاب می‌کند؛
/// بدون انتخاب سیمرغ (۰) می‌ماند.
pub fn fixed_avatar(existing: i64, requested: i64) -> i64 {
    let requested = if avatar_gender(requested).is_some() {
        requested
    } else {
        0
    };
    match avatar_gender(existing) {
        Some(gender) => {
            if avatar_gender(requested) == Some(gender) {
                requested
            } else {
                existing
            }
        }
        None => requested,
    }
}

#[async_trait]
pub trait UserRepository: Send + Sync {
    async fn create_user(&self, display_name: &str) -> RepoResult<UserRecord>;
    async fn get_user(&self, id: Uuid) -> RepoResult<Option<UserRecord>>;
    /// Google sign-in: existing user by `sub`, else register.
    async fn get_or_create_google_user(
        &self,
        google_sub: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord>;
    /// Email-code sign-in: existing user by email, else register.
    async fn get_or_create_device_user(
        &self,
        device_id: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord>;
    async fn get_or_create_email_user(
        &self,
        email: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord>;
    /// True if `username` (case-insensitive) is taken by someone else.
    async fn username_taken(&self, username: &str, except: Option<Uuid>) -> RepoResult<bool>;
    /// Sets username+avatar; Err("username_taken") on conflict,
    /// Err("username_change_too_soon") inside the 30-day window.
    async fn set_username(
        &self,
        id: Uuid,
        username: &str,
        avatar_id: i64,
    ) -> RepoResult<UserRecord>;
    /// پروفایل انتخابی روی حساب (owner 2026-12-22).
    async fn set_avatar(&self, id: Uuid, avatar_id: i64) -> RepoResult<UserRecord>;
    /// Account linking (one account: username + Google/email +
    /// شاهی + rating): lookups without creating a duplicate.
    async fn find_google_user(&self, google_sub: &str) -> RepoResult<Option<UserRecord>>;
    async fn find_email_user(&self, email: &str) -> RepoResult<Option<UserRecord>>;
    async fn find_device_user(&self, device_id: &str) -> RepoResult<Option<UserRecord>>;
    /// Referral code lookup: the code is the inviter's username.
    async fn find_username_user(&self, username: &str) -> RepoResult<Option<UserRecord>>;
    /// Persists identity fields (username/google/email/device/
    /// display/avatar) of an existing user; used to attach a
    /// Google/email identity to the device account and to clear
    /// a merged duplicate.
    async fn update_user_identity(&self, user: &UserRecord) -> RepoResult<UserRecord>;
}

/// شمار بازیکن (online rating). Server-authoritative; applied once
/// per finished match (idempotent on match id). See rating.rs.
#[async_trait]
pub trait RatingRepository: Send + Sync {
    async fn rating(&self, user_id: Uuid) -> RepoResult<crate::rating::RatingRecord>;
    /// Adds XP (تجربه) outside a match (wheel prize). Idempotent
    /// on `reference`: replaying the same reference adds nothing.
    /// Returns the new effective XP.
    async fn add_xp(&self, user_id: Uuid, amount: i64, reference: &str) -> RepoResult<i64>;
    /// Applies a finished match: `players` is seat occupants as in
    /// MatchRecord (user id strings or "bot"), winner_team 0/1.
    /// Returns per-user signed changes. Re-applying the same match
    /// is a no-op returning an empty vec.
    async fn apply_match_rating(
        &self,
        match_id: Uuid,
        players: &serde_json::Value,
        winner_team: i16,
    ) -> RepoResult<Vec<(Uuid, i64)>>;
    /// Top players by points (جدول جایگاه), highest first.
    async fn leaderboard(&self, limit: usize)
        -> RepoResult<Vec<crate::rating::RatingRecord>>;
    /// Merges `other`'s rating into `canonical` (account merge)
    /// and resets `other`; idempotent once `other` is reset.
    async fn merge_rating(&self, canonical: Uuid, other: Uuid) -> RepoResult<()>;
    /// یادگیری ربات‌ها (owner 2026-12-24): learned bot profile
    /// of one user in one game; a new user is NORMAL strength.
    async fn bot_profile(&self, user_id: Uuid, game: &str) -> RepoResult<BotProfile>;
    /// Learns from a finished match's PUBLIC action log (human
    /// cards/bids + result only, never hidden cards). Idempotent
    /// on match id.
    async fn apply_bot_learning(
        &self,
        match_id: Uuid,
        game: &str,
        players: &serde_json::Value,
        winner_team: i16,
        scores: &serde_json::Value,
        action_log: &serde_json::Value,
    ) -> RepoResult<()>;
}

/// Updates one user's bot profile from a finished match. Only
/// that seat's own public actions are observed.
pub fn learn_from_match(
    profile: &mut BotProfile,
    game: &str,
    seat: usize,
    player_count: usize,
    user_won: bool,
    margin: f64,
    action_log: &serde_json::Value,
) {
    let suit_idx = |name: &str| match name {
        "Spades" => Some(0usize),
        "Hearts" => Some(1),
        "Diamonds" => Some(2),
        "Clubs" => Some(3),
        _ => None,
    };
    let rank_strength = |name: &str| match name {
        "Ace" => 14, "King" => 13, "Queen" => 12, "Jack" => 11,
        "Ten" => 10, "Nine" => 9, "Eight" => 8, "Seven" => 7,
        "Six" => 6, "Five" => 5, "Four" => 4, "Three" => 3,
        _ => 2,
    };
    let mut trump: Option<usize> = None;
    let mut plays_in_trick = 0usize;
    let mut my_cards = 0u32;
    if let Some(entries) = action_log.as_array() {
        for entry in entries {
            let entry_seat = entry.get("seat").and_then(|v| v.as_u64()).unwrap_or(99) as usize;
            let human = entry.get("source").and_then(|v| v.as_str()) == Some("human");
            let Some(action) = entry.get("action") else { continue };
            if let Some(choose) = action.get("ChooseTrump") {
                trump = choose.get("suit").and_then(|v| v.as_str()).and_then(suit_idx);
                continue;
            }
            if let Some(bid) = action.get("Bid") {
                if human && entry_seat == seat {
                    if let Some(amount) = bid.get("amount").and_then(|v| v.as_u64()) {
                        profile.observe_bid(amount as u32);
                    }
                }
                continue;
            }
            if let Some(play) = action.get("PlayCard") {
                let card = play.get("card");
                let suit = card
                    .and_then(|c| c.get("suit"))
                    .and_then(|v| v.as_str())
                    .and_then(suit_idx);
                // Shelem: declarer's first lead sets trump; the
                // first card of the hand is that lead.
                if game == "shelem" && trump.is_none() && plays_in_trick == 0 && my_cards == 0 {
                    // Only adopt once bidding is over: a PlayCard
                    // exists only in the playing phase.
                    trump = suit;
                }
                if human && entry_seat == seat {
                    if let Some(suit) = suit {
                        let rank = card
                            .and_then(|c| c.get("rank"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let captured = play
                            .get("capture")
                            .and_then(|v| v.as_array())
                            .is_some_and(|a| !a.is_empty());
                        profile.observe_card(
                            suit,
                            trump == Some(suit),
                            rank_strength(rank) >= 12,
                            my_cards < 6,
                            plays_in_trick == 0,
                            captured,
                        );
                    }
                    my_cards += 1;
                }
                plays_in_trick += 1;
                if player_count > 0 && plays_in_trick >= player_count {
                    plays_in_trick = 0;
                }
            }
        }
    }
    profile.record_result(user_won, margin);
}

/// Human seats of a match record: (seat, user_id).
pub fn human_seats(players: &serde_json::Value) -> Vec<(usize, Uuid)> {
    players
        .as_array()
        .map(|arr| {
            arr.iter()
                .enumerate()
                .filter_map(|(seat, v)| {
                    v.as_str()
                        .and_then(|s| s.parse::<Uuid>().ok())
                        .map(|id| (seat, id))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Match margin 0..=1 from team scores JSON ([a, b]).
pub fn match_margin(scores: &serde_json::Value) -> f64 {
    let get = |i: usize| {
        scores
            .get(i)
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            .abs()
    };
    let (a, b) = (get(0), get(1));
    if a + b > 0.0 {
        (a - b).abs() / (a + b)
    } else {
        0.0
    }
}

#[async_trait]
pub trait MatchRepository: Send + Sync {
    async fn save_match(&self, record: &MatchRecord) -> RepoResult<()>;
    async fn get_match(&self, id: Uuid) -> RepoResult<Option<MatchRecord>>;
}

/// Presence / room registry: which room a user currently sits in.
/// Backed by Redis in production so rooms can spread across instances.
#[async_trait]
pub trait PresenceStore: Send + Sync {
    async fn set_presence(&self, user_id: Uuid, room_id: Uuid) -> RepoResult<()>;
    async fn clear_presence(&self, user_id: Uuid) -> RepoResult<()>;
    async fn get_presence(&self, user_id: Uuid) -> RepoResult<Option<Uuid>>;
}

/// One شاهی (Shahi) ledger entry. Append-only; see docs/shop-design.md.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub id: Uuid,
    pub user_id: Uuid,
    /// Signed amount in شاهی (credit positive, debit negative).
    pub delta_shahi: i64,
    pub balance_after: i64,
    /// e.g. "match_win", "daily_mission", "purchase", "admin_grant".
    pub reason: String,
    /// Idempotency reference (match id, item id + request key, ...).
    pub reference: Option<String>,
    pub created_at: i64,
}

/// شاهی wallet. Server-authoritative: every change writes a ledger
/// entry; debit never makes a balance negative. Shop UI/catalog API
/// are later milestones (docs/shop-design.md).

#[async_trait]
pub trait WalletRepository: Send + Sync {
    async fn balance(&self, user_id: Uuid) -> RepoResult<i64>;
    /// Credits شاهی; returns the new balance. Replaying the same
    /// (reason, reference) for a user is a no-op returning the balance.
    async fn credit(
        &self,
        user_id: Uuid,
        amount_shahi: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64>;
    /// Debits شاهی; errors on insufficient funds. Same idempotency rule.
    async fn debit(
        &self,
        user_id: Uuid,
        amount_shahi: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64>;
    async fn ledger(&self, user_id: Uuid) -> RepoResult<Vec<LedgerEntry>>;
    /// Grants a catalog item (inventory). Idempotent.
    async fn grant_item(&self, user_id: Uuid, item_id: &str) -> RepoResult<()>;
    /// Permanent inventory PLUS unexpired temp grants (wheel
    /// temp frame/table/deck). An expired temp grant simply
    /// drops out; a permanently owned item stays.
    async fn inventory(&self, user_id: Uuid) -> RepoResult<Vec<String>>;
    /// Permanent items only (no temp grants). Account merge uses
    /// this so a 24h wheel cosmetic never becomes permanent.
    async fn permanent_inventory(&self, user_id: Uuid) -> RepoResult<Vec<String>>;
    /// Grants a catalog item until `expires_at` (unix seconds).
    /// Idempotent on `reference`: a replay never extends expiry.
    async fn grant_temp_item(
        &self,
        user_id: Uuid,
        item_id: &str,
        expires_at: i64,
        reference: &str,
    ) -> RepoResult<()>;
    /// Grants one free-entry ticket. Idempotent on `reference`.
    async fn grant_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<()>;
    /// Unconsumed entry tickets the user holds.
    async fn entry_ticket_count(&self, user_id: Uuid) -> RepoResult<i64>;
    /// Atomically consumes one ticket for entry `reference`.
    /// True when this entry is ticket-paid: either a ticket was
    /// just consumed, or this same reference already consumed
    /// one (retry — never burns a second ticket). False when
    /// the user holds no ticket; caller then debits شاهی.
    async fn consume_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<bool>;
    /// Restores the ticket consumed for `reference` (match
    /// aborted before start, like the شاهی entry refund).
    /// True when a ticket was restored; idempotent.
    async fn release_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<bool>;

    /// Server catalog row for an item (price authority), if known.
    async fn catalog_item(&self, item_id: &str) -> RepoResult<Option<CatalogItem>>;
    /// Whole catalog (app + admin panel).
    async fn catalog(&self) -> RepoResult<Vec<CatalogItem>>;
    /// Atomically buys a شاهی shop item: (new balance, already owned).
    /// Already-owned is a no-charge success; insufficient funds errors.
    async fn purchase_item(
        &self,
        user_id: Uuid,
        item_id: &str,
        price_shahi: i64,
    ) -> RepoResult<(i64, bool)>;
}

/// ماموریت روزانه (daily missions, owner 2026-12-27): progress is
/// recorded server-side from finished online matches only.
/// Idempotent on match id. See missions.rs.
#[async_trait]
pub trait MissionRepository: Send + Sync {
    async fn record_match_missions(
        &self,
        match_id: Uuid,
        game: &str,
        players: &serde_json::Value,
        winner_team: i16,
        day_key: &str,
    ) -> RepoResult<()>;
    /// Counters for one user on the given Tehran day keys
    /// (missing days count as zero), summed.
    async fn mission_counters(
        &self,
        user_id: Uuid,
        day_keys: &[String],
    ) -> RepoResult<crate::missions::MissionCounters>;

    /// چرخ شانس روزانه: today's recorded spins for one user.
    async fn wheel_spins(
        &self,
        user_id: Uuid,
        day_key: &str,
    ) -> RepoResult<Vec<crate::wheel::WheelSpinRecord>>;
    /// Record one spin atomically. Returns false when the
    /// (user, day, spin_index) slot or the reference already
    /// exists (concurrent spin / retry) — caller re-reads.
    async fn record_wheel_spin(
        &self,
        record: &crate::wheel::WheelSpinRecord,
    ) -> RepoResult<bool>;
}

/// A player report (chat/moderation hook).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportRecord {
    pub id: Uuid,
    pub reporter_user_id: Uuid,
    pub reported_user_id: Option<Uuid>,
    pub room_id: Option<Uuid>,
    pub reason: Option<String>,
    pub created_at: i64,
}

/// Admin panel data (owner 2026-12-18): aggregate stats + user
/// management on the PRIMARY server only. Never expose device_id,
/// google_sub or match seeds through this surface.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AdminStats {
    pub total_users: i64,
    pub registered_users: i64,
    /// Distinct device identities = installs that ever opened the app.
    pub device_installs: i64,
    pub active_7d: i64,
    pub active_30d: i64,
    pub new_today: i64,
    pub banned_users: i64,
    pub total_matches: i64,
    pub matches_today: i64,
    pub matches_hokm: i64,
    pub matches_shelem: i64,
    pub matches_haft: i64,
    pub total_shahi: i64,
    pub reports: i64,
    pub active_today: i64,
    pub new_7d: i64,
    pub new_30d: i64,
    pub matches_7d: i64,
    pub matches_30d: i64,
    pub shahi_issued: i64,
    pub shahi_spent: i64,
    pub referrals: i64,
    pub purchases: i64,
    pub friendships: i64,
    pub news_count: i64,
    pub reports_open: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminUser {
    pub id: Uuid,
    pub username: Option<String>,
    pub display_name: String,
    pub email: Option<String>,
    pub avatar_id: i64,
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
    pub banned: bool,
    pub balance_shahi: i64,
    pub points: i64,
    pub wins: i64,
    pub losses: i64,
    pub gender: Option<String>,
    pub streak: i64,
    pub best_streak: i64,
    pub ban_reason: Option<String>,
    pub ban_until: Option<i64>,
    pub inventory_count: i64,
    pub friends_count: i64,
    pub reports_against: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminTrendDay { pub day: i64, pub new_users: i64, pub matches: i64, pub shahi_issued: i64 }
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminReport {
    pub id: Uuid, pub reporter_user_id: Uuid, pub reporter_name: String,
    pub reported_user_id: Option<Uuid>, pub reported_name: Option<String>,
    pub reason: Option<String>, pub status: String, pub created_at: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminAudit { pub id: Uuid, pub action: String, pub detail: String, pub created_at: i64 }
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminMatch {
    pub id: Uuid, pub game: String, pub winner_team: Option<i16>,
    pub scores: serde_json::Value, pub started_at: i64, pub finished_at: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminUserDetail {
    pub user: AdminUser, pub ledger: Vec<LedgerEntry>,
    pub inventory: Vec<String>, pub recent_matches: Vec<AdminMatch>,
}

/// One announcement in the news inbox (owner 2026-12-27).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewsItem {
    pub id: Uuid,
    pub title: String,
    pub body: String,
    pub created_at: i64,
    pub publish_at: Option<i64>,
    pub expires_at: Option<i64>,
}


/// One shop catalog row (owner 2026-12-28 admin shop section).
/// Server is price authority: شاهی items are bought against this
/// price/active flag; اشرفی items are offline in the app, listed
/// here for the panel (sales data for them does not exist server-side).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogItem {
    pub id: String, pub name_fa: String, pub item_type: String,
    pub currency: String, pub price: i64, pub active: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminShopItem {
    #[serde(flatten)] pub item: CatalogItem,
    pub owners: i64, pub sales: i64, pub revenue_shahi: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminPurchase {
    pub ledger_id: Uuid, pub user_id: Uuid,
    pub username: Option<String>, pub display_name: String,
    pub item_id: String, pub price_shahi: i64,
    pub created_at: i64, pub refunded: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminTopBuyer {
    pub user_id: Uuid, pub username: Option<String>,
    pub display_name: String, pub purchases: i64, pub spent_shahi: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AdminShop {
    pub items: Vec<AdminShopItem>,
    pub recent_purchases: Vec<AdminPurchase>,
    pub top_buyers: Vec<AdminTopBuyer>,
    pub total_sales: i64, pub total_revenue_shahi: i64,
}
/// Default catalog seed (id, name_fa, type, currency, price),
/// mirroring the app ShopCatalog; admin edits persist over it.
pub const DEFAULT_CATALOG: &[(&str, &str, &str, &str, i64)] = &[
    ("deck_achaemenid", "دسته هخامنشی", "deck", "shahi", 800),
    ("deck_parthian", "دسته اشکانی", "deck", "ashrafi", 1600),
    ("deck_sassanid", "دسته ساسانی", "deck", "shahi", 800),
    ("deck_safavid", "دسته صفوی", "deck", "ashrafi", 2000),
    ("deck_qajar", "دسته قاجاری", "deck", "ashrafi", 1600),
    ("deck_pahlavi", "دسته پهلوی", "deck", "shahi", 800),
    ("deck_isfahan", "دسته کاشی اصفهان", "deck", "ashrafi", 1200),
    ("deck_garden", "دسته باغ ایرانی", "deck", "ashrafi", 1200),
    ("deck_simorgh", "دسته سیمرغ و شب", "deck", "ashrafi", 1600),
    ("deck_kilim", "دسته گلیم قشقایی", "deck", "ashrafi", 1400),
    ("deck_classic", "دسته کلاسیک", "deck", "ashrafi", 0),
    ("deck_minimal", "دسته مینیمال سفید", "deck", "ashrafi", 0),
    ("table_wooden", "میز چوبی شاهی", "table", "ashrafi", 0),
    ("table_isfahan_tile", "میز کاشی اصفهان", "table", "ashrafi", 700),
    ("table_red_carpet", "میز فرش قرمز", "table", "ashrafi", 800),
    ("table_iranian_garden", "میز باغ ایرانی", "table", "ashrafi", 700),
    ("table_royal_night", "میز شب سلطنتی", "table", "shahi", 350),
    ("table_hybrid_ancient", "میز باستانی", "table", "ashrafi", 1000),
    ("table_hybrid_achaemenid", "میز هخامنشی", "table", "ashrafi", 1000),
    ("table_hybrid_sassanid", "میز ساسانی", "table", "ashrafi", 1000),
    ("table_hybrid_yalda", "میز یلدا", "table", "ashrafi", 1200),
    ("table_hybrid_nowruz", "میز نوروز", "table", "ashrafi", 1200),
    ("table_hybrid_pahlavi", "میز پهلوی", "table", "ashrafi", 1400),
    ("frame_gold", "قاب طلایی", "frame", "ashrafi", 500),
    ("frame_jeweled", "قاب جواهرنشان", "frame", "shahi", 300),
    ("frame_anim_wave", "قاب متحرک موج فیروزه", "frame", "ashrafi", 900),
    ("frame_anim_gold", "قاب متحرک برق طلا", "frame", "ashrafi", 1000),
    ("frame_anim_fire", "قاب متحرک شعله آتش", "frame", "ashrafi", 1200),
    ("frame_anim_simorgh", "قاب متحرک بال سیمرغ", "frame", "shahi", 600),
    ("frame_code_royal_sun", "قاب خورشید سلطنتی", "frame", "ashrafi", 1400),
    ("frame_code_turquoise_girih", "قاب گره فیروزه‌ای", "frame", "ashrafi", 1600),
    ("frame_code_simorgh_flame", "قاب شعله سیمرغ", "frame", "ashrafi", 1800),
    ("frame_code_emerald_crown", "قاب تاج زمردی", "frame", "ashrafi", 2000),
];
pub fn default_catalog() -> Vec<CatalogItem> {
    DEFAULT_CATALOG.iter().map(|(id, name, ty, cur, price)| CatalogItem {
        id: id.to_string(), name_fa: name.to_string(),
        item_type: ty.to_string(), currency: cur.to_string(),
        price: *price, active: true,
    }).collect()
}

pub const WELCOME_NEWS_TITLE: &str = "به حکم شاه خوش اومدی! 👑";
pub const WELCOME_NEWS_BODY: &str = "سلام! خوش اومدی به حکم شاه. ۲۰۰ شاهی شروع بازی داری و هر روز هم از بخش ماموریت‌ها ۲۰ شاهی حضور روزانه بگیر. یه دست حکم یا شِلِم بزن و لذت ببر!";

#[async_trait]
pub trait AdminRepository: Send + Sync {
    async fn admin_stats(&self, now: i64) -> RepoResult<AdminStats>;
    async fn admin_list_users(&self, query: &str, limit: i64, offset: i64, sort: &str, filter: &str)
        -> RepoResult<Vec<AdminUser>>;
    async fn admin_trends(&self, now: i64, days: i64) -> RepoResult<Vec<AdminTrendDay>>;
    async fn admin_user_detail(&self, id: Uuid) -> RepoResult<Option<AdminUserDetail>>;
    async fn admin_reports(&self, limit: i64) -> RepoResult<Vec<AdminReport>>;
    async fn admin_set_report_status(&self, id: Uuid, status: &str) -> RepoResult<bool>;
    async fn admin_audit_list(&self, limit: i64) -> RepoResult<Vec<AdminAudit>>;
    async fn admin_audit_add(&self, action: &str, detail: &str) -> RepoResult<()>;
    async fn admin_set_banned(&self, id: Uuid, banned: bool, reason: Option<&str>, until: Option<i64>) -> RepoResult<bool>;
    async fn admin_is_banned(&self, id: Uuid) -> RepoResult<bool>;
    async fn admin_touch_last_seen(&self, id: Uuid, now: i64) -> RepoResult<()>;
    async fn list_news(&self, limit: i64) -> RepoResult<Vec<NewsItem>>;
    async fn admin_list_news(&self, limit: i64) -> RepoResult<Vec<NewsItem>>;
    async fn create_news(&self, title: &str, body: &str, publish_at: Option<i64>, expires_at: Option<i64>) -> RepoResult<NewsItem>;
    async fn delete_news(&self, id: Uuid) -> RepoResult<bool>;

    async fn list_user_news(&self, user_id: Uuid, limit: i64) -> RepoResult<Vec<NewsItem>>;
    async fn admin_shop(&self) -> RepoResult<AdminShop>;
    async fn admin_shop_set_price(&self, item_id: &str, price: i64) -> RepoResult<bool>;
    async fn admin_shop_set_active(&self, item_id: &str, active: bool) -> RepoResult<bool>;
    /// Grant item to user; Ok(true)=newly granted, Ok(false)=already owned.
    async fn admin_shop_grant(&self, user_id: Uuid, item_id: &str) -> RepoResult<bool>;
    /// Refund one shop_purchase ledger row: credit back + remove
    /// ownership, once only. Returns (user_id, item_id, amount).
    async fn admin_shop_refund(&self, ledger_id: Uuid) -> RepoResult<(Uuid, String, i64)>;
}

#[async_trait]
pub trait ModerationRepository: Send + Sync {
    async fn save_report(&self, record: &ReportRecord) -> RepoResult<()>;
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// One temporary cosmetic grant (wheel temp_* prize).
#[derive(Debug, Clone)]
pub(crate) struct TempGrant {
    pub(crate) user_id: Uuid,
    pub(crate) item_id: String,
    pub(crate) expires_at: i64,
    pub(crate) reference: String,
}

/// One free-entry ticket (wheel entry_ticket prize).
#[derive(Debug, Clone)]
pub(crate) struct EntryTicket {
    pub(crate) user_id: Uuid,
    pub(crate) grant_reference: String,
    pub(crate) consume_reference: Option<String>,
}

/// In-memory user + match store (tests / local dev).
#[derive(Debug, Default)]
pub struct InMemoryRepo {
    pub(crate) users: Mutex<HashMap<Uuid, UserRecord>>,
    pub(crate) matches: Mutex<HashMap<Uuid, MatchRecord>>,
    pub(crate) wallets: Mutex<HashMap<Uuid, i64>>,
    pub(crate) ledger: Mutex<Vec<LedgerEntry>>,
    pub(crate) inventory: Mutex<HashMap<Uuid, Vec<String>>>,
    pub(crate) reports: Mutex<Vec<ReportRecord>>,
    pub(crate) ratings: Mutex<HashMap<Uuid, crate::rating::RatingRecord>>,
    pub(crate) rating_applied: Mutex<std::collections::HashSet<Uuid>>,
    pub(crate) bot_profiles: Mutex<HashMap<(Uuid, String), BotProfile>>,
    pub(crate) bot_learning_applied: Mutex<std::collections::HashSet<Uuid>>,
    pub(crate) last_seen: Mutex<HashMap<Uuid, i64>>,
    pub(crate) banned: Mutex<std::collections::HashSet<Uuid>>,
    pub(crate) ban_info: Mutex<HashMap<Uuid, (Option<String>, Option<i64>)>>,
    pub(crate) report_status: Mutex<HashMap<Uuid, String>>,
    pub(crate) audit: Mutex<Vec<AdminAudit>>,
    pub(crate) news: Mutex<Vec<NewsItem>>,
    pub(crate) mission_progress: Mutex<HashMap<(Uuid, String), crate::missions::MissionCounters>>,
    pub(crate) mission_applied: Mutex<std::collections::HashSet<Uuid>>,
    pub(crate) wheel_spins: Mutex<Vec<crate::wheel::WheelSpinRecord>>,
    pub(crate) temp_grants: Mutex<Vec<TempGrant>>,
    pub(crate) entry_tickets: Mutex<Vec<EntryTicket>>,
    pub(crate) xp_applied: Mutex<std::collections::HashSet<(Uuid, String)>>,
    pub(crate) catalog: Mutex<HashMap<String, CatalogItem>>,
    pub(crate) user_news: Mutex<Vec<(Uuid, String, NewsItem)>>,
    pub(crate) sync_outbox: Mutex<Vec<crate::sync_store::OutboxEntry>>,
    pub(crate) chat_messages: Mutex<Vec<crate::sync_store::ChatSyncMessage>>,
}

impl InMemoryRepo {
    pub fn new() -> Self {
        Self::default()
    }

    fn push_welcome_news(&self, user_id: Uuid) {
        let mut rows = self.user_news.lock().expect("repo lock");
        if rows.iter().any(|(u, k, _)| *u == user_id && k == "welcome") { return; }
        rows.push((user_id, "welcome".to_string(), NewsItem {
            id: Uuid::new_v4(), title: WELCOME_NEWS_TITLE.to_string(),
            body: WELCOME_NEWS_BODY.to_string(), created_at: now_unix(),
            publish_at: None, expires_at: None,
        }));
    }

    fn catalog_map(&self) -> HashMap<String, CatalogItem> {
        let mut catalog = self.catalog.lock().expect("repo lock");
        if catalog.is_empty() {
            for item in default_catalog() { catalog.insert(item.id.clone(), item); }
        }
        catalog.clone()
    }

    /// Number of stored matches (test/diagnostic helper).
    pub fn match_count(&self) -> usize {
        self.matches.lock().expect("repo lock").len()
    }

    /// Number of stored reports (test/diagnostic helper).
    pub fn report_count(&self) -> usize {
        self.reports.lock().expect("repo lock").len()
    }
}

#[async_trait]
impl UserRepository for InMemoryRepo {
    async fn create_user(&self, display_name: &str) -> RepoResult<UserRecord> {
        let user = UserRecord {
            id: Uuid::new_v4(),
            display_name: display_name.to_string(),
            username: None,
            google_sub: None,
            email: None,
            device_id: None,
            avatar_id: 1,
            created_at: now_unix(),
            username_changed_at: None,
        };
        self.users
            .lock()
            .expect("repo lock")
            .insert(user.id, user.clone());
        self.push_welcome_news(user.id);
        Ok(user)
    }

    async fn get_user(&self, id: Uuid) -> RepoResult<Option<UserRecord>> {
        Ok(self.users.lock().expect("repo lock").get(&id).cloned())
    }

    async fn get_or_create_google_user(
        &self,
        google_sub: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        let mut users = self.users.lock().expect("repo lock");
        if let Some(user) = users
            .values()
            .find(|u| u.google_sub.as_deref() == Some(google_sub))
        {
            return Ok(user.clone());
        }
        let user = UserRecord {
            id: Uuid::new_v4(),
            display_name: display_name.to_string(),
            username: None,
            google_sub: Some(google_sub.to_string()),
            email: None,
            device_id: None,
            avatar_id: 1,
            created_at: now_unix(),
            username_changed_at: None,
        };
        users.insert(user.id, user.clone());
        drop(users);
        self.push_welcome_news(user.id);
        Ok(user)
    }

    async fn get_or_create_email_user(
        &self,
        email: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        let mut users = self.users.lock().expect("repo lock");
        if let Some(user) = users.values().find(|u| u.email.as_deref() == Some(email)) {
            return Ok(user.clone());
        }
        let user = UserRecord {
            id: Uuid::new_v4(),
            display_name: display_name.to_string(),
            username: None,
            google_sub: None,
            email: Some(email.to_string()),
            device_id: None,
            avatar_id: 1,
            created_at: now_unix(),
            username_changed_at: None,
        };
        users.insert(user.id, user.clone());
        drop(users);
        self.push_welcome_news(user.id);
        Ok(user)
    }

    async fn get_or_create_device_user(
        &self,
        device_id: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        let mut users = self.users.lock().expect("repo lock");
        if let Some(user) = users.values().find(|u| u.device_id.as_deref() == Some(device_id)) {
            return Ok(user.clone());
        }
        let user = UserRecord {
            id: Uuid::new_v4(),
            display_name: display_name.to_string(),
            username: None,
            google_sub: None,
            email: None,
            device_id: Some(device_id.to_string()),
            avatar_id: 1,
            created_at: now_unix(),
            username_changed_at: None,
        };
        users.insert(user.id, user.clone());
        drop(users);
        self.push_welcome_news(user.id);
        Ok(user)
    }

    async fn username_taken(&self, username: &str, except: Option<Uuid>) -> RepoResult<bool> {
        let lower = username.to_lowercase();
        Ok(self.users.lock().expect("repo lock").values().any(|u| {
            Some(u.id) != except
                && u.username.as_deref().map(str::to_lowercase).as_deref() == Some(lower.as_str())
        }))
    }

    async fn set_username(
        &self,
        id: Uuid,
        username: &str,
        avatar_id: i64,
    ) -> RepoResult<UserRecord> {
        let mut users = self.users.lock().expect("repo lock");
        let lower = username.to_lowercase();
        if users.values().any(|u| {
            u.id != id
                && u.username.as_deref().map(str::to_lowercase).as_deref() == Some(lower.as_str())
        }) {
            return Err(RepoError("username_taken".into()));
        }
        let user = users
            .get_mut(&id)
            .ok_or_else(|| RepoError("user_not_found".into()))?;
        // Re-claiming your own current username is idempotent
        // (login flow re-submits it); only a different name is a
        // change subject to the 30-day limit below.
        let same_name = user
            .username
            .as_deref()
            .map(|u| u.eq_ignore_ascii_case(username))
            .unwrap_or(false);
        if user.username.is_some() && !same_name {
            if let Some(changed) = user.username_changed_at {
                if now_unix() - changed < 30 * 24 * 3600 {
                    return Err(RepoError("username_change_too_soon".into()));
                }
            }
        }
        user.username = Some(username.to_string());
        user.display_name = username.to_string();
        user.avatar_id = fixed_avatar(user.avatar_id, avatar_id);
        user.username_changed_at = Some(now_unix());
        Ok(user.clone())
    }

    async fn set_avatar(&self, id: Uuid, avatar_id: i64) -> RepoResult<UserRecord> {
        let mut users = self.users.lock().expect("repo lock");
        let user = users
            .get_mut(&id)
            .ok_or_else(|| RepoError("user_not_found".into()))?;
        user.avatar_id = fixed_avatar(user.avatar_id, avatar_id);
        Ok(user.clone())
    }

    async fn find_google_user(&self, google_sub: &str) -> RepoResult<Option<UserRecord>> {
        Ok(self.users.lock().expect("repo lock").values()
            .find(|u| u.google_sub.as_deref() == Some(google_sub)).cloned())
    }

    async fn find_email_user(&self, email: &str) -> RepoResult<Option<UserRecord>> {
        Ok(self.users.lock().expect("repo lock").values()
            .find(|u| u.email.as_deref().map(|e| e.eq_ignore_ascii_case(email)).unwrap_or(false))
            .cloned())
    }

    async fn find_device_user(&self, device_id: &str) -> RepoResult<Option<UserRecord>> {
        Ok(self.users.lock().expect("repo lock").values()
            .find(|u| u.device_id.as_deref() == Some(device_id)).cloned())
    }

    async fn find_username_user(&self, username: &str) -> RepoResult<Option<UserRecord>> {
        Ok(self.users.lock().expect("repo lock").values()
            .find(|u| u.username.as_deref()
                .map(|n| n.eq_ignore_ascii_case(username)).unwrap_or(false))
            .cloned())
    }

    async fn update_user_identity(&self, user: &UserRecord) -> RepoResult<UserRecord> {
        let mut users = self.users.lock().expect("repo lock");
        if !users.contains_key(&user.id) {
            return Err(RepoError("user_not_found".into()));
        }
        users.insert(user.id, user.clone());
        Ok(user.clone())
    }
}

#[async_trait]
impl MatchRepository for InMemoryRepo {
    async fn save_match(&self, record: &MatchRecord) -> RepoResult<()> {
        self.matches
            .lock()
            .expect("repo lock")
            .insert(record.id, record.clone());
        Ok(())
    }

    async fn get_match(&self, id: Uuid) -> RepoResult<Option<MatchRecord>> {
        Ok(self.matches.lock().expect("repo lock").get(&id).cloned())
    }
}

#[async_trait]
impl RatingRepository for InMemoryRepo {
    async fn rating(&self, user_id: Uuid) -> RepoResult<crate::rating::RatingRecord> {
        Ok(self
            .ratings
            .lock()
            .expect("repo lock")
            .get(&user_id)
            .cloned()
            .unwrap_or_else(|| crate::rating::RatingRecord::new(user_id)))
    }

    async fn add_xp(&self, user_id: Uuid, amount: i64, reference: &str) -> RepoResult<i64> {
        if amount <= 0 {
            return Err(RepoError("invalid xp amount".into()));
        }
        let mut ratings = self.ratings.lock().expect("repo lock");
        let record = ratings
            .entry(user_id)
            .or_insert_with(|| crate::rating::RatingRecord::new(user_id));
        if self
            .xp_applied
            .lock()
            .expect("repo lock")
            .insert((user_id, reference.to_string()))
        {
            // Effective XP first: stored xp can lag the
            // retroactive wins/losses conversion (rating::xp()).
            record.xp = record.xp() + amount;
            record.updated_at = now_unix();
        }
        Ok(record.xp())
    }

    async fn apply_match_rating(
        &self,
        match_id: Uuid,
        players: &serde_json::Value,
        winner_team: i16,
    ) -> RepoResult<Vec<(Uuid, i64)>> {
        let mut applied = self.rating_applied.lock().expect("repo lock");
        if !applied.insert(match_id) {
            return Ok(Vec::new());
        }
        drop(applied);
        // Seats 0&2 = team 0, seats 1&3 = team 1 (2-player: 0 vs 1).
        let seats: Vec<Option<Uuid>> = players
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|v| v.as_str().and_then(|t| Uuid::parse_str(t).ok()))
                    .collect()
            })
            .unwrap_or_default();
        let mut ratings = self.ratings.lock().expect("repo lock");
        let points_of = |ratings: &HashMap<Uuid, crate::rating::RatingRecord>,
                         seat: usize|
         -> i64 {
            seats
                .get(seat)
                .copied()
                .flatten()
                .and_then(|id| ratings.get(&id))
                .map(|r| r.points)
                .unwrap_or(crate::rating::START)
        };
        let team_avg = |ratings: &HashMap<Uuid, crate::rating::RatingRecord>,
                        team: i16|
         -> i64 {
            let members: Vec<i64> = (0..seats.len())
                .filter(|seat| (*seat as i16) % 2 == team)
                .map(|seat| points_of(ratings, seat))
                .collect();
            if members.is_empty() {
                crate::rating::START
            } else {
                members.iter().sum::<i64>() / members.len() as i64
            }
        };
        let avg = [team_avg(&ratings, 0), team_avg(&ratings, 1)];
        let now = now_unix();
        let mut changes = Vec::new();
        for (seat, occupant) in seats.iter().enumerate() {
            let Some(user_id) = occupant else { continue };
            let team = (seat as i16) % 2;
            let record = ratings
                .entry(*user_id)
                .or_insert_with(|| crate::rating::RatingRecord::new(*user_id));
            let change = crate::rating::apply(
                record,
                avg[(1 - team) as usize],
                team == winner_team,
                now,
            );
            changes.push((*user_id, change));
        }
        Ok(changes)
    }

    async fn leaderboard(
        &self,
        limit: usize,
    ) -> RepoResult<Vec<crate::rating::RatingRecord>> {
        let mut rows: Vec<_> = self
            .ratings
            .lock()
            .expect("repo lock")
            .values()
            .cloned()
            .collect();
        rows.sort_by(|a, b| b.points.cmp(&a.points).then(b.wins.cmp(&a.wins)));
        rows.truncate(limit);
        Ok(rows)
    }

    async fn merge_rating(&self, canonical: Uuid, other: Uuid) -> RepoResult<()> {
        if canonical == other { return Ok(()); }
        let mut ratings = self.ratings.lock().expect("repo lock");
        let other_rec = ratings.remove(&other)
            .unwrap_or_else(|| crate::rating::RatingRecord::new(other));
        let rec = ratings.entry(canonical)
            .or_insert_with(|| crate::rating::RatingRecord::new(canonical));
        rec.points = (rec.points + other_rec.points - crate::rating::START)
            .max(crate::rating::FLOOR);
        rec.wins += other_rec.wins;
        rec.losses += other_rec.losses;
        rec.best_streak = rec.best_streak.max(other_rec.best_streak);
        rec.updated_at = now_unix();
        ratings.insert(other, crate::rating::RatingRecord::new(other));
        Ok(())
    }

    async fn bot_profile(&self, user_id: Uuid, game: &str) -> RepoResult<BotProfile> {
        Ok(self
            .bot_profiles
            .lock()
            .expect("repo lock")
            .get(&(user_id, game.to_string()))
            .cloned()
            .unwrap_or_default())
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
        {
            let mut applied = self.bot_learning_applied.lock().expect("repo lock");
            if !applied.insert(match_id) {
                return Ok(());
            }
        }
        let player_count = players.as_array().map(|a| a.len()).unwrap_or(4);
        let margin = match_margin(scores);
        let mut profiles = self.bot_profiles.lock().expect("repo lock");
        for (seat, user_id) in human_seats(players) {
            let profile = profiles
                .entry((user_id, game.to_string()))
                .or_default();
            learn_from_match(
                profile,
                game,
                seat,
                player_count,
                (seat % 2) as i16 == winner_team,
                margin,
                action_log,
            );
        }
        Ok(())
    }
}

#[async_trait]
impl WalletRepository for InMemoryRepo {
    async fn balance(&self, user_id: Uuid) -> RepoResult<i64> {
        Ok(self
            .wallets
            .lock()
            .expect("repo lock")
            .get(&user_id)
            .copied()
            .unwrap_or(0))
    }

    async fn credit(
        &self,
        user_id: Uuid,
        amount_shahi: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        self.apply_delta(user_id, amount_shahi, reason, reference)
    }

    async fn debit(
        &self,
        user_id: Uuid,
        amount_shahi: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        self.apply_delta(user_id, -amount_shahi, reason, reference)
    }

    async fn ledger(&self, user_id: Uuid) -> RepoResult<Vec<LedgerEntry>> {
        Ok(self
            .ledger
            .lock()
            .expect("repo lock")
            .iter()
            .filter(|e| e.user_id == user_id)
            .cloned()
            .collect())
    }

    async fn grant_item(&self, user_id: Uuid, item_id: &str) -> RepoResult<()> {
        let mut inventory = self.inventory.lock().expect("repo lock");
        let items = inventory.entry(user_id).or_default();
        if !items.iter().any(|i| i == item_id) {
            items.push(item_id.to_string());
        }
        Ok(())
    }

    async fn inventory(&self, user_id: Uuid) -> RepoResult<Vec<String>> {
        let mut items = self
            .inventory
            .lock()
            .expect("repo lock")
            .get(&user_id)
            .cloned()
            .unwrap_or_default();
        let now = now_unix();
        for grant in self.temp_grants.lock().expect("repo lock").iter() {
            if grant.user_id == user_id
                && grant.expires_at > now
                && !items.contains(&grant.item_id)
            {
                items.push(grant.item_id.clone());
            }
        }
        Ok(items)
    }

    async fn permanent_inventory(&self, user_id: Uuid) -> RepoResult<Vec<String>> {
        Ok(self
            .inventory
            .lock()
            .expect("repo lock")
            .get(&user_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn grant_temp_item(
        &self,
        user_id: Uuid,
        item_id: &str,
        expires_at: i64,
        reference: &str,
    ) -> RepoResult<()> {
        let mut grants = self.temp_grants.lock().expect("repo lock");
        if !grants
            .iter()
            .any(|g| g.user_id == user_id && g.reference == reference)
        {
            grants.push(TempGrant {
                user_id,
                item_id: item_id.to_string(),
                expires_at,
                reference: reference.to_string(),
            });
        }
        Ok(())
    }

    async fn grant_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<()> {
        let mut tickets = self.entry_tickets.lock().expect("repo lock");
        if !tickets
            .iter()
            .any(|t| t.user_id == user_id && t.grant_reference == reference)
        {
            tickets.push(EntryTicket {
                user_id,
                grant_reference: reference.to_string(),
                consume_reference: None,
            });
        }
        Ok(())
    }

    async fn entry_ticket_count(&self, user_id: Uuid) -> RepoResult<i64> {
        Ok(self
            .entry_tickets
            .lock()
            .expect("repo lock")
            .iter()
            .filter(|t| t.user_id == user_id && t.consume_reference.is_none())
            .count() as i64)
    }

    async fn consume_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<bool> {
        let mut tickets = self.entry_tickets.lock().expect("repo lock");
        if tickets.iter().any(|t| {
            t.user_id == user_id && t.consume_reference.as_deref() == Some(reference)
        }) {
            return Ok(true); // this entry already paid by ticket
        }
        match tickets
            .iter_mut()
            .find(|t| t.user_id == user_id && t.consume_reference.is_none())
        {
            Some(ticket) => {
                ticket.consume_reference = Some(reference.to_string());
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn release_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<bool> {
        let mut tickets = self.entry_tickets.lock().expect("repo lock");
        match tickets.iter_mut().find(|t| {
            t.user_id == user_id && t.consume_reference.as_deref() == Some(reference)
        }) {
            Some(ticket) => {
                ticket.consume_reference = None;
                Ok(true)
            }
            None => Ok(false),
        }
    }


    async fn catalog_item(&self, item_id: &str) -> RepoResult<Option<CatalogItem>> {
        Ok(self.catalog_map().get(item_id).cloned())
    }
    async fn catalog(&self) -> RepoResult<Vec<CatalogItem>> {
        let mut items: Vec<CatalogItem> = self.catalog_map().values().cloned().collect();
        items.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(items)
    }

    async fn purchase_item(
        &self,
        user_id: Uuid,
        item_id: &str,
        price_shahi: i64,
    ) -> RepoResult<(i64, bool)> {
        if price_shahi <= 0 {
            return Err(RepoError("invalid shop price".into()));
        }
        let mut wallets = self.wallets.lock().expect("repo lock");
        let mut ledger = self.ledger.lock().expect("repo lock");
        let mut inventory = self.inventory.lock().expect("repo lock");
        let balance = wallets.get(&user_id).copied().unwrap_or(0);
        let items = inventory.entry(user_id).or_default();
        if items.iter().any(|i| i == item_id) {
            return Ok((balance, true));
        }
        if balance < price_shahi {
            return Err(RepoError("insufficient شاهی balance".into()));
        }
        let balance = balance - price_shahi;
        wallets.insert(user_id, balance);
        ledger.push(LedgerEntry {
            id: Uuid::new_v4(),
            user_id,
            delta_shahi: -price_shahi,
            balance_after: balance,
            reason: "shop_purchase".to_string(),
            reference: Some(item_id.to_string()),
            created_at: now_unix(),
        });
        items.push(item_id.to_string());
        Ok((balance, false))
    }
}

impl InMemoryRepo {
    fn apply_delta(
        &self,
        user_id: Uuid,
        delta: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        if delta == 0 {
            return Err(RepoError("zero شاهی delta".into()));
        }
        let mut wallets = self.wallets.lock().expect("repo lock");
        let mut ledger = self.ledger.lock().expect("repo lock");
        if let Some(reference) = reference {
            if ledger.iter().any(|e| {
                e.user_id == user_id
                    && e.reason == reason
                    && e.reference.as_deref() == Some(reference)
            }) {
                return Ok(wallets.get(&user_id).copied().unwrap_or(0));
            }
        }
        let balance = wallets.get(&user_id).copied().unwrap_or(0) + delta;
        if balance < 0 {
            return Err(RepoError("insufficient شاهی balance".into()));
        }
        wallets.insert(user_id, balance);
        ledger.push(LedgerEntry {
            id: Uuid::new_v4(),
            user_id,
            delta_shahi: delta,
            balance_after: balance,
            reason: reason.to_string(),
            reference: reference.map(|r| r.to_string()),
            created_at: now_unix(),
        });
        Ok(balance)
    }
}

#[async_trait]
impl MissionRepository for InMemoryRepo {
    async fn record_match_missions(
        &self,
        match_id: Uuid,
        game: &str,
        players: &serde_json::Value,
        winner_team: i16,
        day_key: &str,
    ) -> RepoResult<()> {
        if !self.mission_applied.lock().expect("repo lock").insert(match_id) {
            return Ok(());
        }
        let mut progress = self.mission_progress.lock().expect("repo lock");
        for (seat, user_id) in human_seats(players) {
            let c = progress.entry((user_id, day_key.to_string())).or_default();
            c.played += 1;
            if (seat as i16) % 2 == winner_team {
                c.won += 1;
                match game {
                    "hokm" => c.won_hokm += 1,
                    "shelem" => c.won_shelem += 1,
                    "haft" => c.won_haft += 1,
                    _ => {}
                }
            }
        }
        Ok(())
    }

    async fn mission_counters(
        &self,
        user_id: Uuid,
        day_keys: &[String],
    ) -> RepoResult<crate::missions::MissionCounters> {
        let progress = self.mission_progress.lock().expect("repo lock");
        let mut total = crate::missions::MissionCounters::default();
        for day in day_keys {
            if let Some(c) = progress.get(&(user_id, day.clone())) {
                total.add(c);
            }
        }
        Ok(total)
    }

    async fn wheel_spins(
        &self,
        user_id: Uuid,
        day_key: &str,
    ) -> RepoResult<Vec<crate::wheel::WheelSpinRecord>> {
        let rows = self.wheel_spins.lock().expect("repo lock");
        let mut out: Vec<_> = rows
            .iter()
            .filter(|r| r.user_id == user_id && r.day == day_key)
            .cloned()
            .collect();
        out.sort_by_key(|r| r.spin_index);
        Ok(out)
    }

    async fn record_wheel_spin(
        &self,
        record: &crate::wheel::WheelSpinRecord,
    ) -> RepoResult<bool> {
        let mut rows = self.wheel_spins.lock().expect("repo lock");
        if rows.iter().any(|r| {
            r.reference == record.reference
                || (r.user_id == record.user_id
                    && r.day == record.day
                    && r.spin_index == record.spin_index)
        }) {
            return Ok(false);
        }
        rows.push(record.clone());
        Ok(true)
    }
}


#[async_trait]
impl ModerationRepository for InMemoryRepo {
    async fn save_report(&self, record: &ReportRecord) -> RepoResult<()> {
        self.reports.lock().expect("repo lock").push(record.clone());
        Ok(())
    }
}


#[async_trait]
impl AdminRepository for InMemoryRepo {
    async fn admin_stats(&self, now: i64) -> RepoResult<AdminStats> {
        let users = self.users.lock().expect("repo lock");
        let matches = self.matches.lock().expect("repo lock");
        let last = self.last_seen.lock().expect("repo lock");
        let ledger = self.ledger.lock().expect("repo lock");
        let day = now - now.rem_euclid(86_400);
        let count_game = |g: &str| matches.values().filter(|m| m.game == g).count() as i64;
        let banned_now = self.banned.lock().expect("repo lock").iter()
            .filter(|id| self.ban_info.lock().expect("repo lock").get(id)
                .and_then(|(_, u)| *u).map(|u| u > now).unwrap_or(true)).count() as i64;
        // Precompute: a MutexGuard temporary in a struct
        // literal lives to the end of the statement, so locking
        // reports again for reports_open below would deadlock.
        let total_shahi: i64 = self.wallets.lock().expect("repo lock").values().sum();
        let reports_count = self.reports.lock().expect("repo lock").len() as i64;
        let news_count = self.news.lock().expect("repo lock").len() as i64;
        let reports_open = self.reports.lock().expect("repo lock").iter()
            .filter(|r| self.report_status.lock().expect("repo lock").get(&r.id)
                .map(|s| s == "open").unwrap_or(true)).count() as i64;
        Ok(AdminStats {
            total_users: users.len() as i64,
            registered_users: users.values().filter(|u| u.username.is_some()).count() as i64,
            device_installs: users.values().filter(|u| u.device_id.is_some()).count() as i64,
            active_7d: last.values().filter(|&&t| t >= now - 7 * 86_400).count() as i64,
            active_30d: last.values().filter(|&&t| t >= now - 30 * 86_400).count() as i64,
            new_today: users.values().filter(|u| u.created_at >= day).count() as i64,
            banned_users: banned_now,
            total_matches: matches.len() as i64,
            matches_today: matches.values().filter(|m| m.finished_at >= day).count() as i64,
            matches_hokm: count_game("hokm"),
            matches_shelem: count_game("shelem"),
            matches_haft: count_game("haft"),
            total_shahi,
            reports: reports_count,
            active_today: last.values().filter(|&&t| t >= day).count() as i64,
            new_7d: users.values().filter(|u| u.created_at >= now - 7 * 86_400).count() as i64,
            new_30d: users.values().filter(|u| u.created_at >= now - 30 * 86_400).count() as i64,
            matches_7d: matches.values().filter(|m| m.finished_at >= now - 7 * 86_400).count() as i64,
            matches_30d: matches.values().filter(|m| m.finished_at >= now - 30 * 86_400).count() as i64,
            shahi_issued: ledger.iter().filter(|e| e.delta_shahi > 0).map(|e| e.delta_shahi).sum(),
            shahi_spent: ledger.iter().filter(|e| e.delta_shahi < 0).map(|e| -e.delta_shahi).sum(),
            referrals: ledger.iter().filter(|e| e.reason == "referral").count() as i64,
            purchases: ledger.iter().filter(|e| e.reason == "shop_purchase").count() as i64,
            friendships: 0,
            news_count,
            reports_open,
        })
    }
    async fn admin_list_users(&self, query: &str, limit: i64, offset: i64, sort: &str, filter: &str)
        -> RepoResult<Vec<AdminUser>> {
        let q = query.to_lowercase();
        let now = now_unix();
        let users = self.users.lock().expect("repo lock");
        let wallets = self.wallets.lock().expect("repo lock");
        let ratings = self.ratings.lock().expect("repo lock");
        let last = self.last_seen.lock().expect("repo lock");
        let banned = self.banned.lock().expect("repo lock");
        let ban_info = self.ban_info.lock().expect("repo lock");
        let inventory = self.inventory.lock().expect("repo lock");
        let reports = self.reports.lock().expect("repo lock");
        let mut rows: Vec<AdminUser> = users.values()
            .filter(|u| q.is_empty()
                || u.username.as_deref().unwrap_or("").to_lowercase().contains(&q)
                || u.display_name.to_lowercase().contains(&q)
                || u.email.as_deref().unwrap_or("").to_lowercase().contains(&q))
            .filter(|u| match filter {
                "registered" => u.username.is_some(),
                "guest" => u.username.is_none(),
                "banned" => banned.contains(&u.id),
                "active7" => last.get(&u.id).map(|&t| t >= now - 7 * 86_400).unwrap_or(false),
                _ => true,
            })
            .map(|u| {
                let r = ratings.get(&u.id);
                let (ban_reason, ban_until) = ban_info.get(&u.id).cloned().unwrap_or((None, None));
                AdminUser {
                    id: u.id, username: u.username.clone(),
                    display_name: u.display_name.clone(), email: u.email.clone(),
                    avatar_id: u.avatar_id, created_at: u.created_at,
                    last_seen_at: last.get(&u.id).copied(),
                    banned: banned.contains(&u.id)
                        && ban_until.map(|t| t > now).unwrap_or(true),
                    balance_shahi: wallets.get(&u.id).copied().unwrap_or(0),
                    points: r.map(|r| r.points).unwrap_or(1000),
                    wins: r.map(|r| r.wins).unwrap_or(0),
                    losses: r.map(|r| r.losses).unwrap_or(0),
                    gender: avatar_gender(u.avatar_id).map(|g| g.to_string()),
                    streak: r.map(|r| r.streak).unwrap_or(0),
                    best_streak: r.map(|r| r.best_streak).unwrap_or(0),
                    ban_reason, ban_until,
                    inventory_count: inventory.get(&u.id).map(|v| v.len() as i64).unwrap_or(0),
                    friends_count: 0,
                    reports_against: reports.iter()
                        .filter(|x| x.reported_user_id == Some(u.id)).count() as i64,
                }
            }).collect();
        match sort {
            "shahi" => rows.sort_by_key(|r| -r.balance_shahi),
            "points" => rows.sort_by_key(|r| -r.points),
            "wins" => rows.sort_by_key(|r| -r.wins),
            "last_seen" => rows.sort_by_key(|r| -r.last_seen_at.unwrap_or(0)),
            "oldest" => rows.sort_by_key(|r| r.created_at),
            _ => rows.sort_by_key(|r| -r.created_at),
        }
        Ok(rows.into_iter().skip(offset.max(0) as usize)
            .take(limit.clamp(1, 5000) as usize).collect())
    }
    async fn admin_trends(&self, now: i64, days: i64) -> RepoResult<Vec<AdminTrendDay>> {
        let days = days.clamp(1, 90);
        let today = now - now.rem_euclid(86_400);
        let users = self.users.lock().expect("repo lock");
        let matches = self.matches.lock().expect("repo lock");
        let ledger = self.ledger.lock().expect("repo lock");
        Ok((0..days).rev().map(|i| {
            let day = today - i * 86_400;
            AdminTrendDay {
                day,
                new_users: users.values().filter(|u| u.created_at >= day && u.created_at < day + 86_400).count() as i64,
                matches: matches.values().filter(|m| m.finished_at >= day && m.finished_at < day + 86_400).count() as i64,
                shahi_issued: ledger.iter().filter(|e| e.delta_shahi > 0 && e.created_at >= day && e.created_at < day + 86_400).map(|e| e.delta_shahi).sum(),
            }
        }).collect())
    }
    async fn admin_user_detail(&self, id: Uuid) -> RepoResult<Option<AdminUserDetail>> {
        let users = self.admin_list_users("", 5000, 0, "newest", "all").await?;
        let Some(user) = users.into_iter().find(|u| u.id == id) else { return Ok(None) };
        let mut ledger: Vec<LedgerEntry> = self.ledger.lock().expect("repo lock").iter()
            .filter(|e| e.user_id == id).cloned().collect();
        ledger.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        ledger.truncate(50);
        let mut recent: Vec<AdminMatch> = self.matches.lock().expect("repo lock").values()
            .filter(|m| human_seats(&m.players).iter().any(|(_, u)| *u == id))
            .map(|m| AdminMatch { id: m.id, game: m.game.clone(), winner_team: m.winner_team,
                scores: m.scores.clone(), started_at: m.started_at, finished_at: m.finished_at })
            .collect();
        recent.sort_by(|a, b| b.finished_at.cmp(&a.finished_at));
        recent.truncate(20);
        Ok(Some(AdminUserDetail {
            user, ledger,
            inventory: self.inventory.lock().expect("repo lock").get(&id).cloned().unwrap_or_default(),
            recent_matches: recent,
        }))
    }
    async fn admin_reports(&self, limit: i64) -> RepoResult<Vec<AdminReport>> {
        let users = self.users.lock().expect("repo lock");
        let name = |id: Option<Uuid>| id.and_then(|i| users.get(&i))
            .map(|u| u.username.clone().unwrap_or_else(|| u.display_name.clone()));
        let mut rows: Vec<AdminReport> = self.reports.lock().expect("repo lock").iter().map(|r| AdminReport {
            id: r.id, reporter_user_id: r.reporter_user_id,
            reporter_name: name(Some(r.reporter_user_id)).unwrap_or_default(),
            reported_user_id: r.reported_user_id, reported_name: name(r.reported_user_id),
            reason: r.reason.clone(),
            status: self.report_status.lock().expect("repo lock").get(&r.id).cloned().unwrap_or_else(|| "open".into()),
            created_at: r.created_at,
        }).collect();
        rows.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        rows.truncate(limit.clamp(1, 500) as usize);
        Ok(rows)
    }
    async fn admin_set_report_status(&self, id: Uuid, status: &str) -> RepoResult<bool> {
        if !self.reports.lock().expect("repo lock").iter().any(|r| r.id == id) { return Ok(false); }
        self.report_status.lock().expect("repo lock").insert(id, status.to_string());
        Ok(true)
    }
    async fn admin_audit_list(&self, limit: i64) -> RepoResult<Vec<AdminAudit>> {
        let mut rows = self.audit.lock().expect("repo lock").clone();
        rows.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        rows.truncate(limit.clamp(1, 500) as usize);
        Ok(rows)
    }
    async fn admin_audit_add(&self, action: &str, detail: &str) -> RepoResult<()> {
        self.audit.lock().expect("repo lock").push(AdminAudit {
            id: Uuid::new_v4(), action: action.into(), detail: detail.into(), created_at: now_unix(),
        });
        Ok(())
    }
    async fn admin_set_banned(&self, id: Uuid, banned: bool, reason: Option<&str>, until: Option<i64>) -> RepoResult<bool> {
        if !self.users.lock().expect("repo lock").contains_key(&id) { return Ok(false); }
        let mut set = self.banned.lock().expect("repo lock");
        if banned {
            set.insert(id);
            self.ban_info.lock().expect("repo lock")
                .insert(id, (reason.map(|r| r.to_string()), until));
        } else {
            set.remove(&id);
            self.ban_info.lock().expect("repo lock").remove(&id);
        }
        Ok(true)
    }
    async fn admin_is_banned(&self, id: Uuid) -> RepoResult<bool> {
        if !self.banned.lock().expect("repo lock").contains(&id) { return Ok(false); }
        Ok(self.ban_info.lock().expect("repo lock").get(&id)
            .and_then(|(_, u)| *u).map(|u| u > now_unix()).unwrap_or(true))
    }
    async fn admin_touch_last_seen(&self, id: Uuid, now: i64) -> RepoResult<()> {
        self.last_seen.lock().expect("repo lock").insert(id, now);
        Ok(())
    }
    async fn list_news(&self, limit: i64) -> RepoResult<Vec<NewsItem>> {
        let now = now_unix();
        let mut rows: Vec<NewsItem> = self.news.lock().expect("repo lock").iter()
            .filter(|n| n.publish_at.unwrap_or(n.created_at) <= now
                && n.expires_at.map(|e| e > now).unwrap_or(true))
            .cloned().collect();
        rows.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        rows.truncate(limit.clamp(1, 100) as usize);
        Ok(rows)
    }
    async fn admin_list_news(&self, limit: i64) -> RepoResult<Vec<NewsItem>> {
        let mut rows = self.news.lock().expect("repo lock").clone();
        rows.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        rows.truncate(limit.clamp(1, 100) as usize);
        Ok(rows)
    }
    async fn create_news(&self, title: &str, body: &str, publish_at: Option<i64>, expires_at: Option<i64>) -> RepoResult<NewsItem> {
        let item = NewsItem {
            id: Uuid::new_v4(),
            title: title.to_string(),
            body: body.to_string(),
            created_at: now_unix(),
            publish_at, expires_at,
        };
        self.news.lock().expect("repo lock").push(item.clone());
        Ok(item)
    }
    async fn delete_news(&self, id: Uuid) -> RepoResult<bool> {
        let mut rows = self.news.lock().expect("repo lock");
        let before = rows.len();
        rows.retain(|n| n.id != id);
        Ok(rows.len() != before)
    }
    async fn list_user_news(&self, user_id: Uuid, limit: i64) -> RepoResult<Vec<NewsItem>> {
        let mut rows: Vec<NewsItem> = self.user_news.lock().expect("repo lock")
            .iter().filter(|(u, _, _)| *u == user_id)
            .map(|(_, _, n)| n.clone()).collect();
        rows.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        rows.truncate(limit.clamp(1, 100) as usize);
        Ok(rows)
    }
    async fn admin_shop(&self) -> RepoResult<AdminShop> {
        let catalog = self.catalog_map();
        let ledger = self.ledger.lock().expect("repo lock").clone();
        let inventory = self.inventory.lock().expect("repo lock").clone();
        let users = self.users.lock().expect("repo lock").clone();
        let refunded_ids: std::collections::HashSet<String> = ledger.iter()
            .filter(|e| e.reason == "shop_refund")
            .filter_map(|e| e.reference.clone()).collect();
        let purchases: Vec<&LedgerEntry> = ledger.iter()
            .filter(|e| e.reason == "shop_purchase").collect();
        let mut items: Vec<AdminShopItem> = catalog.values().cloned().map(|item| {
            let sales_rows: Vec<&&LedgerEntry> = purchases.iter()
                .filter(|e| e.reference.as_deref() == Some(item.id.as_str())).collect();
            let revenue: i64 = sales_rows.iter()
                .filter(|e| !refunded_ids.contains(&e.id.to_string()))
                .map(|e| -e.delta_shahi).sum();
            AdminShopItem {
                owners: inventory.values().filter(|v| v.contains(&item.id)).count() as i64,
                sales: sales_rows.len() as i64,
                revenue_shahi: revenue,
                item,
            }
        }).collect();
        items.sort_by(|a, b| a.item.item_type.cmp(&b.item.item_type)
            .then(a.item.id.cmp(&b.item.id)));
        let mut recent: Vec<AdminPurchase> = purchases.iter().map(|e| {
            let u = users.get(&e.user_id);
            AdminPurchase {
                ledger_id: e.id, user_id: e.user_id,
                username: u.and_then(|u| u.username.clone()),
                display_name: u.map(|u| u.display_name.clone()).unwrap_or_default(),
                item_id: e.reference.clone().unwrap_or_default(),
                price_shahi: -e.delta_shahi, created_at: e.created_at,
                refunded: refunded_ids.contains(&e.id.to_string()),
            }
        }).collect();
        recent.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        recent.truncate(100);
        let mut by_user: HashMap<Uuid, (i64, i64)> = HashMap::new();
        for e in &purchases {
            let row = by_user.entry(e.user_id).or_default();
            row.0 += 1; row.1 += -e.delta_shahi;
        }
        let mut top: Vec<AdminTopBuyer> = by_user.into_iter().map(|(user_id, (n, spent))| {
            let u = users.get(&user_id);
            AdminTopBuyer { user_id,
                username: u.and_then(|u| u.username.clone()),
                display_name: u.map(|u| u.display_name.clone()).unwrap_or_default(),
                purchases: n, spent_shahi: spent }
        }).collect();
        top.sort_by(|a, b| b.spent_shahi.cmp(&a.spent_shahi));
        top.truncate(20);
        Ok(AdminShop {
            total_sales: purchases.len() as i64,
            total_revenue_shahi: items.iter().map(|i| i.revenue_shahi).sum(),
            items, recent_purchases: recent, top_buyers: top,
        })
    }
    async fn admin_shop_set_price(&self, item_id: &str, price: i64) -> RepoResult<bool> {
        let mut catalog = self.catalog.lock().expect("repo lock");
        if catalog.is_empty() { for i in default_catalog() { catalog.insert(i.id.clone(), i); } }
        match catalog.get_mut(item_id) {
            Some(item) => { item.price = price; Ok(true) }
            None => Ok(false),
        }
    }
    async fn admin_shop_set_active(&self, item_id: &str, active: bool) -> RepoResult<bool> {
        let mut catalog = self.catalog.lock().expect("repo lock");
        if catalog.is_empty() { for i in default_catalog() { catalog.insert(i.id.clone(), i); } }
        match catalog.get_mut(item_id) {
            Some(item) => { item.active = active; Ok(true) }
            None => Ok(false),
        }
    }
    async fn admin_shop_grant(&self, user_id: Uuid, item_id: &str) -> RepoResult<bool> {
        if !self.users.lock().expect("repo lock").contains_key(&user_id) {
            return Err(RepoError("unknown user".into()));
        }
        if self.catalog_item(item_id).await?.is_none() {
            return Err(RepoError("unknown item".into()));
        }
        let mut inventory = self.inventory.lock().expect("repo lock");
        let items = inventory.entry(user_id).or_default();
        if items.iter().any(|i| i == item_id) { return Ok(false); }
        items.push(item_id.to_string());
        Ok(true)
    }
    async fn admin_shop_refund(&self, ledger_id: Uuid) -> RepoResult<(Uuid, String, i64)> {
        let mut wallets = self.wallets.lock().expect("repo lock");
        let mut ledger = self.ledger.lock().expect("repo lock");
        let mut inventory = self.inventory.lock().expect("repo lock");
        let purchase = ledger.iter()
            .find(|e| e.id == ledger_id && e.reason == "shop_purchase")
            .cloned().ok_or_else(|| RepoError("unknown purchase".into()))?;
        if ledger.iter().any(|e| e.reason == "shop_refund"
            && e.reference.as_deref() == Some(&ledger_id.to_string())) {
            return Err(RepoError("already refunded".into()));
        }
        let amount = -purchase.delta_shahi;
        let item_id = purchase.reference.clone().unwrap_or_default();
        let balance = wallets.get(&purchase.user_id).copied().unwrap_or(0) + amount;
        wallets.insert(purchase.user_id, balance);
        ledger.push(LedgerEntry {
            id: Uuid::new_v4(), user_id: purchase.user_id,
            delta_shahi: amount, balance_after: balance,
            reason: "shop_refund".to_string(),
            reference: Some(ledger_id.to_string()),
            created_at: now_unix(),
        });
        if let Some(items) = inventory.get_mut(&purchase.user_id) {
            items.retain(|i| i != &item_id);
        }
        Ok((purchase.user_id, item_id, amount))
    }
}

/// In-memory presence store (tests / local dev).
#[derive(Debug, Default)]
pub struct InMemoryPresence {
    pub(crate) map: Mutex<HashMap<Uuid, Uuid>>,
}

impl InMemoryPresence {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl PresenceStore for InMemoryPresence {
    async fn set_presence(&self, user_id: Uuid, room_id: Uuid) -> RepoResult<()> {
        self.map
            .lock()
            .expect("presence lock")
            .insert(user_id, room_id);
        Ok(())
    }

    async fn clear_presence(&self, user_id: Uuid) -> RepoResult<()> {
        self.map.lock().expect("presence lock").remove(&user_id);
        Ok(())
    }

    async fn get_presence(&self, user_id: Uuid) -> RepoResult<Option<Uuid>> {
        Ok(self
            .map
            .lock()
            .expect("presence lock")
            .get(&user_id)
            .copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bot_learning_new_user_normal_then_adapts() {
        let repo = InMemoryRepo::new();
        let user = Uuid::new_v4();
        // New user: normal strength.
        let fresh = repo.bot_profile(user, "hokm").await.unwrap();
        assert_eq!(fresh.strength, 50);
        assert_eq!(fresh.difficulty_level(), 1);
        let players = serde_json::json!([user.to_string(), "bot", "bot", "bot"]);
        let log = serde_json::json!([
            {"seat": 1, "source": "bot", "action": {"ChooseTrump": {"seat": 1, "suit": "Spades"}}},
            {"seat": 0, "source": "human", "action": {"PlayCard": {"seat": 0, "card": {"suit": "Spades", "rank": "Ace"}}}},
        ]);
        for _ in 0..8 {
            repo.apply_bot_learning(
                Uuid::new_v4(), "hokm", &players, 0,
                &serde_json::json!([7, 2]), &log,
            ).await.unwrap();
        }
        let learned = repo.bot_profile(user, "hokm").await.unwrap();
        assert!(learned.strength > 60, "strength {}", learned.strength);
        assert_eq!(learned.games, 8);
        assert_eq!(learned.trump_played, 8);
        // Idempotent on match id.
        let mid = Uuid::new_v4();
        repo.apply_bot_learning(mid, "hokm", &players, 0, &serde_json::json!([7,2]), &log).await.unwrap();
        repo.apply_bot_learning(mid, "hokm", &players, 0, &serde_json::json!([7,2]), &log).await.unwrap();
        assert_eq!(repo.bot_profile(user, "hokm").await.unwrap().games, 9);
    }


    #[tokio::test]
    async fn wheel_prize_grants_claim_once_and_expire() {
        let repo = InMemoryRepo::new();
        let user = Uuid::new_v4();
        let now = now_unix();
        // XP once per spin reference, retry adds nothing.
        assert_eq!(repo.add_xp(user, 30, "wheel:d:req-1").await.unwrap(), 30);
        assert_eq!(repo.add_xp(user, 30, "wheel:d:req-1").await.unwrap(), 30);
        assert_eq!(repo.add_xp(user, 20, "wheel:d:req-2").await.unwrap(), 50);
        assert_eq!(repo.rating(user).await.unwrap().xp(), 50);
        // Temp grant: in inventory while unexpired, out after;
        // replaying the reference never extends the expiry.
        repo.grant_temp_item(user, "frame_gold", now + 3600, "wheel:d:req-3")
            .await
            .unwrap();
        repo.grant_temp_item(user, "frame_gold", now + 999_999, "wheel:d:req-3")
            .await
            .unwrap();
        assert!(repo.inventory(user).await.unwrap().contains(&"frame_gold".to_string()));
        repo.grant_temp_item(user, "table_red_carpet", now - 1, "wheel:d:req-4")
            .await
            .unwrap();
        assert!(!repo
            .inventory(user)
            .await
            .unwrap()
            .contains(&"table_red_carpet".to_string()));
        // A permanently owned item survives temp expiry of the
        // same id (clean revert, no ownership loss).
        repo.grant_item(user, "table_red_carpet").await.unwrap();
        assert!(repo
            .inventory(user)
            .await
            .unwrap()
            .contains(&"table_red_carpet".to_string()));
    }

    #[tokio::test]
    async fn entry_ticket_granted_and_consumed_once() {
        let repo = InMemoryRepo::new();
        let user = Uuid::new_v4();
        assert_eq!(repo.entry_ticket_count(user).await.unwrap(), 0);
        assert!(!repo.consume_entry_ticket(user, "match_entry:r:1").await.unwrap());
        // Grant once per spin reference.
        repo.grant_entry_ticket(user, "wheel:d:req-1").await.unwrap();
        repo.grant_entry_ticket(user, "wheel:d:req-1").await.unwrap();
        assert_eq!(repo.entry_ticket_count(user).await.unwrap(), 1);
        // Consume once; same entry reference retry is still
        // ticket-paid and burns no second ticket.
        assert!(repo.consume_entry_ticket(user, "match_entry:r:1").await.unwrap());
        assert!(repo.consume_entry_ticket(user, "match_entry:r:1").await.unwrap());
        assert_eq!(repo.entry_ticket_count(user).await.unwrap(), 0);
        assert!(!repo.consume_entry_ticket(user, "match_entry:r:2").await.unwrap());
        // Abort restores the ticket exactly once.
        assert!(repo.release_entry_ticket(user, "match_entry:r:1").await.unwrap());
        assert!(!repo.release_entry_ticket(user, "match_entry:r:1").await.unwrap());
        assert_eq!(repo.entry_ticket_count(user).await.unwrap(), 1);
        assert!(repo.consume_entry_ticket(user, "match_entry:r:3").await.unwrap());
        assert_eq!(repo.entry_ticket_count(user).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn admin_shop_price_grant_refund_and_welcome_once() {
        let repo = InMemoryRepo::new();
        let user = repo.create_user("مهران").await.unwrap();
        // Welcome letter exactly once; re-login (get_or_create) no dup.
        assert_eq!(repo.list_user_news(user.id, 10).await.unwrap().len(), 1);
        let again = repo.get_or_create_device_user("dev-welcome-1", "مهران").await.unwrap();
        let again2 = repo.get_or_create_device_user("dev-welcome-1", "مهران").await.unwrap();
        assert_eq!(again.id, again2.id);
        assert_eq!(repo.list_user_news(again.id, 10).await.unwrap().len(), 1);
        // Existing user created before feature: no welcome row.
        assert!(repo.list_user_news(Uuid::new_v4(), 10).await.unwrap().is_empty());
        // Price edit is the catalog authority.
        assert!(repo.admin_shop_set_price("deck_achaemenid", 450).await.unwrap());
        assert_eq!(repo.catalog_item("deck_achaemenid").await.unwrap().unwrap().price, 450);
        assert!(repo.admin_shop_set_active("deck_achaemenid", false).await.unwrap());
        assert!(!repo.catalog_item("deck_achaemenid").await.unwrap().unwrap().active);
        assert!(!repo.admin_shop_set_price("nope", 1).await.unwrap());
        // Grant once, second is already-owned.
        assert!(repo.admin_shop_grant(user.id, "frame_jeweled").await.unwrap());
        assert!(!repo.admin_shop_grant(user.id, "frame_jeweled").await.unwrap());
        assert!(repo.admin_shop_grant(Uuid::new_v4(), "frame_jeweled").await.is_err());
        // Purchase then refund once only; balance and ownership restored.
        repo.credit(user.id, 900, "starter", Some("starter")).await.unwrap();
        assert_eq!(repo.purchase_item(user.id, "deck_sassanid", 800).await.unwrap(), (100, false));
        let shop = repo.admin_shop().await.unwrap();
        assert_eq!(shop.total_sales, 1);
        assert_eq!(shop.total_revenue_shahi, 800);
        let ledger_id = shop.recent_purchases[0].ledger_id;
        let (uid, item, amount) = repo.admin_shop_refund(ledger_id).await.unwrap();
        assert_eq!((uid, item.as_str(), amount), (user.id, "deck_sassanid", 800));
        assert_eq!(repo.balance(user.id).await.unwrap(), 900);
        assert!(!repo.inventory(user.id).await.unwrap().contains(&"deck_sassanid".to_string()));
        assert!(repo.admin_shop_refund(ledger_id).await.is_err());
        assert_eq!(repo.admin_shop().await.unwrap().total_revenue_shahi, 0);
    }

    #[tokio::test]
    async fn shahi_purchase_charges_once_and_validates_balance() {
        let repo = InMemoryRepo::default();
        let user = Uuid::new_v4();
        repo.credit(user, 500, "starter", Some("starter")).await.unwrap();
        assert_eq!(repo.purchase_item(user, "deck_achaemenid", 400).await.unwrap(), (100, false));
        // Replay: already owned, no second charge.
        assert_eq!(repo.purchase_item(user, "deck_achaemenid", 400).await.unwrap(), (100, true));
        assert!(repo.purchase_item(user, "frame_anim_simorgh", 600).await.is_err());
        assert_eq!(repo.balance(user).await.unwrap(), 100);
        assert_eq!(repo.inventory(user).await.unwrap(), vec!["deck_achaemenid"]);
    }

    #[test]
    fn chosen_gender_is_fixed_on_server() {
        // ثبت‌نام مرد: حرکت روی خط مردان آزاد، تغییر به بانو رد.
        assert_eq!(fixed_avatar(101, 158), 158);
        assert_eq!(fixed_avatar(101, 201), 101);
        assert_eq!(fixed_avatar(130, 0), 130);
        // ثبت‌نام بانو: تغییر به مرد رد.
        assert_eq!(fixed_avatar(201, 224), 224);
        assert_eq!(fixed_avatar(201, 101), 201);
        // کاربر قدیمی بدون جنسیت یک بار انتخاب می‌کند.
        assert_eq!(fixed_avatar(0, 101), 101);
        assert_eq!(fixed_avatar(1, 201), 201);
        // بدون انتخاب سیمرغ.
        assert_eq!(fixed_avatar(0, 0), 0);
        assert_eq!(fixed_avatar(0, 7), 0);
    }

    #[tokio::test]
    async fn device_identity_is_persistent() {
        let repo = InMemoryRepo::new();
        let first = repo.get_or_create_device_user("device-abc", "مهران").await.unwrap();
        let again = repo.get_or_create_device_user("device-abc", "مهران").await.unwrap();
        assert_eq!(first.id, again.id);
        let other = repo.get_or_create_device_user("device-xyz", "مهران").await.unwrap();
        assert_ne!(first.id, other.id);
        // Rewarded-ad credit idempotent per key.
        assert_eq!(repo.credit(first.id, 100, "rewarded_ad", Some("rewarded_ad:k1")).await.unwrap(), 100);
        assert_eq!(repo.credit(first.id, 100, "rewarded_ad", Some("rewarded_ad:k1")).await.unwrap(), 100);
    }

    #[tokio::test]
    async fn in_memory_round_trip() {
        let repo = InMemoryRepo::new();
        let user = repo.create_user("مهران").await.unwrap();
        assert_eq!(
            repo.get_user(user.id).await.unwrap().unwrap().display_name,
            "مهران"
        );
        assert!(repo.get_user(Uuid::new_v4()).await.unwrap().is_none());

        let record = MatchRecord {
            id: Uuid::new_v4(),
            game: "hokm".into(),
            room_code: Some("AB3K9Q".into()),
            rules: serde_json::json!({}),
            seed_hex: "00".repeat(32),
            action_log: serde_json::json!([]),
            winner_team: Some(0),
            scores: serde_json::json!([7, 3]),
            players: serde_json::json!([]),
            started_at: 1,
            finished_at: 2,
        };
        repo.save_match(&record).await.unwrap();
        assert_eq!(repo.match_count(), 1);
        assert_eq!(
            repo.get_match(record.id)
                .await
                .unwrap()
                .unwrap()
                .winner_team,
            Some(0)
        );

        // شاهی wallet: credit/debit/ledger/idempotency/insufficient funds.
        let wallet_user = repo.create_user("خریدار").await.unwrap();
        assert_eq!(repo.balance(wallet_user.id).await.unwrap(), 0);
        assert_eq!(
            repo.credit(wallet_user.id, 500, "match_win", Some("match-1"))
                .await
                .unwrap(),
            500
        );
        // Replay of the same grant is a no-op.
        assert_eq!(
            repo.credit(wallet_user.id, 500, "match_win", Some("match-1"))
                .await
                .unwrap(),
            500
        );
        assert_eq!(
            repo.debit(wallet_user.id, 200, "purchase", Some("deck-nader-shah"))
                .await
                .unwrap(),
            300
        );
        assert!(repo
            .debit(wallet_user.id, 301, "purchase", Some("deck-qajar"))
            .await
            .is_err());
        assert_eq!(repo.balance(wallet_user.id).await.unwrap(), 300);
        assert_eq!(repo.ledger(wallet_user.id).await.unwrap().len(), 2);
        repo.grant_item(wallet_user.id, "deck-nader-shah")
            .await
            .unwrap();
        repo.grant_item(wallet_user.id, "deck-nader-shah")
            .await
            .unwrap();
        assert_eq!(
            repo.inventory(wallet_user.id).await.unwrap(),
            vec!["deck-nader-shah"]
        );

        let presence = InMemoryPresence::new();
        presence.set_presence(user.id, record.id).await.unwrap();
        assert_eq!(
            presence.get_presence(user.id).await.unwrap(),
            Some(record.id)
        );
        presence.clear_presence(user.id).await.unwrap();
        assert_eq!(presence.get_presence(user.id).await.unwrap(), None);
    }
}
