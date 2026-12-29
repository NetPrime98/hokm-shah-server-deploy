//! HTTP + WebSocket application: auth endpoint, room registry,
//! quick-match queues, and per-connection message dispatch.
//!
//! Game state itself lives in table actors (`table.rs`); this module
//! only routes users into rooms and forwards intents to the actor that
//! owns their seat.

use crate::auth::{issue_token, validate_display_name, verify_token, AuthProvider, GuestProvider};
use crate::client_logs::{
    hashed_ip_key, server_record, InMemoryLogStore, IncomingLog, LogRecord, LogRepository,
    MAX_BATCH, MAX_BODY_BYTES,
};
use crate::config::ServerConfig;
use crate::protocol::{
    parse_client_msg, ClientMsg, GameKind, ProtocolError, PublicUser, RoomRules, RoomSettings,
    SeatInfo, ServerMsg,
};
use crate::ratelimit::RateLimiter;
use crate::repo::{
    AdminRepository, InMemoryRepo, MatchRepository, ModerationRepository, PresenceStore,
    MissionRepository, RatingRepository, ReportRecord, UserRepository, WalletRepository,
};
use crate::sync_store::{ChatSyncMessage, SyncRepository};
use crate::table::{spawn_table, ActorEvent, SeatAssignment, TableCmd, TableSpawn};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use serde::Deserialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use uuid::Uuid;

/// Stake tiers (owner 2026-12-15): entry 50/200/500 شاهی, fixed
/// system-funded prize 100/400/1000 per human winner. Entry is
/// a cost only and never funds the prize; refunded on abort.
/// The tier rides in the room rules (`stake_entry`, validated
/// in protocol::RoomRules::parse against STAKE_TIERS).

/// Fixed system prize payouts for a finished match: one
/// (user, prize) per human on the winning
/// team. Bot seats are not user ids in `players`, so they are
/// skipped naturally.
fn system_win_payouts(
    players: &serde_json::Value,
    winner_team: i16,
    prize: i64,
) -> Vec<(Uuid, i64)> {
    let Some(seats) = players.as_array() else {
        return Vec::new();
    };
    seats
        .iter()
        .enumerate()
        .filter(|(seat, _)| (*seat as i16) % 2 == winner_team)
        .filter_map(|(_, o)| o.as_str().and_then(|t| Uuid::parse_str(t).ok()))
        .map(|user_id| (user_id, prize))
        .collect()
}

/// Persian digits for user-facing amounts (۵۰، ۲۰۰، ۵۰۰).
fn fa_digits(n: i64) -> String {
    n.to_string()
        .chars()
        .map(|c| match c {
            '0'..='9' => char::from_u32('۰' as u32 + c as u32 - '0' as u32).unwrap(),
            _ => c,
        })
        .collect()
}

/// Table theme a lobby invite carries (زمین بازی). "wooden" is
/// the only table the app ships since 2026-12-17, so a cosmetic
/// theme must never reject an invite (owner 2026-12-18: the
/// invite still failed with «زمین بازی معتبر نیست» when a server
/// ran an older whitelist). Any value an older/newer build sends
/// is normalized to the wooden table; no value stays no value.
fn valid_invite_table_theme(
    table_theme: Option<String>,
) -> Result<Option<String>, ProtocolError> {
    Ok(table_theme.map(|_| "wooden".to_string()))
}

/// Shared application state.
pub struct AppState {
    pub config: ServerConfig,
    users: Arc<dyn UserRepository>,
    matches: Arc<dyn MatchRepository>,
    ratings: Arc<dyn RatingRepository>,
    wallets: Arc<dyn WalletRepository>,
    moderation: Arc<dyn ModerationRepository>,
    presence: Arc<dyn PresenceStore>,
    guest_auth: GuestProvider,
    /// Email verification codes: email -> (code hash, expiry unix,
    /// attempts, last sent unix). Codes expire in 10 min, max 5 tries,
    /// resend at most once a minute.
    email_codes: Mutex<HashMap<String, (u64, i64, u32, i64)>>,
    registry: Mutex<Registry>,
    user_limiter: RateLimiter,
    ip_limiter: RateLimiter,
    chat_limiter: RateLimiter,
    /// Public lobby chat: one message per user per 30s.
    lobby_limiter: RateLimiter,
    /// Lobby invites have their OWN 30s cooldown: sharing the
    /// chat limiter meant sending an invite muted the host's
    /// chat for 30s (owner 2026-12-15).
    lobby_invite_limiter: RateLimiter,
    supervisor_tx: mpsc::Sender<ActorEvent>,
    /// Admin panel store; set only on the primary server.
    admin: Mutex<Option<Arc<dyn AdminRepository>>>,
    /// ماموریت روزانه store (primary account data, like wallet).
    missions: Mutex<Option<Arc<dyn MissionRepository>>>,
    /// Bug/crash log store (client_logs.rs). Defaults to in-memory;
    /// main swaps in Postgres (primary) or the forwarding remote
    /// repo (secondary) via `enable_log_store`.
    logs: Mutex<Arc<dyn LogRepository>>,
    /// POST /client-logs bucket per hashed IP: burst 20, then
    /// ~20/min sustained. The raw IP is never stored.
    log_limiter: RateLimiter,
    /// Last server-error log per category (unix secs): an outage
    /// must not flood the table with the same row.
    server_log_last: Mutex<HashMap<String, i64>>,
    /// Sharded locks serializing شاهی sync frames per user:
    /// the balance is fetched inside the lock at send time, so
    /// a slow reconnect fetch can never overwrite a newer
    /// post-entry / post-prize balance with a stale one.
    wallet_sync: [tokio::sync::Mutex<()>; 16],
    /// Two-server redundancy store (phase 2+3): local mirror +
    /// outbox + shared chat on this server. Set by main/tests.
    sync_store: Mutex<Option<Arc<dyn SyncRepository>>>,
    /// Iran-primary only: peer client for chat relay push/pull.
    /// Chat is active-active: messages originate on both
    /// servers, Iran pushes its own and pulls Altare's.
    chat_remote: Mutex<Option<Arc<crate::sync::RemoteAccountRepo>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RoomStatus {
    Waiting,
    Playing,
    Finished,
}

enum Occupant {
    Empty,
    /// Fixed online persona seat (personas::PERSONAS index).
    Bot(usize),
    Human {
        user_id: Uuid,
        display_name: String,
        level: i64,
        tx: Option<mpsc::Sender<String>>,
        /// App backgrounded since (presence away), tracked in
        /// the registry so it survives waiting room -> match
        /// start, entry debit, and socket reconnect. Without
        /// this, presence sent before the table actor existed
        /// was dropped and bots played / lights burned while
        /// the player was in another app (audit 2026-12-27).
        away_since: Option<Instant>,
    },
}

struct Room {
    code: Option<String>,
    rules: RoomRules,
    /// Host-chosen table theme id (زمین بازی), shown to everyone
    /// seated at this room; None = each player's own table.
    table_theme: Option<String>,
    settings: RoomSettings,
    host: Uuid,
    /// Half-filled persona room advertised in the lobby
    /// (owner 2026-12-16); starts shortly after a human joins.
    seeded: bool,
    /// Level personas are picked near (quick-match level).
    level_hint: i64,
    status: RoomStatus,
    seats: [Occupant; 4],
    table_tx: Option<mpsc::Sender<TableCmd>>,
    /// Users who voluntarily left this match: they can never
    /// re-enter it (owner 2026-12-18).
    departed: Vec<Uuid>,
}

struct QueueEntry {
    user_id: Uuid,
    display_name: String,
    tx: mpsc::Sender<String>,
    /// App backgrounded while queued: carried into the seat
    /// so the formed match starts paused for them.
    away_since: Option<Instant>,
    rules: RoomRules,
    settings: RoomSettings,
    /// Displayed XP level at queue time (seat ⭐).
    level: i64,
    /// Internal rating bracket for fair same-strength
    /// matchmaking (owner 2026-12-14); never shown to users,
    /// who only see the XP level (owner 2026-12-27).
    bracket: i64,
}

/// One replayable public-lobby item (chat or invite). Kept so a
/// player who switches to another app and returns resyncs the
/// messages sent while away instead of seeing a dead, empty chat.
#[derive(Clone)]
enum LobbyHistoryItem {
    Chat {
        id: u64,
        /// Global message UUID for two-server dedup (None for
        /// local-only persona lines).
        uuid: Option<Uuid>,
        user_id: Uuid,
        display_name: String,
        text: String,
    },
    Invite {
        id: u64,
        from: PublicUser,
        code: String,
        game: GameKind,
        player_count: u8,
        table_theme: Option<String>,
        target_points: u32,
        stake_entry: i64,
    },
}

impl LobbyHistoryItem {
    fn sender(&self) -> Uuid {
        match self {
            LobbyHistoryItem::Chat { user_id, .. } => *user_id,
            LobbyHistoryItem::Invite { from, .. } => from.user_id,
        }
    }

    /// Wire form for history replay on (re)join: flagged
    /// `history:true` so clients never badge replayed old
    /// messages as unread (owner 2026-12-15).
    fn to_wire_history(&self) -> String {
        let mut value: serde_json::Value =
            serde_json::from_str(&self.to_wire()).unwrap_or_default();
        if let Some(obj) = value.as_object_mut() {
            obj.insert("history".into(), serde_json::json!(true));
        }
        value.to_string()
    }

    fn to_wire(&self) -> String {
        match self {
            LobbyHistoryItem::Chat {
                id,
                user_id,
                display_name,
                text,
                ..
            } => ServerMsg::LobbyChat {
                id: *id,
                user_id: *user_id,
                display_name: display_name.clone(),
                text: text.clone(),
            }
            .to_wire(),
            LobbyHistoryItem::Invite {
                id,
                from,
                code,
                game,
                player_count,
                table_theme,
                target_points,
                stake_entry,
            } => ServerMsg::LobbyInvite {
                id: *id,
                from: from.clone(),
                code: code.clone(),
                game: *game,
                player_count: *player_count,
                table_theme: table_theme.clone(),
                target_points: *target_points,
                stake_entry: *stake_entry,
                stake_prize: stake_entry * 2,
            }
            .to_wire(),
        }
    }
}

#[derive(Default)]
struct Registry {
    rooms: HashMap<Uuid, Room>,
    code_to_room: HashMap<String, Uuid>,
    /// user -> (room, seat) for seated users (waiting or playing).
    user_seat: HashMap<Uuid, (Uuid, u8)>,
    /// Quick-match queues keyed by (game, player_count,
    /// target_points, stake_entry): only same-tier, same-level
    /// players are ever seated together.
    queues: HashMap<(GameKind, u8, u32, i64), Vec<QueueEntry>>,
    queued_users: HashMap<Uuid, (GameKind, u8, u32, i64)>,
    /// Online users: id -> (display name, socket).
    online: HashMap<Uuid, (String, mpsc::Sender<String>)>,
    /// Public lobby chat members + per-user mutes.
    lobby_members: HashSet<Uuid>,
    lobby_muted: HashMap<Uuid, HashSet<Uuid>>,
    /// Last lobby items for reconnect resync (capped in push).
    lobby_history: VecDeque<LobbyHistoryItem>,
    lobby_next_id: u64,
    /// Chat message UUIDs already shown here (relay dedup).
    lobby_chat_uuids: HashSet<Uuid>,
    /// Pending friend requests (from, to) + accepted friendships
    /// (normalized pairs). Persisted in Postgres schema 0004; the
    /// in-memory registry is authoritative for this milestone.
    friend_requests: HashSet<(Uuid, Uuid)>,
    friendships: HashSet<(Uuid, Uuid)>,
    /// Last known display names (for offline friends list).
    names: HashMap<Uuid, String>,
    /// Bumped whenever a queue changes; stale bot-fill timers check it.
    queue_generation: HashMap<(GameKind, u8, u32, i64), u64>,
    /// Humans whose online entry fee was collected per room,
    /// kept only so an aborted match can refund each of them.
    /// Entry fees never fund the win prize (fixed system prize).
    entry_paid: HashMap<Uuid, (Vec<Uuid>, i64)>,
    /// Persona activity counter (rotates seeded tables).
    persona_tick: u64,
}

enum JoinOutcome {
    Waiting { room_id: Uuid, full: bool, seeded: bool },
    Replaced {
        room_id: Uuid,
        seat: usize,
        bot_idx: usize,
        table_tx: mpsc::Sender<TableCmd>,
        stake_entry: i64,
    },
    /// Already seated in this very room (double tap / resent
    /// intent after reconnect): reattach instead of
    /// already_in_room.
    Reattach {
        room_id: Uuid,
        seat: u8,
        table_tx: Option<mpsc::Sender<TableCmd>>,
        away_since: Option<Instant>,
    },
}

/// Drops a user_seat entry that no longer points at a live
/// seat: room gone, match finished, or the table actor has
/// ended (supervisor cleanup may not have run yet). Without
/// this, joining by code right after another game fails with
/// already_in_room.
fn clean_stale_seat(reg: &mut Registry, user_id: Uuid) {
    let stale = match reg.user_seat.get(&user_id) {
        None => false,
        Some((room_id, _)) => match reg.rooms.get(room_id) {
            None => true,
            Some(room) => {
                room.status == RoomStatus::Finished
                    || (room.status == RoomStatus::Playing
                        && room
                            .table_tx
                            .as_ref()
                            .map_or(false, |tx| tx.is_closed()))
            }
        },
    };
    if stale {
        reg.user_seat.remove(&user_id);
    }
}

/// Removes a quick-match queue entry (explicit create/join
/// supersedes it; a disconnect alone keeps it for reconnect,
/// and form_quick_match prunes dead sockets).
fn remove_from_queue(reg: &mut Registry, user_id: Uuid) {
    if let Some(key) = reg.queued_users.remove(&user_id) {
        if let Some(queue) = reg.queues.get_mut(&key) {
            queue.retain(|e| e.user_id != user_id);
        }
        let generation = reg.queue_generation.entry(key).or_insert(0);
        *generation += 1;
    }
}

/// Leaves a waiting room the user is seated in (host leaving
/// closes it and notifies members, same as a disconnect).
/// A live match is an error: it must be left explicitly.
fn leave_waiting_room(reg: &mut Registry, user_id: Uuid) -> Result<(), ProtocolError> {
    clean_stale_seat(reg, user_id);
    let Some((room_id, seat)) = reg.user_seat.get(&user_id).copied() else {
        return Ok(());
    };
    let Some(room) = reg.rooms.get_mut(&room_id) else {
        reg.user_seat.remove(&user_id);
        return Ok(());
    };
    if room.status == RoomStatus::Playing {
        return Err(ProtocolError::new(
            "already_in_room",
            "همین حالا سر یک میز هستی",
        ));
    }
    if room.host == user_id {
        let members: Vec<Uuid> = room
            .seats
            .iter()
            .filter_map(|o| match o {
                Occupant::Human { user_id, .. } => Some(*user_id),
                _ => None,
            })
            .collect();
        let notify: Vec<mpsc::Sender<String>> = room
            .seats
            .iter()
            .filter_map(|o| match o {
                Occupant::Human {
                    user_id: member,
                    tx: Some(tx),
                    ..
                } if *member != user_id => Some(tx.clone()),
                _ => None,
            })
            .collect();
        let code = room.code.clone();
        let _ = room;
        for member in members {
            reg.user_seat.remove(&member);
        }
        if let Some(code) = code {
            reg.code_to_room.remove(&code);
        }
        reg.rooms.remove(&room_id);
        let wire = ServerMsg::error("host_left", "میزبان اتاق را ترک کرد؛ اتاق بسته شد")
            .to_wire();
        for tx in notify {
            let _ = tx.try_send(wire.clone());
        }
    } else {
        room.seats[seat as usize] = Occupant::Empty;
        let _ = room;
        reg.user_seat.remove(&user_id);
    }
    Ok(())
}

/// Seats `user_id` in the room `code` points at. A finished
/// room (or one whose table actor already ended) is replaced
/// by a fresh waiting room under the same code, so the code
/// keeps working for a rematch / next game instead of
/// answering room_full forever.
fn join_target(
    reg: &mut Registry,
    user_id: Uuid,
    display_name: &str,
    level: i64,
    tx: &mpsc::Sender<String>,
    code: &str,
    room_id: Uuid,
) -> Result<JoinOutcome, ProtocolError> {
    let (status, table_closed) = match reg.rooms.get(&room_id) {
        Some(room) => (
            room.status,
            room.table_tx.as_ref().map_or(false, |t| t.is_closed()),
        ),
        None => {
            return Err(ProtocolError::new(
                "room_not_found",
                "چنین اتاقی پیدا نشد",
            ))
        }
    };
    if status == RoomStatus::Finished
        || (status == RoomStatus::Playing && table_closed)
    {
        let old = reg.rooms.remove(&room_id).expect("room checked above");
        // Old occupants are free again (supervisor cleanup for
        // the old room_id is now a no-op for seats; its wallet
        // work is keyed by room_id/entry_paid and still runs).
        reg.user_seat.retain(|_, (rid, _)| *rid != room_id);
        let new_room_id = Uuid::new_v4();
        let mut seats = [
            Occupant::Empty,
            Occupant::Empty,
            Occupant::Empty,
            Occupant::Empty,
        ];
        seats[0] = Occupant::Human {
            user_id,
            display_name: display_name.to_string(),
            level,
            tx: Some(tx.clone()),
            away_since: None,
        };
        reg.code_to_room.insert(code.to_string(), new_room_id);
        reg.user_seat.insert(user_id, (new_room_id, 0));
        reg.rooms.insert(
            new_room_id,
            Room {
                code: Some(code.to_string()),
                rules: old.rules,
                table_theme: old.table_theme,
                settings: old.settings,
                host: user_id,
                seeded: false,
                level_hint: old.level_hint,
                status: RoomStatus::Waiting,
                seats,
                table_tx: None,
                departed: Vec::new(),
            },
        );
        return Ok(JoinOutcome::Waiting {
            room_id: new_room_id,
            full: false,
            seeded: false,
        });
    }
    let room = reg
        .rooms
        .get_mut(&room_id)
        .ok_or_else(|| ProtocolError::new("room_not_found", "چنین اتاقی پیدا نشد"))?;
    if room.departed.contains(&user_id) {
        return Err(ProtocolError::new(
            "already_left",
            "از این بازی خارج شدی و دیگه نمی‌تونی برگردی توش",
        ));
    }
    let player_count = room.rules.player_count() as usize;
    if room.status == RoomStatus::Playing && room.seeded {
        // Start moment: the table actor does not exist yet, so
        // there is nobody to hand the seat to. Ask for a retry
        // instead of seating a human the actor never sees.
        let Some(table_tx) = room.table_tx.clone() else {
            return Err(ProtocolError::new(
                "match_not_started",
                "بازی در حال شروع است؛ چند لحظه دیگه دوباره تلاش کن",
            ));
        };
        let (seat, bot_idx) = room.seats[..player_count]
            .iter()
            .enumerate()
            .find_map(|(i, o)| match o {
                Occupant::Bot(idx) => Some((i, *idx)),
                _ => None,
            })
            .ok_or_else(|| ProtocolError::new("room_full", "میز پر است"))?;
        let stake_entry = room.rules.stake_entry();
        room.seats[seat] = Occupant::Human {
            user_id,
            display_name: display_name.to_string(),
            level,
            tx: Some(tx.clone()),
            away_since: None,
        };
        reg.user_seat.insert(user_id, (room_id, seat as u8));
        reg.entry_paid
            .entry(room_id)
            .or_insert_with(|| (Vec::new(), stake_entry))
            .0
            .push(user_id);
        Ok(JoinOutcome::Replaced {
            room_id,
            seat,
            bot_idx,
            table_tx,
            stake_entry,
        })
    } else {
        if room.status != RoomStatus::Waiting {
            return Err(ProtocolError::new("room_full", "این میز شروع شده است"));
        }
        let seat = room.seats[..player_count]
            .iter()
            .position(|o| matches!(o, Occupant::Empty))
            .ok_or_else(|| ProtocolError::new("room_full", "میز پر است"))?;
        room.seats[seat] = Occupant::Human {
            user_id,
            display_name: display_name.to_string(),
            level,
            tx: Some(tx.clone()),
            away_since: None,
        };
        let full = room.seats[..player_count]
            .iter()
            .all(|o| !matches!(o, Occupant::Empty));
        let seeded = room.seeded;
        reg.user_seat.insert(user_id, (room_id, seat as u8));
        Ok(JoinOutcome::Waiting {
            room_id,
            full,
            seeded,
        })
    }
}

impl AppState {
    pub fn new(
        config: ServerConfig,
        users: Arc<dyn UserRepository>,
        matches: Arc<dyn MatchRepository>,
        moderation: Arc<dyn ModerationRepository>,
        presence: Arc<dyn PresenceStore>,
    ) -> Arc<Self> {
        // Dev/test default: in-memory wallet + rating. Production
        // wiring (main) passes Postgres or remote-primary repos via
        // `with_account_repos` so شاهی/رتبه survive restarts and are
        // shared between the two servers.
        let account = Arc::new(InMemoryRepo::new());
        let state = Self::with_account_repos(
            config, users, matches, moderation, presence, account.clone(), account.clone(),
        );
        state.enable_missions(account);
        state
    }

    /// Enables the /admin panel data store (primary server only).
    pub fn enable_admin(&self, repo: Arc<dyn AdminRepository>) {
        *self.admin.lock().expect("admin lock") = Some(repo);
    }
    fn admin_repo(&self) -> Option<Arc<dyn AdminRepository>> {
        self.admin.lock().expect("admin lock").clone()
    }

    /// Enables daily missions with the account-data store.
    pub fn enable_missions(&self, repo: Arc<dyn MissionRepository>) {
        *self.missions.lock().expect("missions lock") = Some(repo);
    }
    fn missions_repo(&self) -> Option<Arc<dyn MissionRepository>> {
        self.missions.lock().expect("missions lock").clone()
    }

    /// Enables the two-server redundancy store on this server
    /// (mirror/outbox/shared chat; internal sync endpoints).
    pub fn enable_sync_store(&self, repo: Arc<dyn SyncRepository>) {
        *self.sync_store.lock().expect("sync store lock") = Some(repo);
    }
    fn sync_repo(&self) -> Option<Arc<dyn SyncRepository>> {
        self.sync_store.lock().expect("sync store lock").clone()
    }
    /// Iran-primary only: peer client used to relay public
    /// chat (push Iran messages, pull Altare messages).
    pub fn enable_chat_relay(&self, remote: Arc<crate::sync::RemoteAccountRepo>) {
        *self.chat_remote.lock().expect("chat relay lock") = Some(remote);
    }
    fn chat_remote(&self) -> Option<Arc<crate::sync::RemoteAccountRepo>> {
        self.chat_remote.lock().expect("chat relay lock").clone()
    }

    /// Swaps the bug/crash log store (Postgres on the primary,
    /// forwarding-to-primary on the secondary; see main).
    pub fn enable_log_store(&self, repo: Arc<dyn LogRepository>) {
        *self.logs.lock().expect("log store lock") = repo;
    }
    fn log_repo(&self) -> Arc<dyn LogRepository> {
        self.logs.lock().expect("log store lock").clone()
    }

    /// Records one server-side error row (source=server), throttled
    /// to one per category per 10s so an outage cannot flood the
    /// table. Fire-and-forget: never blocks or fails the caller,
    /// and the message is sanitized before storage. Callers must
    /// not pass chat/کری text, hand cards or user identifiers.
    pub fn log_server_error(&self, category: &str, message: &str) {
        self.log_server_level(category, "error", message, 10);
    }

    /// Warning variant with a longer throttle, for routine
    /// mobile disconnects that are not server faults.
    pub fn log_server_warn(&self, category: &str, message: &str) {
        self.log_server_level(category, "warn", message, 60);
    }

    fn log_server_level(
        &self,
        category: &str,
        level: &str,
        message: &str,
        throttle_secs: i64,
    ) {
        let now = crate::repo::now_unix();
        {
            let mut last = self.server_log_last.lock().expect("server log lock");
            if last.len() > 256 {
                last.clear();
            }
            if last
                .get(category)
                .map(|t| now - t < throttle_secs)
                .unwrap_or(false)
            {
                return;
            }
            last.insert(category.to_string(), now);
        }
        self.log_server_record(server_record(category, level, message));
    }

    /// Stores one already-built server row (panic hook sink).
    /// Works from any thread: spawns on the current runtime when
    /// there is one, else a short-lived thread with its own.
    pub fn log_server_record(&self, record: LogRecord) {
        let repo = self.log_repo();
        let insert = async move {
            let _ = repo.insert_logs(vec![record]).await;
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::spawn(insert);
        } else {
            std::thread::spawn(move || {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    rt.block_on(insert);
                }
            });
        }
    }

    /// Full constructor: `wallets`/`ratings` are the account-data
    /// stores — local Postgres on the primary server, or
    /// `sync::RemoteAccountRepo` forwarding to the primary on the
    /// secondary (docs/two-server-sync.md).
    pub fn with_account_repos(
        config: ServerConfig,
        users: Arc<dyn UserRepository>,
        matches: Arc<dyn MatchRepository>,
        moderation: Arc<dyn ModerationRepository>,
        presence: Arc<dyn PresenceStore>,
        wallets: Arc<dyn WalletRepository>,
        ratings: Arc<dyn RatingRepository>,
    ) -> Arc<Self> {
        let (supervisor_tx, supervisor_rx) = mpsc::channel(64);
        let state = Arc::new(Self {
            user_limiter: RateLimiter::new(config.user_rate.0, config.user_rate.1),
            ip_limiter: RateLimiter::new(config.ip_rate.0, config.ip_rate.1),
            chat_limiter: RateLimiter::new(config.chat_rate.0, config.chat_rate.1),
            lobby_limiter: RateLimiter::new(1.0, 1.0 / 30.0),
            lobby_invite_limiter: RateLimiter::new(1.0, 1.0 / 30.0),
            guest_auth: GuestProvider::new(users.clone()),
            email_codes: Mutex::new(HashMap::new()),
            config,
            users,
            matches,
            ratings,
            wallets,
            moderation,
            presence,
            registry: Mutex::new(Registry::default()),
            supervisor_tx,
            admin: Mutex::new(None),
            missions: Mutex::new(None),
            logs: Mutex::new(Arc::new(InMemoryLogStore::new())),
            log_limiter: RateLimiter::new(20.0, 20.0 / 60.0),
            server_log_last: Mutex::new(HashMap::new()),
            wallet_sync: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            sync_store: Mutex::new(None),
            chat_remote: Mutex::new(None),
        });
        // Supervisor: persist finished matches, free their seats.
        let weak = Arc::downgrade(&state);
        tokio::spawn(async move {
            let mut rx = supervisor_rx;
            while let Some(event) = rx.recv().await {
                let Some(state) = weak.upgrade() else { break };
                match event {
                    ActorEvent::MatchFinished { room_id, record } => {
                        if let Err(err) = state.matches.save_match(&record).await {
                            tracing::error!(%err, "failed to persist match record");
                            state.log_server_error(
                                "match_persist",
                                &format!("failed to persist match record: {err}"),
                            );
                        }
                        // شمار بازیکن (online rating): server-side,
                        // once per finished match.
                        if let Some(winner_team) = record.winner_team {
                            // Idempotent on match id; retry in the
                            // background so a primary-server hiccup
                            // (secondary forwarding) does not lose
                            // the rating or block the supervisor.
                            let ratings = state.ratings.clone();
                            let log_state = state.clone();
                            let (match_id, players) = (record.id, record.players.clone());
                            // یادگیری ربات‌ها: bots learn each
                            // human's public patterns + result.
                            {
                                let ratings = state.ratings.clone();
                                let (game, scores, action_log) = (
                                    record.game.clone(),
                                    record.scores.clone(),
                                    record.action_log.clone(),
                                );
                                let players = record.players.clone();
                                tokio::spawn(async move {
                                    for attempt in 0..5 {
                                        match ratings
                                            .apply_bot_learning(
                                                match_id,
                                                &game,
                                                &players,
                                                winner_team,
                                                &scores,
                                                &action_log,
                                            )
                                            .await
                                        {
                                            Ok(()) => return,
                                            Err(err) => {
                                                tracing::error!(%err, attempt, "bot learning apply failed");
                                                tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
                                            }
                                        }
                                    }
                                });
                            }
                            tokio::spawn(async move {
                                for attempt in 0..5 {
                                    match ratings
                                        .apply_match_rating(match_id, &players, winner_team)
                                        .await
                                    {
                                        Ok(changes) => {
                                            tracing::info!(%match_id, ?changes, "rating applied");
                                            return;
                                        }
                                        Err(err) => {
                                            tracing::error!(%err, attempt, "rating apply failed");
                                            if attempt == 4 {
                                                log_state.log_server_error(
                                                    "rating_apply",
                                                    &format!("rating apply failed after retries: {err}"),
                                                );
                                            }
                                            tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
                                        }
                                    }
                                }
                            });
                        }
                        // ماموریت روزانه: record mission progress
                        // server-side from the finished match.
                        if let (Some(winner_team), Some(missions)) =
                            (record.winner_team, state.missions_repo())
                        {
                            let (match_id, game, players) =
                                (record.id, record.game.clone(), record.players.clone());
                            let day = tehran_day_key(record.finished_at);
                            tokio::spawn(async move {
                                for attempt in 0..5 {
                                    match missions
                                        .record_match_missions(
                                            match_id, &game, &players, winner_team, &day,
                                        )
                                        .await
                                    {
                                        Ok(()) => return,
                                        Err(err) => {
                                            tracing::error!(%err, attempt, "mission record failed");
                                            tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
                                        }
                                    }
                                }
                            });
                        }
                        // Fixed system-funded win prize (owner
                        // 2026-12-15): each human winner gets
                        // exactly the tier prize (2x entry) from the
                        // system, independent of entry fees or
                        // human/bot count. Bots get nothing.
                        // Prize from what was actually collected:
                        // the room itself may already have been
                        // reset by a code re-join after the final
                        // state, so its rules are not reliable here.
                        let stake_prize = {
                            let mut reg = state.registry.lock().expect("registry lock");
                            let paid = reg.entry_paid.remove(&room_id);
                            match paid {
                                Some((humans, entry)) if !humans.is_empty() => entry * 2,
                                _ => reg
                                    .rooms
                                    .get(&room_id)
                                    .map(|r| r.rules.stake_prize())
                                    .unwrap_or(100),
                            }
                        };
                        let mut payout_users: Vec<Uuid> = Vec::new();
                        if let Some(winner_team) = record.winner_team {
                            for (user_id, amount) in
                                system_win_payouts(&record.players, winner_team, stake_prize)
                            {
                                payout_users.push(user_id);
                                let reference =
                                    format!("match_win_system:{}", record.id);
                                // Idempotent reference: safe to
                                // retry until the primary accepts.
                                let wallets = state.wallets.clone();
                                let state = state.clone();
                                tokio::spawn(async move {
                                    for attempt in 0..5 {
                                        match wallets.credit(user_id, amount, "match_win_system", Some(&reference)).await {
                                            Ok(_) => {
                                                // Server is the شاهی
                                                // source: push the new
                                                // balance, the client
                                                // must not add locally.
                                                state.sync_wallet(user_id).await;
                                                return;
                                            }
                                            Err(err) => {
                                                tracing::error!(%err, attempt, "system win payout failed");
                                                if attempt == 4 {
                                                    state.log_server_error(
                                                        "win_payout",
                                                        &format!("system win payout failed after retries: {err}"),
                                                    );
                                                }
                                                tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
                                            }
                                        }
                                    }
                                });
                            }
                        }
                        let freed = {
                            let mut reg = state.registry.lock().expect("registry lock");
                            let mut freed = Vec::new();
                            if let Some(room) = reg.rooms.get_mut(&room_id) {
                                room.status = RoomStatus::Finished;
                                room.table_tx = None;
                                for occupant in room.seats.iter() {
                                    if let Occupant::Human { user_id, .. } = occupant {
                                        freed.push(*user_id);
                                    }
                                }
                            }
                            for user_id in &freed {
                                reg.user_seat.remove(user_id);
                            }
                            freed
                        };
                        for user_id in freed {
                            let _ = state.presence.clear_presence(user_id).await;
                            // Losers/spectators sync now; winners
                            // sync after their credit lands above.
                            if !payout_users.contains(&user_id) {
                                state.spawn_sync_wallet(user_id);
                            }
                        }
                        tracing::info!(%room_id, game = %record.game, "match finished");
                    }
                    ActorEvent::PlayerRemoved {
                        room_id,
                        seat,
                        user_id,
                        persona_idx,
                    } => {
                        // Thrown out completely (90s away or
                        // third 15s light, owner 2026-12-27):
                        // mark departed so they can never
                        // re-enter this match, seat the same
                        // persona the actor seated, free their
                        // seat mapping, and drop them from
                        // entry-paid tracking — no refund, no
                        // prize/rating, same as voluntary
                        // leaving. The match continues.
                        {
                            let mut reg = state.registry.lock().expect("registry lock");
                            if let Some(room) = reg.rooms.get_mut(&room_id) {
                                if !room.departed.contains(&user_id) {
                                    room.departed.push(user_id);
                                }
                                if let Some(slot) =
                                    room.seats.get_mut(seat as usize)
                                {
                                    // Never clobber a different
                                    // human who already replaced
                                    // a bot seat while this event
                                    // was queued.
                                    let clobber = match slot {
                                        Occupant::Human {
                                            user_id: seated, ..
                                        } => *seated == user_id,
                                        Occupant::Bot(_) => true,
                                        Occupant::Empty => true,
                                    };
                                    if clobber {
                                        *slot = Occupant::Bot(persona_idx);
                                    }
                                }
                            }
                            if reg
                                .user_seat
                                .get(&user_id)
                                .is_some_and(|(rid, _)| *rid == room_id)
                            {
                                reg.user_seat.remove(&user_id);
                            }
                            if let Some((paid, _)) =
                                reg.entry_paid.get_mut(&room_id)
                            {
                                paid.retain(|u| *u != user_id);
                            }
                        }
                        let _ = state.presence.clear_presence(user_id).await;
                        tracing::info!(%room_id, %user_id, seat, "player removed from room");
                    }
                }
            }
        });
        // Seeded persona tables (owner 2026-12-16). Personas
        // never speak or invite on their own in the public lobby
        // (owner 2026-12-19); they only answer a real user's
        // message, one or two at a time. They are never added to
        // the online registry, so the online count stays the real
        // human count.
        {
            let weak = Arc::downgrade(&state);
            tokio::spawn(async move {
                let mut wait = 20u64;
                loop {
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    let Some(state) = weak.upgrade() else { break };
                    wait = state.persona_lobby_tick().await;
                }
            });
        }
        // Hourly log retention/cap prune (insert/read also prune;
        // this covers a quiet server with no new rows).
        {
            let weak = Arc::downgrade(&state);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    let Some(state) = weak.upgrade() else { break };
                    let _ = state.log_repo().prune_logs().await;
                }
            });
        }
        state
    }

    /// Records + broadcasts one shared-chat message. Dedup by
    /// UUID: a relayed copy of a known message is dropped.
    /// Returns the local wire id (0 when duplicate). Persona
    /// lines stay local-only and do not use this path.
    pub async fn record_chat_message(&self, msg: &ChatSyncMessage, origin_local: bool) -> u64 {
        if let Some(store) = self.sync_repo() {
            let _ = store.record_chat_message(msg).await;
            if origin_local && self.chat_remote().is_some() {
                // Iran-primary: queue for the peer; the relay
                // task / immediate push below delivers it, and
                // a peer outage simply leaves it queued.
                let _ = store
                    .outbox_push(
                        "chat",
                        &format!("chat:{}", msg.uuid),
                        serde_json::json!(msg),
                    )
                    .await;
            }
        }
        let (id, targets) = {
            let mut reg = self.registry.lock().expect("registry lock");
            if !reg.lobby_chat_uuids.insert(msg.uuid) {
                return 0;
            }
            if reg.lobby_chat_uuids.len() > 2000 {
                reg.lobby_chat_uuids.clear();
                reg.lobby_chat_uuids.insert(msg.uuid);
            }
            reg.lobby_next_id += 1;
            let id = reg.lobby_next_id;
            Self::push_lobby_history(
                &mut reg,
                LobbyHistoryItem::Chat {
                    id,
                    uuid: Some(msg.uuid),
                    user_id: msg.user_id,
                    display_name: msg.display_name.clone(),
                    text: msg.text.clone(),
                },
            );
            let targets = reg
                .lobby_members
                .iter()
                .filter(|member| {
                    !reg.lobby_muted
                        .get(member)
                        .map(|m| m.contains(&msg.user_id))
                        .unwrap_or(false)
                })
                .filter_map(|member| reg.online.get(member).map(|(_, tx)| tx.clone()))
                .collect::<Vec<_>>();
            (id, targets)
        };
        let wire = ServerMsg::LobbyChat {
            id,
            user_id: msg.user_id,
            display_name: msg.display_name.clone(),
            text: msg.text.clone(),
        }
        .to_wire();
        for tx in targets {
            let _ = tx.try_send(wire.clone());
        }
        if origin_local {
            if let Some(remote) = self.chat_remote() {
                let msg = msg.clone();
                let store = self.sync_repo();
                tokio::spawn(async move {
                    if remote.chat_push(std::slice::from_ref(&msg)).await.is_ok() {
                        if let Some(store) = store {
                            let _ = store.outbox_remove(&format!("chat:{}", msg.uuid)).await;
                        }
                    }
                });
            }
        }
        id
    }

    /// Iran-initiated chat relay round: push queued/local
    /// messages to the peer, pull peer-origin messages and
    /// broadcast the new ones here. Dedup by UUID both sides,
    /// so active-active chat never shows a message twice.
    pub async fn sync_chat_once(&self) {
        let (Some(remote), Some(store)) = (self.chat_remote(), self.sync_repo()) else {
            return;
        };
        if let Ok(local) = store.list_chat_messages(200).await {
            if !local.is_empty() {
                if let Ok(acked) = remote.chat_push(&local).await {
                    for uuid in acked {
                        let _ = store.outbox_remove(&format!("chat:{uuid}")).await;
                    }
                }
            }
        }
        if let Ok(messages) = remote.chat_pull(200).await {
            for msg in &messages {
                self.record_chat_message(msg, false).await;
            }
        }
    }

    /// Posts one persona line to the public lobby.
    fn post_persona_chat(&self, idx: usize, text: &str) {
        if !self.config.public_chat_enabled {
            return;
        }
        let Some(text) = crate::chat::sanitize_chat(text) else {
            return;
        };
        let persona = crate::personas::persona(idx);
        let user_id = crate::personas::persona_user_id(idx);
        let (id, targets) = {
            let mut reg = self.registry.lock().expect("registry lock");
            if reg.lobby_members.is_empty() {
                return;
            }
            reg.lobby_next_id += 1;
            let id = reg.lobby_next_id;
            Self::push_lobby_history(
                &mut reg,
                LobbyHistoryItem::Chat {
                    id,
                    uuid: None,
                    user_id,
                    display_name: persona.username.to_string(),
                    text: text.clone(),
                },
            );
            let targets = reg
                .lobby_members
                .iter()
                .filter(|id| {
                    !reg.lobby_muted
                        .get(id)
                        .map(|m| m.contains(&user_id))
                        .unwrap_or(false)
                })
                .filter_map(|id| reg.online.get(id).map(|(_, tx)| tx.clone()))
                .collect::<Vec<_>>();
            (id, targets)
        };
        let wire = ServerMsg::LobbyChat {
            id,
            user_id,
            display_name: persona.username.to_string(),
            text,
        }
        .to_wire();
        for tx in targets {
            let _ = tx.try_send(wire.clone());
        }
    }

    /// One seeded-table beat; returns seconds until the next.
    /// No autonomous persona chat and no persona invites are
    /// posted here (owner 2026-12-19: «ربات‌ها خودشان پیام ندهند»
    /// and «ربات‌ها الکی هم دعوت نفرستند»); persona replies are
    /// sent only from `lobby_chat`, answering a real user.
    async fn persona_lobby_tick(self: &Arc<Self>) -> u64 {
        self.ensure_seeded_rooms();
        let tick = {
            let mut reg = self.registry.lock().expect("registry lock");
            reg.persona_tick += 1;
            reg.persona_tick
        };
        // Bot-vs-bot (owner 2026-12-16): seeded tables play
        // among themselves so games in progress look alive.
        // Light and bounded: at most the 3 seeded tables, no
        // شاهی/rating moves (no human seats), and a joining
        // human replaces a persona mid-game. Nothing about
        // these tables is advertised in the public lobby.
        let to_start: Vec<Uuid> = {
            let reg = self.registry.lock().expect("registry lock");
            reg.rooms
                .iter()
                .filter(|(_, r)| {
                    r.seeded
                        && r.status == RoomStatus::Waiting
                        && !r.seats
                            .iter()
                            .any(|o| matches!(o, Occupant::Human { .. }))
                })
                .map(|(id, _)| *id)
                .collect()
        };
        for room_id in to_start {
            self.begin_match(room_id).await;
        }
        18 + (tick.wrapping_mul(7) % 17)
    }

    /// Keeps one half-filled persona room per game waiting in
    /// the lobby (2-3 personas seated, seats open for humans).
    fn ensure_seeded_rooms(&self) {
        let specs = [
            (GameKind::Hokm, 2usize, 3i64),
            (GameKind::Shelem, 3usize, 5i64),
            (GameKind::Haft, 2usize, 4i64),
        ];
        let mut reg = self.registry.lock().expect("registry lock");
        // Drop finished seeded rooms so a fresh table replaces it.
        let finished: Vec<Uuid> = reg
            .rooms
            .iter()
            .filter(|(_, r)| r.seeded && r.status == RoomStatus::Finished)
            .map(|(id, _)| *id)
            .collect();
        for room_id in finished {
            if let Some(room) = reg.rooms.remove(&room_id) {
                if let Some(code) = room.code {
                    reg.code_to_room.remove(&code);
                }
            }
        }
        for (game, persona_count, level) in specs {
            let exists = reg
                .rooms
                .values()
                .any(|r| r.seeded && r.rules.game() == game && r.status != RoomStatus::Finished);
            if exists {
                continue;
            }
            // Seeded tables are online tables: short targets
            // (Hokm 3, not the offline default 7 — owner
            // 2026-12-18).
            let rules = RoomRules::online_default(game);
            let seed = reg.persona_tick.wrapping_mul(0x9e3779b97f4a7c15)
                ^ (game as u64 + 1).wrapping_mul(0x2545f4914f6cdd1d)
                ^ reg.rooms.len() as u64;
            let personas = crate::personas::pick_personas(seed, persona_count, level);
            let mut seats = [
                Occupant::Empty,
                Occupant::Empty,
                Occupant::Empty,
                Occupant::Empty,
            ];
            // Personas sit spread out (partner + opponents), the
            // open seats are where humans land.
            let positions: &[usize] = if persona_count >= 3 {
                &[0, 1, 2]
            } else {
                &[1, 2]
            };
            for (pos, idx) in positions.iter().zip(personas.iter()) {
                seats[*pos] = Occupant::Bot(*idx);
            }
            let code = generate_room_code(&reg);
            let room_id = Uuid::new_v4();
            let host = crate::personas::persona_user_id(personas[0]);
            reg.code_to_room.insert(code.clone(), room_id);
            reg.rooms.insert(
                room_id,
                Room {
                    code: Some(code),
                    rules,
                    table_theme: None,
                    settings: RoomSettings {
                        bot_fill: true,
                        bot_fill_timeout_ms: 8_000,
                        turn_timeout_ms: self
                            .config
                            .default_turn_timeout
                            .as_millis() as u64,
                    },
                    host,
                    seeded: true,
                    level_hint: level,
                    status: RoomStatus::Waiting,
                    seats,
                    table_tx: None,
                    departed: Vec::new(),
                },
            );
        }
    }

    fn settings_from(
        &self,
        bot_fill: Option<bool>,
        bot_fill_timeout_ms: Option<u64>,
        turn_timeout_ms: Option<u64>,
    ) -> Result<RoomSettings, ProtocolError> {
        let settings = RoomSettings {
            bot_fill: bot_fill.unwrap_or(true),
            // Online bots fill empty seats quickly when no real
            // player is waiting: cap the wait at 8s even for older
            // app builds that ask for 15s. Bots have no account and
            // never take Shahi (entry/prize logic is human-only).
            bot_fill_timeout_ms: bot_fill_timeout_ms.unwrap_or(8_000).min(8_000),
            // Online turn clock is standard for everyone; a
            // modified client must not impose 50ms/300s on
            // quick-match strangers (audit 2026-12-19).
            turn_timeout_ms: {
                let _ = turn_timeout_ms;
                self.config.default_turn_timeout.as_millis() as u64
            },
        };
        settings.validate()?;
        Ok(settings)
    }
}

/// Builds the Axum router.
pub fn build_app(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/leaderboard", get(leaderboard))
        .route("/news", get(public_news))
        .route("/auth/guest", post(guest_login))
        .route("/auth/google", post(google_login))
        .route("/auth/email/request", post(email_request))
        .route("/auth/email/verify", post(email_verify))
        .route("/auth/username", post(set_username))
        .route("/auth/avatar", post(set_avatar))
        .route("/auth/username/check", get(check_username))
        .route("/wallet", get(wallet_balance))
        .route("/wallet/daily-reward", post(daily_reward))
        .route("/wallet/referral", get(referral_info).post(referral_claim))
        .route("/wallet/rewarded-ad", post(rewarded_ad))
        .route("/missions", get(missions_list))
        .route("/missions/claim", post(missions_claim))
        .route("/wheel", get(wheel_state))
        .route("/wheel/spin", post(wheel_spin))
        .route("/wallet/shop/purchase", post(shop_purchase))
        .route("/wallet/shop/inventory", get(shop_inventory))
        .route("/ws", get(ws_upgrade))
        // Bug/crash log ingest (owner 2026-12-21): no login, so a
        // crash before sign-in still arrives; hard caps + hashed-IP
        // rate limit + server-side sanitize instead.
        .route(
            "/client-logs",
            post(client_logs_ingest).layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
        // Admin panel (owner 2026-12-18): page + JSON API, guarded
        // by ADMIN_TOKEN; 404 when the token or store is absent.
        .route("/admin", get(admin_page))
        .route("/admin/api/stats", get(admin_stats))
        .route("/admin/api/users", get(admin_users))
        .route("/admin/api/users/{id}/shahi", post(admin_shahi))
        .route("/admin/api/users/{id}/ban", post(admin_ban))
        .route("/admin/api/news", get(admin_news_list).post(admin_news_create))
        .route("/admin/api/news/{id}", delete(admin_news_delete))
        .route("/admin/api/trends", get(admin_trends))
        .route("/admin/api/users/{id}", get(admin_user_detail))
        .route("/admin/api/reports", get(admin_reports))
        .route("/admin/api/reports/{id}", post(admin_report_status))
        .route("/admin/api/audit", get(admin_audit))
        .route("/admin/api/live", get(admin_live))
        .route("/admin/api/bulk-shahi", post(admin_bulk_shahi))
        .route("/admin/api/export/users.csv", get(admin_export_users))
        .route("/admin/api/shop", get(admin_shop))
        .route("/admin/api/shop/items/{item_id}/price", post(admin_shop_price))
        .route("/admin/api/shop/items/{item_id}/active", post(admin_shop_active))
        .route("/admin/api/shop/grant", post(admin_shop_grant))
        .route("/admin/api/shop/refund/{ledger_id}", post(admin_shop_refund))
        .route("/wallet/shop/catalog", get(shop_catalog))
        .route("/admin/api/logs", get(admin_logs))
        // Two-server account sync (docs/two-server-sync.md): the
        // secondary server forwards account data here. Every
        // handler requires the shared SYNC_SECRET; when it is not
        // configured the whole surface answers 404.
        .route("/internal/users/create", post(internal_create_user))
        .route("/internal/users/google", post(internal_google_user))
        .route("/internal/users/device", post(internal_device_user))
        .route("/internal/users/email", post(internal_email_user))
        .route("/internal/users/username", post(internal_set_username))
        .route("/internal/users/avatar", post(internal_set_avatar))
        .route("/internal/users/username-taken", get(internal_username_taken))
        .route("/internal/users/by-google", get(internal_find_google_user))
        .route("/internal/users/by-email", get(internal_find_email_user))
        .route("/internal/users/by-device", get(internal_find_device_user))
        .route("/internal/users/by-username", get(internal_find_username_user))
        .route("/internal/users/update-identity", post(internal_update_identity))
        .route("/internal/rating/merge", post(internal_rating_merge))
        .route("/internal/bot-profile/{id}", get(internal_bot_profile))
        .route("/internal/bot-learning/apply", post(internal_bot_learning_apply))
        .route("/internal/missions/record", post(internal_missions_record))
        .route("/internal/missions/counters", post(internal_missions_counters))
        .route("/internal/wheel/spins", post(internal_wheel_spins))
        .route("/internal/wheel/record", post(internal_wheel_record))
        .route("/internal/users/{id}", get(internal_get_user))
        .route("/internal/wallet/credit", post(internal_wallet_credit))
        .route("/internal/wallet/debit", post(internal_wallet_debit))
        .route("/internal/wallet/grant-item", post(internal_grant_item))
        .route("/internal/wallet/grant-temp-item", post(internal_grant_temp_item))
        .route("/internal/wallet/entry-ticket/grant", post(internal_entry_ticket_grant))
        .route("/internal/wallet/entry-ticket/count", post(internal_entry_ticket_count))
        .route("/internal/wallet/entry-ticket/consume", post(internal_entry_ticket_consume))
        .route("/internal/wallet/entry-ticket/release", post(internal_entry_ticket_release))
        .route("/internal/rating/add-xp", post(internal_rating_add_xp))
        .route("/internal/wallet/purchase-item", post(internal_purchase_item))
        .route("/internal/wallet/{id}/balance", get(internal_wallet_balance))
        .route("/internal/wallet/{id}/ledger", get(internal_wallet_ledger))
        .route("/internal/wallet/{id}/inventory", get(internal_wallet_inventory))
        .route("/internal/wallet/{id}/permanent-inventory", get(internal_wallet_permanent_inventory))
        .route("/internal/rating/apply", post(internal_rating_apply))
        .route("/internal/rating/leaderboard", get(internal_rating_leaderboard))
        .route("/internal/rating/{id}", get(internal_rating))
        .route("/internal/admin/call", post(internal_admin_call))
        // Phase 2+3 redundancy: outage account import, outbox
        // push, snapshot pull, shared public chat relay.
        .route("/internal/users/import", post(internal_import_user))
        .route("/internal/sync/push", post(internal_sync_push))
        .route("/internal/sync/snapshot", get(internal_sync_snapshot))
        .route(
            "/internal/chat/messages",
            post(internal_chat_push).get(internal_chat_pull),
        )
        // Secondary forwards its bug/crash log batches here so all
        // rows land on the primary (foreign) server.
        .route(
            "/internal/client-logs",
            post(internal_client_logs).layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
        .with_state(state)
}


// ---- Admin panel (owner 2026-12-18) ----
/// The owner types the token by hand in two places (hosting console
/// env var, then the panel login), often on a phone keyboard. Make
/// the comparison forgiving of the differences that typing creates:
/// surrounding whitespace, zero-width characters, and Persian/Arabic
/// digits vs ASCII digits. The panel page percent-encodes the token
/// so a non-ASCII (e.g. Persian) token survives the HTTP header.
fn normalize_admin_token(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter_map(|c| match c {
            '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' => None,
            '۰'..='۹' => char::from_digit(c as u32 - '۰' as u32, 10),
            '٠'..='٩' => char::from_digit(c as u32 - '٠' as u32, 10),
            _ => Some(c),
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn token_matches(given: &str, expected: &str) -> bool {
    let expected = normalize_admin_token(expected);
    !expected.is_empty()
        && given.len() == expected.len()
        && given.bytes().zip(expected.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
}

fn given_admin_token(headers: &HeaderMap) -> String {
    let given_raw = headers.get("x-admin-token").and_then(|v| v.to_str().ok()).unwrap_or("");
    normalize_admin_token(&percent_decode(given_raw))
}

fn admin_authorized(state: &AppState, headers: &HeaderMap)
    -> Result<Arc<dyn AdminRepository>, Response> {
    let (Some(token), Some(repo)) = (state.config.admin_token.as_deref(), state.admin_repo())
    else {
        return Err((StatusCode::NOT_FOUND, "not found").into_response());
    };
    let given = given_admin_token(headers);
    if token_matches(&given, token) {
        Ok(repo)
    } else {
        Err((StatusCode::UNAUTHORIZED, "unauthorized").into_response())
    }
}

/// Guard for GET /admin/api/logs only. Accepts the full ADMIN_TOKEN
/// (when the admin store is present, as before) OR the read-only
/// LOG_READ_TOKEN, which grants no other admin access. 404 when
/// neither token is configured (or the admin store is absent and
/// no LOG_READ_TOKEN is set); 401 on a wrong token.
fn logs_authorized(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let admin_ok = state.config.admin_token.is_some() && state.admin_repo().is_some();
    let log_ok = state.config.log_read_token.is_some();
    if !admin_ok && !log_ok {
        return Err((StatusCode::NOT_FOUND, "not found").into_response());
    }
    let given = given_admin_token(headers);
    let ok = (admin_ok
        && state.config.admin_token.as_deref().is_some_and(|t| token_matches(&given, t)))
        || (log_ok
            && state.config.log_read_token.as_deref().is_some_and(|t| token_matches(&given, t)));
    if ok {
        Ok(())
    } else {
        Err((StatusCode::UNAUTHORIZED, "unauthorized").into_response())
    }
}


// ---- Admin shop section (owner 2026-12-28) ----
async fn admin_shop(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    match repo.admin_shop().await {
        Ok(shop) => Json(serde_json::to_value(shop).unwrap_or_default()).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "shop failed").into_response(),
    }
}
#[derive(Deserialize)]
struct AdminShopPriceReq { price: i64 }
async fn admin_shop_price(State(state): State<Arc<AppState>>, headers: HeaderMap,
    Path(item_id): Path<String>, Json(req): Json<AdminShopPriceReq>) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    if !(0..=1_000_000).contains(&req.price) {
        return (StatusCode::BAD_REQUEST, "bad price").into_response();
    }
    match repo.admin_shop_set_price(&item_id, req.price).await {
        Ok(true) => {
            let _ = repo.admin_audit_add("shop_price",
                &format!("item={item_id} price={}", req.price)).await;
            Json(serde_json::json!({ "ok": true })).into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, "unknown item").into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "shop failed").into_response(),
    }
}
#[derive(Deserialize)]
struct AdminShopActiveReq { active: bool }
async fn admin_shop_active(State(state): State<Arc<AppState>>, headers: HeaderMap,
    Path(item_id): Path<String>, Json(req): Json<AdminShopActiveReq>) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    match repo.admin_shop_set_active(&item_id, req.active).await {
        Ok(true) => {
            let _ = repo.admin_audit_add("shop_active",
                &format!("item={item_id} active={}", req.active)).await;
            Json(serde_json::json!({ "ok": true })).into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, "unknown item").into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "shop failed").into_response(),
    }
}
#[derive(Deserialize)]
struct AdminShopGrantReq { user_id: Uuid, item_id: String, reason: Option<String> }
async fn admin_shop_grant(State(state): State<Arc<AppState>>, headers: HeaderMap,
    Json(req): Json<AdminShopGrantReq>) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    match repo.admin_shop_grant(req.user_id, &req.item_id).await {
        Ok(granted) => {
            let _ = repo.admin_audit_add("shop_grant", &format!(
                "user={} item={} granted={granted} reason={}",
                req.user_id, req.item_id, req.reason.as_deref().unwrap_or(""))).await;
            Json(serde_json::json!({ "granted": granted })).into_response()
        }
        Err(err) => (StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err.0 }))).into_response(),
    }
}
#[derive(Deserialize)]
struct AdminShopRefundReq { reason: Option<String> }
async fn admin_shop_refund(State(state): State<Arc<AppState>>, headers: HeaderMap,
    Path(ledger_id): Path<Uuid>, Json(req): Json<AdminShopRefundReq>) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    match repo.admin_shop_refund(ledger_id).await {
        Ok((user_id, item_id, amount)) => {
            let _ = repo.admin_audit_add("shop_refund", &format!(
                "ledger={ledger_id} user={user_id} item={item_id} amount={amount} reason={}",
                req.reason.as_deref().unwrap_or(""))).await;
            state.spawn_sync_wallet(user_id);
            Json(serde_json::json!({
                "user_id": user_id, "item_id": item_id, "amount_shahi": amount,
            })).into_response()
        }
        Err(err) => (StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err.0 }))).into_response(),
    }
}
/// Public catalog: server prices/active flags (app may read these;
/// شاهی purchase always re-validates server-side).
async fn shop_catalog(State(state): State<Arc<AppState>>) -> Response {
    match state.wallets.catalog().await {
        Ok(items) => Json(serde_json::json!({ "items": items })).into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "wallet unavailable").into_response(),
    }
}
#[derive(Deserialize)]
struct InternalAdminCallReq { method: String, args: serde_json::Value }
/// Legacy secondary admin forwarding (old Iran binary during
/// transition; Iran-primary admin acts locally and syncs via
/// outbox). SYNC_SECRET guarded, served by Altare.
async fn internal_admin_call(State(state): State<Arc<AppState>>, headers: HeaderMap,
    Json(req): Json<InternalAdminCallReq>) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    let Some(repo) = state.admin_repo() else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let a = &req.args;
    let s = |k: &str| a.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let i = |k: &str| a.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
    let u = |k: &str| s(k).parse::<Uuid>().unwrap_or_default();
    let result: Result<serde_json::Value, crate::repo::RepoError> = match req.method.as_str() {
        "stats" => repo.admin_stats(i("now")).await.map(|v| serde_json::to_value(v).unwrap_or_default()),
        "users" => repo.admin_list_users(&s("q"), i("limit"), i("offset"), &s("sort"), &s("filter"))
            .await.map(|v| serde_json::to_value(v).unwrap_or_default()),
        "trends" => repo.admin_trends(i("now"), i("days")).await
            .map(|v| serde_json::to_value(v).unwrap_or_default()),
        "user_detail" => repo.admin_user_detail(u("id")).await
            .map(|v| serde_json::to_value(v).unwrap_or_default()),
        "reports" => repo.admin_reports(i("limit")).await
            .map(|v| serde_json::to_value(v).unwrap_or_default()),
        "report_status" => repo.admin_set_report_status(u("id"), &s("status")).await
            .map(|v| serde_json::json!(v)),
        "audit_list" => repo.admin_audit_list(i("limit")).await
            .map(|v| serde_json::to_value(v).unwrap_or_default()),
        "audit_add" => repo.admin_audit_add(&s("action"), &s("detail")).await
            .map(|_| serde_json::json!(null)),
        "set_banned" => repo.admin_set_banned(u("id"),
            a.get("banned").and_then(|v| v.as_bool()).unwrap_or(false),
            a.get("reason").and_then(|v| v.as_str()),
            a.get("until").and_then(|v| v.as_i64())).await
            .map(|v| serde_json::json!(v)),
        "is_banned" => repo.admin_is_banned(u("id")).await.map(|v| serde_json::json!(v)),
        "touch" => repo.admin_touch_last_seen(u("id"), i("now")).await
            .map(|_| serde_json::json!(null)),
        "list_news" => repo.list_news(i("limit")).await
            .map(|v| serde_json::to_value(v).unwrap_or_default()),
        "admin_list_news" => repo.admin_list_news(i("limit")).await
            .map(|v| serde_json::to_value(v).unwrap_or_default()),
        "create_news" => repo.create_news(&s("title"), &s("body"),
            a.get("publish_at").and_then(|v| v.as_i64()),
            a.get("expires_at").and_then(|v| v.as_i64())).await
            .map(|v| serde_json::to_value(v).unwrap_or_default()),
        "delete_news" => repo.delete_news(u("id")).await.map(|v| serde_json::json!(v)),
        "list_user_news" => repo.list_user_news(u("user_id"), i("limit")).await
            .map(|v| serde_json::to_value(v).unwrap_or_default()),
        "shop" => repo.admin_shop().await.map(|v| serde_json::to_value(v).unwrap_or_default()),
        "shop_set_price" => repo.admin_shop_set_price(&s("item_id"), i("price")).await
            .map(|v| serde_json::json!(v)),
        "shop_set_active" => repo.admin_shop_set_active(&s("item_id"),
            a.get("active").and_then(|v| v.as_bool()).unwrap_or(false)).await
            .map(|v| serde_json::json!(v)),
        "shop_grant" => repo.admin_shop_grant(u("user_id"), &s("item_id")).await
            .map(|v| serde_json::json!(v)),
        "shop_refund" => repo.admin_shop_refund(u("ledger_id")).await
            .map(|(user_id, item_id, amount)| serde_json::json!([user_id, item_id, amount])),
        "catalog" => state.wallets.catalog().await
            .map(|v| serde_json::to_value(v).unwrap_or_default()),
        "catalog_item" => state.wallets.catalog_item(&s("item_id")).await
            .map(|v| serde_json::to_value(v).unwrap_or_default()),
        _ => return (StatusCode::BAD_REQUEST, "unknown method").into_response(),
    };
    internal_result(result)
}


// ---- Phase 2+3 redundancy endpoints (primary side) ----

#[derive(Deserialize)]
struct InternalImportUserReq {
    user: crate::repo::UserRecord,
}

/// POST /internal/users/import — an account created on the
/// secondary during an outage lands here with the same UUID;
/// a username conflict resolves with a numeric suffix and the
/// resolved record is returned for the secondary to adopt.
async fn internal_import_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalImportUserReq>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    let Some(store) = state.sync_repo() else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    internal_result(store.import_user(&req.user).await)
}

#[derive(Deserialize)]
struct InternalSyncPushReq {
    entries: Vec<crate::sync_store::OutboxEntry>,
}

/// POST /internal/sync/push — apply queued outage writes from
/// the secondary. Every kind is idempotent on its dedup key;
/// acked keys are removed from the secondary outbox, failures
/// stay queued and are reported (never silently dropped).
async fn internal_sync_push(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalSyncPushReq>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    let Some(store) = state.sync_repo() else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let mut result = crate::sync::SyncPushResult::default();
    for entry in &req.entries {
        match apply_sync_entry(&state, &store, entry).await {
            Ok(Some(user)) => {
                result.acked.push(entry.dedup_key.clone());
                result.users.push(user);
            }
            Ok(None) => result.acked.push(entry.dedup_key.clone()),
            Err(err) => result
                .errors
                .push(format!("{}: {}", entry.dedup_key, err.0)),
        }
    }
    Json(serde_json::to_value(result).unwrap_or_default()).into_response()
}

async fn apply_sync_entry(
    state: &Arc<AppState>,
    store: &Arc<dyn SyncRepository>,
    entry: &crate::sync_store::OutboxEntry,
) -> Result<Option<crate::repo::UserRecord>, crate::repo::RepoError> {
    let a = &entry.payload;
    let s = |k: &str| a.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let i = |k: &str| a.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
    let u = |k: &str| s(k).parse::<Uuid>().unwrap_or_default();
    fn parse<T: serde::de::DeserializeOwned>(
        v: &serde_json::Value,
    ) -> Result<T, crate::repo::RepoError> {
        serde_json::from_value(v.clone())
            .map_err(|e| crate::repo::RepoError(format!("bad sync payload: {e}")))
    }
    match entry.kind.as_str() {
        "user_import" => {
            let user: crate::repo::UserRecord = parse(&a["user"])?;
            Ok(Some(store.import_user(&user).await?))
        }
        "ledger" => {
            let ledger_entry: crate::repo::LedgerEntry = parse(&a["entry"])?;
            // A purchase/refund must never also land as a raw
            // delta (double charge): those push as their own
            // kinds; a stray ledger row of those reasons is a
            // no-op ack.
            if ledger_entry.reason == "shop_purchase" || ledger_entry.reason == "shop_refund" {
                return Ok(None);
            }
            store.import_ledger_entry(&ledger_entry).await?;
            Ok(None)
        }
        "purchase" => {
            let (user_id, item_id, price) = (u("user_id"), s("item_id"), i("price_shahi"));
            let (_balance, already_owned) =
                state.wallets.purchase_item(user_id, &item_id, price).await?;
            if already_owned {
                // Owned here (grant/purchase) but the outage
                // charge has no ledger row yet: record exactly
                // that charge once, by reason+reference.
                let ledger = state.wallets.ledger(user_id).await.unwrap_or_default();
                if !ledger.iter().any(|e| {
                    e.reason == "shop_purchase" && e.reference.as_deref() == Some(item_id.as_str())
                }) {
                    state
                        .wallets
                        .debit(user_id, price, "shop_purchase", Some(&item_id))
                        .await?;
                }
            }
            Ok(None)
        }
        "shop_refund" => {
            let ledger_id = u("ledger_id");
            match state.admin_repo() {
                Some(admin) => match admin.admin_shop_refund(ledger_id).await {
                    Ok(_) => Ok(None),
                    Err(err) if err.0.contains("already refunded") => Ok(None),
                    Err(err) if err.0.contains("unknown purchase") => {
                        // Outage purchase: its primary ledger id
                        // differs. Credit the refund once by the
                        // outage ledger reference + remove item.
                        let user_id = u("user_id");
                        let amount = i("amount_shahi");
                        let reference = s("ledger_id");
                        if amount > 0 {
                            state.wallets.credit(
                                user_id, amount, "shop_refund", Some(&reference),
                            ).await?;
                        }
                        let item_id = s("item_id");
                        if !item_id.is_empty() {
                            if let Ok(items) = state.wallets.permanent_inventory(user_id).await {
                                let kept: Vec<String> =
                                    items.into_iter().filter(|x| x != &item_id).collect();
                                let _ = store.set_inventory(user_id, &kept).await;
                            }
                        }
                        Ok(None)
                    }
                    Err(err) => Err(err),
                },
                None => Err(crate::repo::RepoError("admin store unavailable".into())),
            }
        }
        "grant_item" => {
            state.wallets.grant_item(u("user_id"), &s("item_id")).await?;
            Ok(None)
        }
        "grant_temp" => {
            let row: crate::sync_store::TempGrantRow = parse(a)?;
            store.import_temp_grant(&row).await?;
            Ok(None)
        }
        "ticket_grant" => {
            state.wallets.grant_entry_ticket(u("user_id"), &s("reference")).await?;
            Ok(None)
        }
        "ticket_consume" => {
            // False = no ticket here yet (grant may arrive in a
            // later entry); keep queued by erroring.
            if state.wallets.consume_entry_ticket(u("user_id"), &s("reference")).await? {
                Ok(None)
            } else {
                Err(crate::repo::RepoError("no entry ticket to consume".into()))
            }
        }
        "ticket_release" => {
            state.wallets.release_entry_ticket(u("user_id"), &s("reference")).await?;
            Ok(None)
        }
        "xp" => {
            state.ratings.add_xp(u("user_id"), i("amount_xp"), &s("reference")).await?;
            Ok(None)
        }
        "rating_match" => {
            state.ratings.apply_match_rating(u("match_id"), &a["players"], i("winner_team") as i16).await?;
            Ok(None)
        }
        "rating_merge" => {
            state.ratings.merge_rating(u("canonical_id"), u("other_id")).await?;
            Ok(None)
        }
        "bot_learning" => {
            state.ratings.apply_bot_learning(
                u("match_id"), &s("game"), &a["players"], i("winner_team") as i16,
                &a["scores"], &a["action_log"],
            ).await?;
            Ok(None)
        }
        "mission_record" => {
            let Some(missions) = state.missions_repo() else {
                return Err(crate::repo::RepoError("missions unavailable".into()));
            };
            missions.record_match_missions(
                u("match_id"), &s("game"), &a["players"], i("winner_team") as i16, &s("day"),
            ).await?;
            Ok(None)
        }
        "wheel_spin" => {
            let Some(missions) = state.missions_repo() else {
                return Err(crate::repo::RepoError("missions unavailable".into()));
            };
            let record: crate::wheel::WheelSpinRecord = parse(a)?;
            missions.record_wheel_spin(&record).await?;
            Ok(None)
        }
        "news_import" => {
            let item: crate::repo::NewsItem = parse(&a["item"])?;
            store.import_news(&item).await?;
            Ok(None)
        }
        "news_delete" => {
            if let Some(admin) = state.admin_repo() {
                let _ = admin.delete_news(u("id")).await;
            }
            Ok(None)
        }
        "catalog_price" => {
            if let Some(admin) = state.admin_repo() {
                admin.admin_shop_set_price(&s("item_id"), i("price")).await?;
            }
            Ok(None)
        }
        "catalog_active" => {
            if let Some(admin) = state.admin_repo() {
                admin.admin_shop_set_active(
                    &s("item_id"),
                    a.get("active").and_then(|v| v.as_bool()).unwrap_or(false),
                ).await?;
            }
            Ok(None)
        }
        "ban" => {
            if let Some(admin) = state.admin_repo() {
                admin.admin_set_banned(
                    u("user_id"),
                    a.get("banned").and_then(|v| v.as_bool()).unwrap_or(false),
                    a.get("reason").and_then(|v| v.as_str()),
                    a.get("until").and_then(|v| v.as_i64()),
                ).await?;
            }
            Ok(None)
        }
        "touch" => {
            if let Some(admin) = state.admin_repo() {
                let _ = admin.admin_touch_last_seen(u("user_id"), i("now")).await;
            }
            Ok(None)
        }
        "report_status" => {
            if let Some(admin) = state.admin_repo() {
                admin.admin_set_report_status(u("id"), &s("status")).await?;
            }
            Ok(None)
        }
        "report_import" => {
            let row: crate::sync_store::ReportRow = parse(a)?;
            store.import_report(&row).await?;
            Ok(None)
        }
        "audit_import" => {
            let item: crate::repo::AdminAudit = parse(a)?;
            store.import_audit(&item).await?;
            Ok(None)
        }
        "chat" => {
            let msg: ChatSyncMessage = parse(a)?;
            state.record_chat_message(&msg, false).await;
            Ok(None)
        }
        other => Err(crate::repo::RepoError(format!("unknown sync kind {other}"))),
    }
}

/// GET /internal/sync/snapshot — full account snapshot the
/// secondary mirrors (users/ledger/rating/shop/news/chat...).
async fn internal_sync_snapshot(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    let Some(store) = state.sync_repo() else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    internal_result(store.sync_snapshot().await)
}

#[derive(Deserialize)]
struct InternalChatPushReq {
    messages: Vec<ChatSyncMessage>,
}

/// POST /internal/chat/messages — secondary pushes public-chat
/// messages; each is stored + broadcast here once (UUID dedup).
async fn internal_chat_push(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalChatPushReq>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    if state.sync_repo().is_none() {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let mut acked = Vec::new();
    for msg in &req.messages {
        if crate::chat::sanitize_chat(&msg.text).is_some() {
            state.record_chat_message(msg, false).await;
            acked.push(msg.uuid);
        }
    }
    Json(serde_json::json!({ "acked": acked })).into_response()
}

#[derive(Deserialize)]
struct InternalChatPullQuery {
    limit: Option<i64>,
}

/// GET /internal/chat/messages — secondary pulls recent public
/// chat (its own pushed messages dedup by UUID on arrival).
async fn internal_chat_pull(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<InternalChatPullQuery>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    let Some(store) = state.sync_repo() else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    internal_result(store.list_chat_messages(q.limit.unwrap_or(200)).await)
}

async fn admin_page(State(state): State<Arc<AppState>>) -> Response {
    if state.config.admin_token.is_none() || state.admin_repo().is_none() {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    axum::response::Html(include_str!("admin.html")).into_response()
}

async fn admin_stats(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    match repo.admin_stats(crate::repo::now_unix()).await {
        Ok(stats) => {
            let online_now = state.registry.lock().expect("registry lock").online.len();
            let mut value = serde_json::to_value(stats).unwrap_or_default();
            value["online_now"] = serde_json::json!(online_now);
            value["server_role"] = serde_json::json!(state.config.server_role());
            Json(value).into_response()
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "stats failed").into_response(),
    }
}

#[derive(Deserialize)]
struct AdminUsersQuery { q: Option<String>, limit: Option<i64>, offset: Option<i64>, sort: Option<String>, filter: Option<String> }

async fn admin_users(State(state): State<Arc<AppState>>, headers: HeaderMap,
    Query(query): Query<AdminUsersQuery>) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    match repo.admin_list_users(query.q.as_deref().unwrap_or(""),
        query.limit.unwrap_or(100), query.offset.unwrap_or(0),
        query.sort.as_deref().unwrap_or("newest"),
        query.filter.as_deref().unwrap_or("all")).await {
        Ok(users) => Json(serde_json::json!({ "users": users })).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "users failed").into_response(),
    }
}

#[derive(Deserialize)]
struct AdminShahiRequest { delta: i64, note: Option<String> }

async fn admin_shahi(State(state): State<Arc<AppState>>, headers: HeaderMap,
    Path(id): Path<Uuid>, Json(req): Json<AdminShahiRequest>) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    if req.delta == 0 || req.delta.abs() > 1_000_000 {
        return (StatusCode::BAD_REQUEST, "bad delta").into_response();
    }
    // Unique per grant: active-active, grants on both servers
    // in the same second must not dedup into one on merge.
    let reference = format!("admin-{}-{}", crate::repo::now_unix(), Uuid::new_v4());
    let result = if req.delta > 0 {
        state.wallets.credit(id, req.delta, "admin_grant", Some(&reference)).await
    } else {
        state.wallets.debit(id, -req.delta, "admin_grant", Some(&reference)).await
    };
    match result {
        Ok(balance) => {
            let _ = repo.admin_audit_add("shahi", &format!(
                "user={id} delta={} note={}", req.delta,
                req.note.as_deref().unwrap_or(""))).await;
            state.spawn_sync_wallet(id);
            Json(serde_json::json!({ "balance_shahi": balance })).into_response()
        }
        Err(_) => (StatusCode::BAD_REQUEST, "wallet failed").into_response(),
    }
}

#[derive(Deserialize)]
struct AdminBanRequest { banned: bool, reason: Option<String>, days: Option<i64> }

async fn admin_ban(State(state): State<Arc<AppState>>, headers: HeaderMap,
    Path(id): Path<Uuid>, Json(req): Json<AdminBanRequest>) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    let until = req.days.filter(|d| *d > 0)
        .map(|d| crate::repo::now_unix() + d.min(3650) * 86_400);
    match repo.admin_set_banned(id, req.banned, req.reason.as_deref(), until).await {
        Ok(true) => {
            let _ = repo.admin_audit_add(if req.banned { "ban" } else { "unban" },
                &format!("user={id} reason={} days={:?}",
                    req.reason.as_deref().unwrap_or(""), req.days)).await;
            Json(serde_json::json!({ "banned": req.banned })).into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, "unknown user").into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "ban failed").into_response(),
    }
}

// ---- Bug/crash logs (owner 2026-12-21) ----

/// Parses a log batch body: `{"logs": [...]}` or a bare array.
fn log_batch_entries(body: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
    if let Some(items) = body.as_array() {
        return Some(items.clone());
    }
    body.get("logs")?.as_array().cloned()
}

/// POST /client-logs — unauthenticated by design (a crash before
/// login must still arrive), bounded instead: body cap on the
/// route, at most MAX_BATCH entries, per-field caps, server-side
/// sanitize, hashed-IP rate limit, no raw IP/personal data stored.
async fn client_logs_ingest(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if !state.log_limiter.check(&hashed_ip_key(&addr.ip().to_string())) {
        return (StatusCode::TOO_MANY_REQUESTS, "rate_limited").into_response();
    }
    let Some(entries) = log_batch_entries(&body) else {
        return (StatusCode::BAD_REQUEST, "expected {\"logs\": [...]}").into_response();
    };
    let now = crate::repo::now_unix();
    let records: Vec<LogRecord> = entries
        .into_iter()
        .take(MAX_BATCH)
        .filter_map(|entry| serde_json::from_value::<IncomingLog>(entry).ok())
        .filter_map(|entry| entry.into_record("client", now))
        .collect();
    if records.is_empty() {
        return (StatusCode::BAD_REQUEST, "no valid log entries").into_response();
    }
    match state.log_repo().insert_logs(records).await {
        Ok(accepted) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": accepted })),
        )
            .into_response(),
        Err(err) => {
            tracing::error!(%err, "client log insert failed");
            (StatusCode::SERVICE_UNAVAILABLE, "log store unavailable").into_response()
        }
    }
}

#[derive(Deserialize)]
struct AdminLogsQuery {
    limit: Option<i64>,
    since: Option<i64>,
    category: Option<String>,
}

/// GET /admin/api/logs?limit=&since=&category= — ADMIN_TOKEN or
/// the read-only LOG_READ_TOKEN (logs_authorized); same 404/401
/// behaviour as the other admin APIs.
async fn admin_logs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<AdminLogsQuery>,
) -> Response {
    if let Err(r) = logs_authorized(&state, &headers) {
        return r;
    }
    let category = query
        .category
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    match state
        .log_repo()
        .list_logs(query.limit.unwrap_or(100), query.since, category)
        .await
    {
        Ok(logs) => Json(serde_json::json!({ "logs": logs })).into_response(),
        Err(err) => {
            tracing::error!(%err, "admin log list failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "logs failed").into_response()
        }
    }
}

/// POST /internal/client-logs — the secondary server forwards its
/// batches here (SYNC_SECRET guard, like the rest of /internal/*).
/// Rows are re-sanitized on arrival; ids/timestamps are preserved
/// (clamped to the retention window) so retries stay idempotent.
async fn internal_client_logs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) {
        return r;
    }
    let Some(entries) = log_batch_entries(&body) else {
        return (StatusCode::BAD_REQUEST, "expected {\"logs\": [...]}").into_response();
    };
    let now = crate::repo::now_unix();
    let records: Vec<LogRecord> = entries
        .into_iter()
        .take(MAX_BATCH)
        .filter_map(|entry| serde_json::from_value::<LogRecord>(entry).ok())
        .filter_map(|mut record| {
            let incoming = IncomingLog {
                level: Some(record.level.clone()),
                category: Some(record.category.clone()),
                app_version: record.app_version.clone(),
                device_model: record.device_model.clone(),
                android_version: record.android_version.clone(),
                message: Some(record.message.clone()),
                stack: record.stack.clone(),
                context: record.context.clone(),
            };
            let source = if record.source == "server" { "server" } else { "client" };
            let mut clean = incoming.into_record(source, now)?;
            clean.id = record.id;
            clean.created_at = record
                .created_at
                .clamp(now - crate::client_logs::RETENTION_SECS, now + 300);
            record = clean;
            Some(record)
        })
        .collect();
    if records.is_empty() {
        return (StatusCode::BAD_REQUEST, "no valid log entries").into_response();
    }
    match state.log_repo().insert_logs(records).await {
        Ok(accepted) => Json(serde_json::json!({ "accepted": accepted })).into_response(),
        Err(err) => {
            tracing::error!(%err, "forwarded log insert failed");
            (StatusCode::SERVICE_UNAVAILABLE, "log store unavailable").into_response()
        }
    }
}

// ---- News inbox (owner 2026-12-27) ----
/// Public announcements for the Iranian letter in the main menu.
/// News is local on both active servers (Iran-authoritative,
/// synced both ways); forwarding below only covers a legacy
/// secondary wiring with no local admin store.
async fn public_news(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(repo) = state.admin_repo() {
        return match repo.list_news(50).await {
            Ok(mut news) => {
                // Per-user letters (welcome) merge in when signed in.
                if let Some(user_id) = bearer_user(&state, &headers) {
                    if let Ok(mut mine) = repo.list_user_news(user_id, 50).await {
                        news.append(&mut mine);
                        news.sort_by(|a, b| b.created_at.cmp(&a.created_at));
                        news.truncate(50);
                    }
                }
                Json(serde_json::json!({ "news": news })).into_response()
            }
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "news failed").into_response(),
        };
    }
    if let Some(primary) = state.config.primary_server_url.as_deref() {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .build();
        if let Ok(client) = client {
            let mut req = client.get(format!("{primary}/news"));
            if let Some(auth) = headers.get("authorization") {
                req = req.header("authorization", auth);
            }
            if let Ok(resp) = req.send().await {
                if resp.status().is_success() {
                    if let Ok(value) = resp.json::<serde_json::Value>().await {
                        return Json(value).into_response();
                    }
                }
            }
        }
        return (StatusCode::BAD_GATEWAY, "news failed").into_response();
    }
    Json(serde_json::json!({ "news": [] })).into_response()
}

async fn admin_news_list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    match repo.admin_list_news(100).await {
        Ok(news) => Json(serde_json::json!({ "news": news })).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "news failed").into_response(),
    }
}

#[derive(Deserialize)]
struct AdminNewsRequest { title: String, body: String, publish_in_hours: Option<i64>, expires_in_days: Option<i64> }

async fn admin_news_create(
    State(state): State<Arc<AppState>>, headers: HeaderMap, Json(req): Json<AdminNewsRequest>,
) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    let title = req.title.trim();
    let body = req.body.trim();
    if title.is_empty() || body.is_empty()
        || title.chars().count() > 120 || body.chars().count() > 2000 {
        return (StatusCode::BAD_REQUEST, "bad news").into_response();
    }
    let now = crate::repo::now_unix();
    let publish_at = req.publish_in_hours.filter(|h| *h > 0)
        .map(|h| now + h.min(24 * 365) * 3600);
    let expires_at = req.expires_in_days.filter(|d| *d > 0)
        .map(|d| publish_at.unwrap_or(now) + d.min(3650) * 86_400);
    match repo.create_news(title, body, publish_at, expires_at).await {
        Ok(item) => {
            let _ = repo.admin_audit_add("news_send",
                &format!("title={title} publish_at={publish_at:?} expires_at={expires_at:?}")).await;
            Json(serde_json::json!({ "news": item })).into_response()
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "news failed").into_response(),
    }
}

async fn admin_news_delete(
    State(state): State<Arc<AppState>>, headers: HeaderMap, Path(id): Path<Uuid>,
) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    match repo.delete_news(id).await {
        Ok(true) => {
            let _ = repo.admin_audit_add("news_delete", &format!("id={id}")).await;
            Json(serde_json::json!({ "deleted": true })).into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, "unknown news").into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "news failed").into_response(),
    }
}

// ---- Advanced admin panel (owner 2026-12-27) ----
#[derive(Deserialize)]
struct AdminTrendsQuery { days: Option<i64> }
async fn admin_trends(State(state): State<Arc<AppState>>, headers: HeaderMap,
    Query(q): Query<AdminTrendsQuery>) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    match repo.admin_trends(crate::repo::now_unix(), q.days.unwrap_or(14)).await {
        Ok(days) => Json(serde_json::json!({ "days": days })).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "trends failed").into_response(),
    }
}
async fn admin_user_detail(State(state): State<Arc<AppState>>, headers: HeaderMap,
    Path(id): Path<Uuid>) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    match repo.admin_user_detail(id).await {
        Ok(Some(detail)) => Json(serde_json::json!(detail)).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "unknown user").into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "detail failed").into_response(),
    }
}
async fn admin_reports(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    match repo.admin_reports(200).await {
        Ok(rows) => Json(serde_json::json!({ "reports": rows })).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "reports failed").into_response(),
    }
}
#[derive(Deserialize)]
struct AdminReportStatusRequest { status: String }
async fn admin_report_status(State(state): State<Arc<AppState>>, headers: HeaderMap,
    Path(id): Path<Uuid>, Json(req): Json<AdminReportStatusRequest>) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    if !["open", "resolved", "dismissed"].contains(&req.status.as_str()) {
        return (StatusCode::BAD_REQUEST, "bad status").into_response();
    }
    match repo.admin_set_report_status(id, &req.status).await {
        Ok(true) => {
            let _ = repo.admin_audit_add("report_status",
                &format!("id={id} status={}", req.status)).await;
            Json(serde_json::json!({ "status": req.status })).into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, "unknown report").into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "report failed").into_response(),
    }
}
async fn admin_audit(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    match repo.admin_audit_list(200).await {
        Ok(rows) => Json(serde_json::json!({ "audit": rows })).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "audit failed").into_response(),
    }
}
async fn admin_live(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = admin_authorized(&state, &headers) { return r; }
    let reg = state.registry.lock().expect("registry lock");
    let online: Vec<serde_json::Value> = reg.online.iter()
        .map(|(id, (name, _))| serde_json::json!({ "id": id, "name": name })).collect();
    let rooms: Vec<serde_json::Value> = reg.rooms.iter().map(|(id, room)| {
        let humans = room.seats.iter().filter(|s| matches!(s, Occupant::Human { .. })).count();
        let bots = room.seats.iter().filter(|s| matches!(s, Occupant::Bot(_))).count();
        serde_json::json!({
            "id": id, "code": room.code, "seeded": room.seeded,
            "status": match room.status { RoomStatus::Waiting => "waiting",
                RoomStatus::Playing => "playing", RoomStatus::Finished => "finished" },
            "humans": humans, "bots": bots,
            "game": format!("{:?}", room.rules.game()).to_lowercase(),
            "stake_entry": room.rules.stake_entry(),
        })
    }).collect();
    let queued: usize = reg.queues.values().map(|q| q.len()).sum();
    Json(serde_json::json!({
        "online": online, "rooms": rooms, "queued": queued,
        "server_time": crate::repo::now_unix(),
    })).into_response()
}
#[derive(Deserialize)]
struct AdminBulkShahiRequest { delta: i64, audience: String, note: Option<String> }
async fn admin_bulk_shahi(State(state): State<Arc<AppState>>, headers: HeaderMap,
    Json(req): Json<AdminBulkShahiRequest>) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    if req.delta == 0 || req.delta.abs() > 100_000
        || !["all", "registered", "active7"].contains(&req.audience.as_str()) {
        return (StatusCode::BAD_REQUEST, "bad bulk request").into_response();
    }
    let filter = if req.audience == "all" { "all" } else { req.audience.as_str() };
    let users = match repo.admin_list_users("", 5000, 0, "newest", filter).await {
        Ok(u) => u, Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "users failed").into_response(),
    };
    let batch = crate::repo::now_unix();
    let (mut done, mut skipped) = (0i64, 0i64);
    for user in &users {
        if user.banned { skipped += 1; continue; }
        let reference = format!("admin-bulk-{batch}-{}", user.id);
        let result = if req.delta > 0 {
            state.wallets.credit(user.id, req.delta, "admin_grant", Some(&reference)).await
        } else {
            state.wallets.debit(user.id, -req.delta, "admin_grant", Some(&reference)).await
        };
        match result { Ok(_) => { done += 1; state.spawn_sync_wallet(user.id); } Err(_) => skipped += 1 }
    }
    let _ = repo.admin_audit_add("bulk_shahi", &format!(
        "audience={} delta={} done={done} skipped={skipped} note={}",
        req.audience, req.delta, req.note.as_deref().unwrap_or(""))).await;
    Json(serde_json::json!({ "done": done, "skipped": skipped })).into_response()
}
async fn admin_export_users(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let repo = match admin_authorized(&state, &headers) { Ok(r) => r, Err(r) => return r };
    let users = match repo.admin_list_users("", 5000, 0, "newest", "all").await {
        Ok(u) => u, Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "export failed").into_response(),
    };
    let esc = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let mut csv = String::from("id,username,display_name,email,gender,created_at,last_seen_at,banned,balance_shahi,points,wins,losses\n");
    for u in users {
        csv.push_str(&format!("{},{},{},{},{},{},{},{},{},{},{},{}\n",
            u.id, esc(u.username.as_deref().unwrap_or("")), esc(&u.display_name),
            esc(u.email.as_deref().unwrap_or("")), esc(u.gender.as_deref().unwrap_or("")),
            u.created_at, u.last_seen_at.unwrap_or(0), u.banned,
            u.balance_shahi, u.points, u.wins, u.losses));
    }
    ([(axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8"),
      (axum::http::header::CONTENT_DISPOSITION, "attachment; filename=users.csv")], csv).into_response()
}

/// جدول جایگاه: top online players by شمار بازیکن.
async fn leaderboard(
    State(state): State<Arc<AppState>>,
) -> Json<serde_json::Value> {
    let rows = state.ratings.leaderboard(50).await.unwrap_or_default();
    // Personas climb the same league (owner 2026-12-16): their
    // rating drifts slowly with their games, mixed in with real
    // players by points — a winning human passes them.
    let now = crate::personas::now_unix();
    let mut entries: Vec<serde_json::Value> = Vec::new();
    let mut seen_names = std::collections::HashSet::new();
    for row in rows.iter() {
        // Clean league (owner 2026-12-16): only real accounts
        // with a registered username, one row each — no
        // «بازیکن» placeholders, no merged/duplicate accounts.
        let Some(user) = state.users.get_user(row.user_id).await.ok().flatten() else {
            continue;
        };
        let Some(username) = user.username.clone() else {
            continue;
        };
        if !seen_names.insert(username.to_lowercase()) {
            continue;
        }
        let online = {
            let reg = state.registry.lock().expect("registry lock");
            reg.online.contains_key(&row.user_id)
        };
        entries.push(serde_json::json!({
            "user_id": row.user_id,
            "display_name": username,
            "avatar_id": normalize_player_avatar(user.avatar_id),
            "online": online,
            "points": row.points,
            "level": row.level(),
            "xp": row.xp(),
            "xp_to_next": row.xp_to_next(),
            "tier": row.tier_name(),
            "wins": row.wins,
            "losses": row.losses,
            "streak": row.streak,
            "activity": [],
        }));
    }
    for idx in 0..crate::personas::PERSONAS.len() {
        let persona = crate::personas::persona(idx);
        let points = crate::personas::rating_now(idx, now);
        let (wins, losses) = crate::personas::record_now(idx, now);
        // Believable recent activity for the profile page.
        let games = ["حکم", "شلم", "هفت‌وچهار"];
        let activity: Vec<String> = (0..4)
            .map(|k| {
                let h = crate::personas::roll_permille(idx, (now / 3600) as u64, k);
                let game = games[(h as usize + k as usize) % 3];
                if h % 10 < 4 + (persona.level as u32) / 2 {
                    format!("برد در {game} آنلاین")
                } else {
                    format!("باخت در {game} آنلاین")
                }
            })
            .collect();
        entries.push(serde_json::json!({
            "user_id": crate::personas::persona_user_id(idx),
            "display_name": persona.username,
            "avatar_id": crate::personas::profile_avatar_id(idx),
            "online": crate::personas::is_online(idx, now),
            "points": points,
            "level": crate::rating::xp_level(wins * crate::rating::XP_WIN + losses * crate::rating::XP_LOSS),
            "xp": wins * crate::rating::XP_WIN + losses * crate::rating::XP_LOSS,
            "xp_to_next": crate::rating::xp_to_next(wins * crate::rating::XP_WIN + losses * crate::rating::XP_LOSS),
            "tier": crate::rating::tier_name(points),
            "wins": wins,
            "losses": losses,
            "streak": 0,
            "activity": activity,
        }));
    }
    entries.sort_by_key(|e| -e["points"].as_i64().unwrap_or(0));
    entries.truncate(50);
    let out: Vec<serde_json::Value> = entries
        .into_iter()
        .enumerate()
        .map(|(index, mut e)| {
            e["rank"] = serde_json::json!(index + 1);
            e
        })
        .collect();
    Json(serde_json::json!({ "leaderboard": out }))
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({"status": "ok", "version": crate::protocol::PROTOCOL_VERSION, "client_logs": true}))
}

// ---- Internal two-server sync API (primary side) ----
// Guarded by SYNC_SECRET; 404 when not configured so a standalone
// server exposes nothing. Errors keep the repo's coarse string in
// {"error": ...} for the secondary's existing handling.

fn sync_authorized(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let Some(secret) = state.config.sync_secret.as_deref() else {
        return Err((StatusCode::NOT_FOUND, "not found").into_response());
    };
    // Iran-primary (peer URL set) keeps its internal surface
    // closed: sync is Iran-initiated, Altare never calls in.
    // Altare/standalone with SYNC_SECRET serves /internal/*,
    // including to an old secondary-mode Iran binary during
    // the transition.
    if state.config.primary_server_url.is_some() {
        return Err((StatusCode::NOT_FOUND, "not found").into_response());
    }
    let given = headers
        .get(crate::sync::SYNC_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    // Length-checked constant-time-ish compare.
    let ok = given.len() == secret.len()
        && given.bytes().zip(secret.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0;
    if ok {
        Ok(())
    } else {
        Err((StatusCode::UNAUTHORIZED, "unauthorized").into_response())
    }
}

fn internal_result<T: serde::Serialize>(result: Result<T, crate::repo::RepoError>) -> Response {
    match result {
        Ok(value) => Json(serde_json::to_value(value).unwrap_or(serde_json::Value::Null))
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err.0 })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct InternalNameRequest {
    display_name: String,
}

async fn internal_create_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalNameRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.users.create_user(&req.display_name).await)
}

#[derive(Deserialize)]
struct InternalKeyedUserRequest {
    google_sub: Option<String>,
    device_id: Option<String>,
    email: Option<String>,
    display_name: String,
}

async fn internal_google_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalKeyedUserRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    let Some(sub) = req.google_sub else {
        return (StatusCode::BAD_REQUEST, "google_sub required").into_response();
    };
    internal_result(state.users.get_or_create_google_user(&sub, &req.display_name).await)
}

async fn internal_device_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalKeyedUserRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    let Some(device_id) = req.device_id else {
        return (StatusCode::BAD_REQUEST, "device_id required").into_response();
    };
    internal_result(state.users.get_or_create_device_user(&device_id, &req.display_name).await)
}

async fn internal_email_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalKeyedUserRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    let Some(email) = req.email else {
        return (StatusCode::BAD_REQUEST, "email required").into_response();
    };
    internal_result(state.users.get_or_create_email_user(&email, &req.display_name).await)
}

async fn internal_get_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.users.get_user(id).await)
}

#[derive(Deserialize)]
struct InternalUsernameTakenQuery {
    username: String,
    except: Option<String>,
}

async fn internal_username_taken(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<InternalUsernameTakenQuery>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    let except = q.except.as_deref().and_then(|s| s.parse::<Uuid>().ok());
    match state.users.username_taken(&q.username, except).await {
        Ok(taken) => Json(serde_json::json!({ "taken": taken })).into_response(),
        Err(err) => internal_result::<()>(Err(err)),
    }
}

#[derive(Deserialize)]
struct InternalSetUsernameRequest {
    id: Uuid,
    username: String,
    avatar_id: i64,
}

async fn internal_set_username(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalSetUsernameRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.users.set_username(req.id, &req.username, req.avatar_id).await)
}

#[derive(Deserialize)]
struct InternalSetAvatarRequest {
    id: Uuid,
    avatar_id: i64,
}

async fn internal_set_avatar(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalSetAvatarRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.users.set_avatar(req.id, req.avatar_id).await)
}

#[derive(Deserialize)]
struct InternalFindUserQuery {
    sub: Option<String>,
    email: Option<String>,
    device_id: Option<String>,
}

async fn internal_find_google_user(
    State(state): State<Arc<AppState>>, headers: HeaderMap,
    Query(q): Query<InternalFindUserQuery>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.users.find_google_user(q.sub.as_deref().unwrap_or("")).await)
}

async fn internal_find_email_user(
    State(state): State<Arc<AppState>>, headers: HeaderMap,
    Query(q): Query<InternalFindUserQuery>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.users.find_email_user(q.email.as_deref().unwrap_or("")).await)
}

async fn internal_find_device_user(
    State(state): State<Arc<AppState>>, headers: HeaderMap,
    Query(q): Query<InternalFindUserQuery>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.users.find_device_user(q.device_id.as_deref().unwrap_or("")).await)
}

#[derive(Deserialize)]
struct InternalByUsernameQuery { username: Option<String> }

async fn internal_find_username_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<InternalByUsernameQuery>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.users.find_username_user(q.username.as_deref().unwrap_or("")).await)
}

#[derive(Deserialize)]
struct InternalUpdateIdentityRequest {
    user: crate::repo::UserRecord,
}

async fn internal_update_identity(
    State(state): State<Arc<AppState>>, headers: HeaderMap,
    Json(req): Json<InternalUpdateIdentityRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.users.update_user_identity(&req.user).await)
}

#[derive(Deserialize)]
struct InternalRatingMergeRequest {
    canonical_id: Uuid,
    other_id: Uuid,
}

async fn internal_rating_merge(
    State(state): State<Arc<AppState>>, headers: HeaderMap,
    Json(req): Json<InternalRatingMergeRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state.ratings.merge_rating(req.canonical_id, req.other_id).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(err) => internal_result::<()>(Err(err)),
    }
}

#[derive(Deserialize)]
struct InternalWalletDeltaRequest {
    user_id: Uuid,
    amount_shahi: i64,
    reason: String,
    reference: Option<String>,
}

async fn internal_wallet_credit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalWalletDeltaRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state
        .wallets
        .credit(req.user_id, req.amount_shahi, &req.reason, req.reference.as_deref())
        .await
    {
        Ok(balance) => {
            state.spawn_sync_wallet(req.user_id);
            Json(serde_json::json!({ "balance_shahi": balance })).into_response()
        }
        Err(err) => internal_result::<()>(Err(err)),
    }
}

async fn internal_wallet_debit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalWalletDeltaRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state
        .wallets
        .debit(req.user_id, req.amount_shahi, &req.reason, req.reference.as_deref())
        .await
    {
        Ok(balance) => {
            state.spawn_sync_wallet(req.user_id);
            Json(serde_json::json!({ "balance_shahi": balance })).into_response()
        }
        Err(err) => internal_result::<()>(Err(err)),
    }
}

#[derive(Deserialize)]
struct InternalGrantItemRequest {
    user_id: Uuid,
    item_id: String,
}

async fn internal_grant_item(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalGrantItemRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state.wallets.grant_item(req.user_id, &req.item_id).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(err) => internal_result::<()>(Err(err)),
    }
}


#[derive(Deserialize)]
struct InternalPurchaseItemReq {
    user_id: Uuid,
    item_id: String,
    price_shahi: i64,
}

async fn internal_purchase_item(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalPurchaseItemReq>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state.wallets.purchase_item(req.user_id, &req.item_id, req.price_shahi).await {
        Ok((balance, already_owned)) => Json(serde_json::json!({
            "balance_shahi": balance, "already_owned": already_owned,
        })).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct InternalGrantTempItemRequest {
    user_id: Uuid,
    item_id: String,
    expires_at: i64,
    reference: String,
}

async fn internal_grant_temp_item(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalGrantTempItemRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state
        .wallets
        .grant_temp_item(req.user_id, &req.item_id, req.expires_at, &req.reference)
        .await
    {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(err) => internal_result::<()>(Err(err)),
    }
}

#[derive(Deserialize)]
struct InternalEntryTicketRequest {
    user_id: Uuid,
    #[serde(default)]
    reference: String,
}

async fn internal_entry_ticket_grant(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalEntryTicketRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state.wallets.grant_entry_ticket(req.user_id, &req.reference).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(err) => internal_result::<()>(Err(err)),
    }
}

async fn internal_entry_ticket_count(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalEntryTicketRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state.wallets.entry_ticket_count(req.user_id).await {
        Ok(count) => Json(serde_json::json!({ "count": count })).into_response(),
        Err(err) => internal_result::<()>(Err(err)),
    }
}

async fn internal_entry_ticket_consume(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalEntryTicketRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state.wallets.consume_entry_ticket(req.user_id, &req.reference).await {
        Ok(consumed) => Json(serde_json::json!({ "consumed": consumed })).into_response(),
        Err(err) => internal_result::<()>(Err(err)),
    }
}

async fn internal_entry_ticket_release(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalEntryTicketRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state.wallets.release_entry_ticket(req.user_id, &req.reference).await {
        Ok(released) => Json(serde_json::json!({ "released": released })).into_response(),
        Err(err) => internal_result::<()>(Err(err)),
    }
}

#[derive(Deserialize)]
struct InternalAddXpRequest {
    user_id: Uuid,
    amount_xp: i64,
    reference: String,
}

async fn internal_rating_add_xp(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalAddXpRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state.ratings.add_xp(req.user_id, req.amount_xp, &req.reference).await {
        Ok(xp) => Json(serde_json::json!({ "xp": xp })).into_response(),
        Err(err) => internal_result::<()>(Err(err)),
    }
}

async fn internal_wallet_balance(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state.wallets.balance(id).await {
        Ok(balance) => Json(serde_json::json!({ "balance_shahi": balance })).into_response(),
        Err(err) => internal_result::<()>(Err(err)),
    }
}

async fn internal_wallet_ledger(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.wallets.ledger(id).await)
}

async fn internal_wallet_inventory(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.wallets.inventory(id).await)
}

async fn internal_wallet_permanent_inventory(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.wallets.permanent_inventory(id).await)
}

async fn internal_rating(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.ratings.rating(id).await)
}

#[derive(Deserialize)]
struct InternalRatingApplyRequest {
    match_id: Uuid,
    players: serde_json::Value,
    winner_team: i16,
}

async fn internal_rating_apply(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalRatingApplyRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state
        .ratings
        .apply_match_rating(req.match_id, &req.players, req.winner_team)
        .await
    {
        Ok(changes) => Json(serde_json::json!({ "changes": changes })).into_response(),
        Err(err) => internal_result::<()>(Err(err)),
    }
}

#[derive(Deserialize)]
struct InternalLeaderboardQuery {
    limit: Option<usize>,
}

async fn internal_rating_leaderboard(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<InternalLeaderboardQuery>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(state.ratings.leaderboard(q.limit.unwrap_or(50).min(500)).await)
}


#[derive(Deserialize)]
struct InternalBotProfileQuery {
    game: Option<String>,
}

async fn internal_bot_profile(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<InternalBotProfileQuery>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    internal_result(
        state
            .ratings
            .bot_profile(id, q.game.as_deref().unwrap_or("hokm"))
            .await,
    )
}

#[derive(Deserialize)]
struct InternalBotLearningRequest {
    match_id: Uuid,
    game: String,
    players: serde_json::Value,
    winner_team: i16,
    scores: serde_json::Value,
    action_log: serde_json::Value,
}

async fn internal_bot_learning_apply(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalBotLearningRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    match state
        .ratings
        .apply_bot_learning(
            req.match_id,
            &req.game,
            &req.players,
            req.winner_team,
            &req.scores,
            &req.action_log,
        )
        .await
    {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(err) => internal_result::<()>(Err(err)),
    }
}


/// One account (owner decision 2026-12-14): username + Google/
/// email + شاهی + شمار بازیکن all belong to the same user.
/// Google/email login therefore attaches to the existing device/
/// bearer account instead of creating a duplicate; a pre-existing
/// duplicate is merged (identity, username, wallet, inventory,
/// rating) into the canonical account.
async fn merge_account_into(
    state: &AppState,
    canonical: &mut crate::repo::UserRecord,
    other: crate::repo::UserRecord,
) -> Result<(), crate::repo::RepoError> {
    if canonical.id == other.id { return Ok(()); }
    // Wallet: move the balance, removing a duplicate starter
    // grant when both accounts received one.
    let other_balance = state.wallets.balance(other.id).await.unwrap_or(0);
    let can_ledger = state.wallets.ledger(canonical.id).await.unwrap_or_default();
    let other_ledger = state.wallets.ledger(other.id).await.unwrap_or_default();
    let has_starter = |ledger: &[crate::repo::LedgerEntry]| {
        ledger.iter().any(|e| e.reason == "starter")
    };
    let duplicate_starter =
        if has_starter(&can_ledger) && has_starter(&other_ledger) { 200 } else { 0 };
    let delta = other_balance - duplicate_starter;
    let reference = format!("merge:{}", other.id);
    if delta > 0 {
        let _ = state.wallets.credit(canonical.id, delta, "account_merge", Some(&reference)).await;
    } else if delta < 0 {
        let _ = state.wallets.debit(canonical.id, -delta, "account_merge", Some(&reference)).await;
    }
    if other_balance > 0 {
        let debit_ref = format!("merge:{}", canonical.id);
        let _ = state.wallets.debit(other.id, other_balance, "account_merge", Some(&debit_ref)).await;
    }
    // Permanent items only: a temp wheel cosmetic must not
    // become permanent through an account merge.
    for item in state.wallets.permanent_inventory(other.id).await.unwrap_or_default() {
        let _ = state.wallets.grant_item(canonical.id, &item).await;
    }
    let _ = state.ratings.merge_rating(canonical.id, other.id).await;
    // Identity fields: canonical keeps its own, fills gaps from
    // the duplicate, then the duplicate is cleared so no second
    // account can be reached by username/Google/email/device.
    if canonical.username.is_none() {
        canonical.username = other.username.clone();
        canonical.username_changed_at = other.username_changed_at;
        if let Some(name) = &canonical.username {
            canonical.display_name = name.clone();
        }
    }
    if canonical.google_sub.is_none() { canonical.google_sub = other.google_sub.clone(); }
    if canonical.email.is_none() { canonical.email = other.email.clone(); }
    if canonical.device_id.is_none() { canonical.device_id = other.device_id.clone(); }
    let mut cleared = other;
    cleared.username = None;
    cleared.google_sub = None;
    cleared.email = None;
    cleared.device_id = None;
    cleared.display_name = "merged".to_string();
    state.users.update_user_identity(&cleared).await?;
    *canonical = state.users.update_user_identity(canonical).await?;
    Ok(())
}

async fn resolve_linked_account(
    state: &AppState,
    identity_user: Option<crate::repo::UserRecord>,
    email_user: Option<crate::repo::UserRecord>,
    link_user: Option<crate::repo::UserRecord>,
    google_sub: Option<&str>,
    email: Option<&str>,
    device_id: Option<&str>,
    display_name: &str,
) -> Result<crate::repo::UserRecord, crate::repo::RepoError> {
    // Canonical: the account that already has the username wins;
    // otherwise the identity (Google/email) account; otherwise
    // the device/bearer account.
    let mut candidates: Vec<crate::repo::UserRecord> = Vec::new();
    for user in [identity_user, email_user, link_user].into_iter().flatten() {
        if !candidates.iter().any(|u| u.id == user.id) {
            candidates.push(user);
        }
    }
    if candidates.is_empty() {
        let mut user = if let Some(sub) = google_sub {
            state.users.get_or_create_google_user(sub, display_name).await?
        } else if let Some(email) = email {
            state.users.get_or_create_email_user(email, display_name).await?
        } else {
            state.users.create_user(display_name).await?
        };
        if user.email.is_none() { user.email = email.map(str::to_string); }
        if user.device_id.is_none() { user.device_id = device_id.map(str::to_string); }
        return state.users.update_user_identity(&user).await;
    }
    let canonical_idx = candidates
        .iter()
        .position(|u| u.username.is_some())
        .unwrap_or(0);
    let mut canonical = candidates.remove(canonical_idx);
    for other in candidates {
        merge_account_into(state, &mut canonical, other).await?;
    }
    if let Some(sub) = google_sub {
        if canonical.google_sub.is_none() {
            canonical.google_sub = Some(sub.to_string());
        }
    }
    if let Some(email) = email {
        if canonical.email.is_none() {
            canonical.email = Some(email.to_string());
        }
    }
    if let Some(device_id) = device_id {
        if canonical.device_id.is_none() {
            canonical.device_id = Some(device_id.to_string());
        }
    }
    state.users.update_user_identity(&canonical).await
}

fn valid_device_id(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|d| d.len() >= 8 && d.len() <= 128)
        .map(str::to_string)
}

#[derive(Deserialize)]
struct GuestLoginRequest {
    display_name: String,
    /// Persistent per-install id: same device = same account.
    device_id: Option<String>,
}

async fn guest_login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(req): Json<GuestLoginRequest>,
) -> Response {
    if !state.ip_limiter.check(&addr.ip().to_string()) {
        return (StatusCode::TOO_MANY_REQUESTS, "rate_limited").into_response();
    }
    let Some(name) = validate_display_name(&req.display_name) else {
        return (StatusCode::BAD_REQUEST, "invalid display_name").into_response();
    };
    let login = match req.device_id.as_deref().map(str::trim).filter(|d| d.len() >= 8 && d.len() <= 128) {
        Some(device_id) => state.users.get_or_create_device_user(device_id, &name).await,
        None => state.guest_auth.login(&name).await,
    };
    match login {
        Ok(user) => {
            if let Some(admin) = state.admin_repo() {
                let _ = admin.admin_touch_last_seen(user.id, crate::repo::now_unix()).await;
            }
            match issue_token(&state.config.jwt_secret, &user, state.config.jwt_ttl) {
            Ok(token) => Json(serde_json::json!({
                "user_id": user.id,
                "display_name": user.display_name,
                "username": user.username,
                "avatar_id": normalize_player_avatar(user.avatar_id),
                "needs_username": user.username.is_none(),
                "token": token,
            }))
            .into_response(),
            Err(err) => {
                tracing::error!(%err, "jwt issue failed");
                (StatusCode::INTERNAL_SERVER_ERROR, "auth failed").into_response()
            }
            }
        }
        Err(err) => {
            tracing::error!(%err, "guest login failed");
            state.log_server_error("guest_login", &format!("guest login failed: {err}"));
            (StatusCode::INTERNAL_SERVER_ERROR, "auth failed").into_response()
        }
    }
}


fn bearer_user(state: &AppState, headers: &HeaderMap) -> Option<Uuid> {
    let token = headers.get("authorization")?.to_str().ok()?.strip_prefix("Bearer ")?;
    verify_token(&state.config.jwt_secret, token).ok().map(|c| c.sub)
}

/// Wallet sync: online balance is server-authoritative.
async fn wallet_balance(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(user_id) = bearer_user(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    // Starter grant once, so a fresh account can enter matches.
    match state.wallets.ledger(user_id).await {
        Ok(ledger) if ledger.is_empty() => {
            let _ = state.wallets.credit(user_id, 200, "starter", Some("starter")).await;
        }
        Ok(_) => {}
        Err(err) => {
            // Never answer 0 on a wallet error: the client sets
            // its displayed شاهی to whatever we return.
            tracing::error!(%err, "wallet ledger failed");
            return (StatusCode::SERVICE_UNAVAILABLE, "wallet unavailable").into_response();
        }
    }
    match state.wallets.balance(user_id).await {
        Ok(balance) => Json(serde_json::json!({"balance_shahi": balance})).into_response(),
        Err(err) => {
            tracing::error!(%err, "wallet balance failed");
            (StatusCode::SERVICE_UNAVAILABLE, "wallet unavailable").into_response()
        }
    }
}


/// Premium shop items bought with online شاهی (owner 2026-12-23:
/// «بعضی از ایتم های فروشگاه رو با شاهی اضافه کن»). Prices are
/// server-side only; the client never sends a price. Other shop
/// items stay اشرفی (offline) in the app catalog.

#[derive(Deserialize)]
struct ShopPurchaseReq {
    item_id: String,
}

async fn shop_inventory(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(user_id) = bearer_user(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    match state.wallets.inventory(user_id).await {
        Ok(items) => Json(serde_json::json!({ "items": items })).into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "wallet unavailable").into_response(),
    }
}

async fn shop_purchase(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ShopPurchaseReq>,
) -> Response {
    let Some(user_id) = bearer_user(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    // Price/active/currency from the server catalog (admin-editable).
    let item = match state.wallets.catalog_item(&req.item_id).await {
        Ok(Some(item)) if item.active && item.currency == "shahi" && item.price > 0 => item,
        _ => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({
            "error": "unknown_item", "message_fa": "این آیتم با شاهی فروخته نمی‌شه"
        }))).into_response(),
    };
    let price = item.price;
    // Starter grant first, same as /wallet.
    if state.wallets.ledger(user_id).await.map(|l| l.is_empty()).unwrap_or(false) {
        let _ = state.wallets.credit(user_id, 200, "starter", Some("starter")).await;
    }
    match state.wallets.purchase_item(user_id, &req.item_id, price).await {
        Ok((balance, already_owned)) => {
            state.spawn_sync_wallet(user_id);
            let items = state.wallets.inventory(user_id).await.unwrap_or_default();
            Json(serde_json::json!({
                "balance_shahi": balance,
                "item_id": req.item_id,
                "price_shahi": price,
                "already_owned": already_owned,
                "items": items,
            })).into_response()
        }
        Err(err) if err.to_string().contains("insufficient") => {
            (StatusCode::PAYMENT_REQUIRED, Json(serde_json::json!({
                "error": "insufficient_shahi", "message_fa": "شاهی کافی نداری"
            }))).into_response()
        }
        Err(err) => {
            tracing::error!(%err, "shop purchase failed");
            state.log_server_error("shop.purchase", &format!("shop purchase failed: {err}"));
            (StatusCode::SERVICE_UNAVAILABLE, "wallet unavailable").into_response()
        }
    }
}

/// ماموریت روزانه (daily missions, owner 2026-12-27). Progress is
/// recorded server-side from finished online matches; the reward
/// is claimed once through the شاهی ledger.
fn day_key_of(day_number: i64) -> String {
    // Midday Tehran of that day number, back through the same key fn.
    tehran_day_key(day_number * 86_400 - 12_600 + 43_200)
}

async fn mission_state(
    state: &AppState,
    user_id: Uuid,
) -> Option<(String, i64, Vec<crate::missions::MissionView>, i64)> {
    let missions = state.missions_repo()?;
    let now = crate::repo::now_unix();
    let day_number = crate::missions::tehran_day_number(now);
    let day_key = tehran_day_key(now);
    let week = crate::missions::tehran_week_number(day_number);
    let week_keys: Vec<String> = crate::missions::week_day_numbers(day_number)
        .iter()
        .map(|d| day_key_of(*d))
        .collect();
    let mut daily = missions
        .mission_counters(user_id, std::slice::from_ref(&day_key))
        .await
        .ok()?;
    let mut weekly = missions.mission_counters(user_id, &week_keys).await.ok()?;
    let ledger = state.wallets.ledger(user_id).await.ok()?;
    // Invite mission: referral rewards credited today (Tehran).
    let referrals_today = ledger
        .iter()
        .filter(|e| e.reason == "referral" && tehran_day_key(e.created_at) == day_key)
        .count() as i64;
    daily.referrals = referrals_today;
    weekly.referrals = ledger
        .iter()
        .filter(|e| {
            e.reason == "referral" && week_keys.contains(&tehran_day_key(e.created_at))
        })
        .count() as i64;
    let views = crate::missions::missions_for_day(day_number)
        .iter()
        .map(|m| {
            let reference = crate::missions::claim_reference(&day_key, week, m);
            let claimed = ledger
                .iter()
                .any(|e| e.reference.as_deref() == Some(reference.as_str()));
            crate::missions::mission_view(m, &daily, &weekly, claimed)
        })
        .collect::<Vec<_>>();
    let balance = state.wallets.balance(user_id).await.ok()?;
    Some((day_key, week, views, balance))
}

async fn missions_list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(user_id) = bearer_user(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    match mission_state(&state, user_id).await {
        Some((day, _week, views, balance)) => {
            let claimable = views.iter().filter(|v| v.done && !v.claimed).count();
            Json(serde_json::json!({
                "day": day,
                "missions": views,
                "claimable": claimable,
                "balance_shahi": balance,
            }))
            .into_response()
        }
        None => (StatusCode::SERVICE_UNAVAILABLE, "missions unavailable").into_response(),
    }
}

#[derive(Deserialize)]
struct MissionClaimRequest {
    id: String,
}

async fn missions_claim(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<MissionClaimRequest>,
) -> Response {
    let Some(user_id) = bearer_user(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    let now = crate::repo::now_unix();
    let day_number = crate::missions::tehran_day_number(now);
    let Some(mission) = crate::missions::find_mission(day_number, &req.id) else {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({
            "error": "unknown_mission", "message_fa": "این ماموریت مال امروز نیست"
        })))
        .into_response();
    };
    let Some((day_key, week, views, _)) = mission_state(&state, user_id).await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "missions unavailable").into_response();
    };
    let view = views.iter().find(|v| v.id == mission.id);
    match view {
        Some(v) if v.claimed => {
            let reference = crate::missions::claim_reference(&day_key, week, &mission);
            return Json(serde_json::json!({
                "claimed": false, "already_claimed": true,
                "reward_shahi": mission.reward_shahi,
                "reward_ashrafi": mission.reward_ashrafi,
                "claim_reference": reference,
                "title_fa": mission.title_fa,
            }))
            .into_response();
        }
        Some(v) if !v.done => {
            return (StatusCode::CONFLICT, Json(serde_json::json!({
                "error": "not_done", "message_fa": "هنوز تمومش نکردی",
                "progress": v.progress, "target": v.target,
            })))
            .into_response();
        }
        Some(_) => {}
        None => return (StatusCode::NOT_FOUND, "unknown mission").into_response(),
    }
    let reference = crate::missions::claim_reference(&day_key, week, &mission);
    match state
        .wallets
        .credit(user_id, mission.reward_shahi, "daily_mission", Some(&reference))
        .await
    {
        Ok(balance) => {
            state.sync_wallet(user_id).await;
            Json(serde_json::json!({
                "claimed": true, "already_claimed": false,
                "reward_shahi": mission.reward_shahi,
                "reward_ashrafi": mission.reward_ashrafi,
                "claim_reference": reference,
                "balance_shahi": balance,
                "title_fa": mission.title_fa,
            }))
            .into_response()
        }
        Err(err) => {
            tracing::error!(%err, "mission claim credit failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "wallet failed").into_response()
        }
    }
}

#[derive(Deserialize)]
struct InternalMissionsRecordRequest {
    match_id: Uuid,
    game: String,
    players: serde_json::Value,
    winner_team: i16,
    day: String,
}

async fn internal_missions_record(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalMissionsRecordRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    let Some(missions) = state.missions_repo() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "missions unavailable").into_response();
    };
    internal_result(
        missions
            .record_match_missions(req.match_id, &req.game, &req.players, req.winner_team, &req.day)
            .await,
    )
}

#[derive(Deserialize)]
struct InternalMissionsCountersRequest {
    user_id: Uuid,
    days: Vec<String>,
}

async fn internal_missions_counters(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalMissionsCountersRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    let Some(missions) = state.missions_repo() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "missions unavailable").into_response();
    };
    internal_result(missions.mission_counters(req.user_id, &req.days).await)
}


/// Collects one online entry: a wheel entry ticket first
/// (consumed atomically, once, keyed by the entry reference),
/// else the شاهی debit. Returns Ok(true) when a ticket paid,
/// Ok(false) when شاهی paid.
///
/// Double-charge rules: the ticket count is checked first so
/// ticketless users (and a not-yet-updated primary, where the
/// count call errors) go straight to the debit as before. Once
/// a ticket is known to exist, a consume ERROR fails the entry
/// instead of debiting — the consume may have landed on the
/// primary with its response lost, and debiting on top would
/// charge both. A consume that cleanly returns false (ticket
/// spent by a parallel match) falls through to the debit.
/// Callers that abort before match start must release the
/// ticket (release_entry_ticket, same reference) exactly like
/// they refund the شاهی debit; once the match starts the
/// ticket is spent like a paid entry (no refund on leave /
/// ejection, prize paid normally).
async fn collect_entry(
    wallets: &Arc<dyn WalletRepository>,
    user_id: Uuid,
    stake_entry: i64,
    reference: &str,
) -> Result<bool, crate::repo::RepoError> {
    let tickets = wallets.entry_ticket_count(user_id).await.unwrap_or(0);
    if tickets > 0 {
        match wallets.consume_entry_ticket(user_id, reference).await {
            Ok(true) => return Ok(true),
            Ok(false) => {} // spent in parallel: pay شاهی below
            Err(err) => return Err(err),
        }
    }
    wallets
        .debit(user_id, stake_entry, "match_entry", Some(reference))
        .await?;
    Ok(false)
}

/// چرخ شانس روزانه (owner 2026-12-28): one free spin a Tehran
/// day, up to three more after a rewarded video. Result and
/// limits are server-authoritative; شاهی credits through the
/// ledger once per reference, اشرفی is applied by the client
/// once per the same reference (like missions).
async fn wheel_state(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Some(user_id) = bearer_user(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    let Some(repo) = state.missions_repo() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "wheel unavailable").into_response();
    };
    let day_key = tehran_day_key(crate::repo::now_unix());
    match repo.wheel_spins(user_id, &day_key).await {
        Ok(spins) => {
            // Heal prizes recorded on the Iran fallback while the
            // foreign server was down: application is idempotent
            // on the spin reference, so re-applying is safe and
            // never double-grants (owner 2026-12-28 redundancy).
            for spin in &spins {
                let _ = wheel_spin_response(&state, user_id, spin, true).await;
            }
            Json(serde_json::json!(
                crate::wheel::state_view(&day_key, &spins)
            ))
            .into_response()
        }
        Err(err) => {
            tracing::error!(%err, "wheel state failed");
            (StatusCode::SERVICE_UNAVAILABLE, "wheel unavailable").into_response()
        }
    }
}

#[derive(Deserialize)]
struct WheelSpinRequest {
    /// Client-generated id per spin tap; retrying with the same
    /// id returns the same result without double credit.
    request_id: String,
    /// True only after the rewarded video completed (client
    /// claim, same trust model as /wallet/rewarded-ad).
    #[serde(default)]
    ad_watched: bool,
}

async fn wheel_spin(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<WheelSpinRequest>,
) -> Response {
    let Some(user_id) = bearer_user(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    if req.request_id.is_empty() || req.request_id.len() > 64 {
        return (StatusCode::BAD_REQUEST, "bad request_id").into_response();
    }
    let Some(repo) = state.missions_repo() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "wheel unavailable").into_response();
    };
    let day_key = tehran_day_key(crate::repo::now_unix());
    let reference = format!("wheel:{day_key}:{}", req.request_id);
    // Retry loop: a concurrent spin may take the slot first.
    for _ in 0..3 {
        let spins = match repo.wheel_spins(user_id, &day_key).await {
            Ok(s) => s,
            Err(err) => {
                tracing::error!(%err, "wheel spins failed");
                return (StatusCode::SERVICE_UNAVAILABLE, "wheel unavailable")
                    .into_response();
            }
        };
        if let Some(existing) = spins.iter().find(|s| s.reference == reference) {
            return wheel_spin_response(&state, user_id, existing, true).await;
        }
        let Some(kind) = crate::wheel::next_spin_kind(&spins) else {
            return (StatusCode::CONFLICT, Json(serde_json::json!({
                "error": "no_spins_left",
                "message_fa": "چرخش‌های امروزت تموم شده؛ فردا بیا",
            })))
            .into_response();
        };
        if kind == "ad" && !req.ad_watched {
            return (StatusCode::CONFLICT, Json(serde_json::json!({
                "error": "ad_required",
                "message_fa": "برای چرخش بعدی ویدیو ببین",
            })))
            .into_response();
        }
        let segment = crate::wheel::roll_segment(&day_key);
        let now = crate::repo::now_unix();
        let record = crate::wheel::WheelSpinRecord {
            user_id,
            day: day_key.clone(),
            spin_index: spins.len() as i64,
            kind: kind.to_string(),
            segment: segment.index,
            reward_shahi: segment.reward_shahi,
            reward_ashrafi: segment.reward_ashrafi,
            prize_kind: segment.kind.clone(),
            label_fa: segment.label_fa.clone(),
            reward_xp: segment.reward_xp,
            item_id: segment.item_id.clone(),
            duration_hours: segment.duration_hours,
            expires_at: (segment.duration_hours > 0)
                .then(|| now + segment.duration_hours * 3600),
            reference: reference.clone(),
            created_at: now,
        };
        match repo.record_wheel_spin(&record).await {
            Ok(true) => return wheel_spin_response(&state, user_id, &record, false).await,
            Ok(false) => continue, // slot taken / retry: re-read
            Err(err) => {
                tracing::error!(%err, "wheel record failed");
                return (StatusCode::SERVICE_UNAVAILABLE, "wheel unavailable")
                    .into_response();
            }
        }
    }
    (StatusCode::CONFLICT, Json(serde_json::json!({
        "error": "busy", "message_fa": "یه لحظه دیگه دوباره بزن",
    })))
    .into_response()
}

async fn wheel_spin_response(
    state: &AppState,
    user_id: Uuid,
    record: &crate::wheel::WheelSpinRecord,
    already: bool,
) -> Response {
    // Prize application is idempotent on the spin reference for
    // EVERY kind, so this runs on the first response AND on a
    // same-request retry (already_claimed) without double
    // credit: شاهی via the ledger unique index, XP via
    // xp_grants, temp/ticket grants via their reference PK,
    // perm frame via the inventory PK. اشرفی stays client-side,
    // applied once per claim_reference like missions. A failed
    // application is logged and healed by the client's retry.
    if record.reward_xp > 0 {
        if let Err(err) = state
            .ratings
            .add_xp(user_id, record.reward_xp, &record.reference)
            .await
        {
            tracing::error!(%err, "wheel xp grant failed");
        }
    }
    match record.effective_prize_kind() {
        "perm_frame" => {
            if let Some(item_id) = &record.item_id {
                if let Err(err) = state.wallets.grant_item(user_id, item_id).await {
                    tracing::error!(%err, "wheel perm frame grant failed");
                }
            }
        }
        "temp_frame" | "temp_table" | "temp_deck" => {
            if let Some(item_id) = &record.item_id {
                let expires_at = record.expires_at.unwrap_or_else(|| {
                    crate::repo::now_unix() + crate::wheel::TEMP_DURATION_HOURS * 3600
                });
                if let Err(err) = state
                    .wallets
                    .grant_temp_item(user_id, item_id, expires_at, &record.reference)
                    .await
                {
                    tracing::error!(%err, "wheel temp grant failed");
                }
            }
        }
        "entry_ticket" => {
            if let Err(err) = state
                .wallets
                .grant_entry_ticket(user_id, &record.reference)
                .await
            {
                tracing::error!(%err, "wheel ticket grant failed");
            }
        }
        _ => {}
    }
    // شاهی through the ledger, idempotent on the reference.
    let balance = if record.reward_shahi > 0 {
        match state
            .wallets
            .credit(user_id, record.reward_shahi, "lucky_wheel", Some(&record.reference))
            .await
        {
            Ok(b) => {
                state.sync_wallet(user_id).await;
                Some(b)
            }
            Err(err) => {
                tracing::error!(%err, "wheel credit failed");
                None
            }
        }
    } else {
        state.wallets.balance(user_id).await.ok()
    };
    let spins = state
        .missions_repo()
        .map(|repo| async move { repo.wheel_spins(user_id, &record.day).await });
    let state_view = match spins {
        Some(fut) => fut
            .await
            .ok()
            .map(|s| crate::wheel::state_view(&record.day, &s)),
        None => None,
    };
    Json(serde_json::json!({
        "segment": record.segment,
        "kind": record.effective_prize_kind(),
        "label_fa": crate::wheel::record_label(record),
        "reward_shahi": record.reward_shahi,
        "reward_ashrafi": record.reward_ashrafi,
        "reward_xp": record.reward_xp,
        "item_id": record.item_id,
        "duration_hours": record.duration_hours,
        "expires_at": record.expires_at,
        "spin_kind": record.kind,
        "claim_reference": record.reference,
        "already_claimed": already,
        "balance_shahi": balance,
        "state": state_view,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct InternalWheelSpinsRequest {
    user_id: Uuid,
    day: String,
}

async fn internal_wheel_spins(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<InternalWheelSpinsRequest>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    let Some(repo) = state.missions_repo() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "wheel unavailable").into_response();
    };
    internal_result(repo.wheel_spins(req.user_id, &req.day).await)
}

async fn internal_wheel_record(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(record): Json<crate::wheel::WheelSpinRecord>,
) -> Response {
    if let Err(r) = sync_authorized(&state, &headers) { return r; }
    let Some(repo) = state.missions_repo() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "wheel unavailable").into_response();
    };
    internal_result(repo.record_wheel_spin(&record).await)
}

/// Daily login reward: ۵۰ شاهی once per Tehran calendar day.
/// The ledger reference makes it idempotent on the account primary,
/// so reopening the app (or switching gameplay servers) can never
/// grant it twice for the same day.
const DAILY_REWARD_SHAHI: i64 = 0; // owner 2026-12-29: moved to missions حضور (۲۰), manual claim

fn tehran_day_key(unix_seconds: i64) -> String {
    // Iran is UTC+03:30 year-round (no DST since 2023).
    let days = (unix_seconds + 3 * 3600 + 30 * 60).div_euclid(86_400);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

async fn daily_reward(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Some(user_id) = bearer_user(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    let ledger = state.wallets.ledger(user_id).await.unwrap_or_default();
    if ledger.is_empty() {
        let _ = state.wallets.credit(user_id, 200, "starter", Some("starter")).await;
    }
    let day = tehran_day_key(crate::repo::now_unix());
    let reference = format!("daily_reward:{day}");
    let already_claimed = ledger
        .iter()
        .any(|e| e.reference.as_deref() == Some(reference.as_str()));
    match state
        .wallets
        .credit(user_id, DAILY_REWARD_SHAHI, "daily_reward", Some(&reference))
        .await
    {
        Ok(balance) => Json(serde_json::json!({
            "balance_shahi": balance,
            "reward_shahi": DAILY_REWARD_SHAHI,
            "claimed": !already_claimed,
            "already_claimed": already_claimed,
            "day": day,
        }))
        .into_response(),
        Err(err) => {
            tracing::error!(%err, "daily reward credit failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "wallet failed").into_response()
        }
    }
}

/// Referral reward (owner 2026-12-15): invite friends with a
/// shareable link; when a NEW friend installs and registers and
/// enters the inviter's code (= username), the inviter gets
/// ۵۰۰ شاهی. Server-side, once per invited account ever:
/// the invited account is marked in inventory and the credit
/// reference is idempotent per invited account.
const REFERRAL_REWARD_SHAHI: i64 = 500;
const REFERRAL_NEW_ACCOUNT_WINDOW_SECS: i64 = 7 * 24 * 3600;
const REFERRAL_CLAIMED_ITEM: &str = "referral_claimed";

fn referral_error(status: StatusCode, error: &str, message_fa: &str) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": error, "message_fa": message_fa })),
    )
        .into_response()
}

async fn referral_info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Some(user_id) = bearer_user(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    let user = state.users.get_user(user_id).await.ok().flatten();
    let code = user.and_then(|u| u.username);
    let ledger = state.wallets.ledger(user_id).await.unwrap_or_default();
    let invited = ledger.iter().filter(|e| e.reason == "referral").count();
    let earned: i64 = ledger
        .iter()
        .filter(|e| e.reason == "referral")
        .map(|e| e.delta_shahi)
        .sum();
    let claimed = state
        .wallets
        .inventory(user_id)
        .await
        .unwrap_or_default()
        .iter()
        .any(|i| i == REFERRAL_CLAIMED_ITEM);
    Json(serde_json::json!({
        "code": code,
        "link": code.as_ref().map(|c| format!("https://bazi-hokmshah.ir/?ref={c}")),
        "reward_shahi": REFERRAL_REWARD_SHAHI,
        "invited_count": invited,
        "earned_shahi": earned,
        "already_claimed": claimed,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct ReferralClaimRequest {
    code: String,
}

async fn referral_claim(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ReferralClaimRequest>,
) -> Response {
    let Some(user_id) = bearer_user(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    let Some(code) = crate::auth::validate_username(&req.code) else {
        return referral_error(
            StatusCode::BAD_REQUEST,
            "invalid_code",
            "کد دعوت درست نیست",
        );
    };
    let Some(me) = state.users.get_user(user_id).await.ok().flatten() else {
        return referral_error(StatusCode::UNAUTHORIZED, "unauthorized", "اول وارد شو");
    };
    if me.username.is_none() {
        return referral_error(
            StatusCode::BAD_REQUEST,
            "needs_username",
            "اول نام کاربری‌ات را برگزین، بعد کد دعوت را بزن",
        );
    }
    // Only a freshly registered friend counts (owner: «دوست تازه
    // ثبت‌نام کرد»); old accounts cannot farm each other.
    if crate::repo::now_unix() - me.created_at > REFERRAL_NEW_ACCOUNT_WINDOW_SECS {
        return referral_error(
            StatusCode::BAD_REQUEST,
            "not_new_account",
            "کد دعوت فقط برای حساب تازه است",
        );
    }
    let inventory = state.wallets.inventory(user_id).await.unwrap_or_default();
    if inventory.iter().any(|i| i == REFERRAL_CLAIMED_ITEM) {
        return referral_error(
            StatusCode::CONFLICT,
            "already_claimed",
            "کد دعوت را پیش‌تر زده‌ای",
        );
    }
    let Some(inviter) = state
        .users
        .find_username_user(&code)
        .await
        .ok()
        .flatten()
    else {
        return referral_error(
            StatusCode::NOT_FOUND,
            "code_not_found",
            "این کد دعوت پیدا نشد",
        );
    };
    let same_device = match (&me.device_id, &inviter.device_id) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    };
    if inviter.id == user_id || same_device {
        return referral_error(
            StatusCode::BAD_REQUEST,
            "self_referral",
            "کد دعوت خودت را نمی‌توانی بزنی",
        );
    }
    // Mark first (idempotent), then credit the inviter once per
    // invited account (idempotent reference) — replays never pay
    // twice.
    if state
        .wallets
        .grant_item(user_id, REFERRAL_CLAIMED_ITEM)
        .await
        .is_err()
    {
        return referral_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "wallet_failed",
            "نشد؛ دوباره بکوش",
        );
    }
    let reference = format!("referral:{user_id}");
    match state
        .wallets
        .credit(
            inviter.id,
            REFERRAL_REWARD_SHAHI,
            "referral",
            Some(&reference),
        )
        .await
    {
        Ok(_) => {
            state.spawn_sync_wallet(inviter.id);
            Json(serde_json::json!({
            "claimed": true,
            "reward_shahi": REFERRAL_REWARD_SHAHI,
            "inviter": inviter.username,
            "message_fa": "کد دعوت پذیرفته شد؛ پاداش به دعوت‌کننده رسید",
            }))
            .into_response()
        }
        Err(err) => {
            tracing::error!(%err, "referral credit failed");
            referral_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "wallet_failed",
                "نشد؛ دوباره بکوش",
            )
        }
    }
}

#[derive(Deserialize)]
struct RewardedAdRequest { idempotency_key: String }

/// Rewarded ad: +۱۰۰ شاهی, idempotent per key (replay = no-op).
async fn rewarded_ad(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<RewardedAdRequest>,
) -> Response {
    let Some(user_id) = bearer_user(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    let key = req.idempotency_key.trim();
    if key.len() < 8 || key.len() > 128 {
        return (StatusCode::BAD_REQUEST, "invalid idempotency_key").into_response();
    }
    // Daily cap: at most ۵ rewarded credits per UTC day.
    let day = crate::repo::now_unix() / 86_400;
    let ledger = state.wallets.ledger(user_id).await.unwrap_or_default();
    let today = ledger.iter().filter(|e| e.reason == "rewarded_ad" && e.created_at / 86_400 == day).count();
    let reference = format!("rewarded_ad:{key}");
    let already = ledger.iter().any(|e| e.reference.as_deref() == Some(reference.as_str()));
    if !already && today >= 5 {
        return (StatusCode::TOO_MANY_REQUESTS, Json(serde_json::json!({"error":"daily_cap","message_fa":"سهمیه امروز تبلیغ تموم شده"}))).into_response();
    }
    match state.wallets.credit(user_id, 100, "rewarded_ad", Some(&reference)).await {
        Ok(balance) => Json(serde_json::json!({"balance_shahi": balance})).into_response(),
        Err(err) => { tracing::error!(%err, "rewarded ad credit failed"); (StatusCode::INTERNAL_SERVER_ERROR, "wallet failed").into_response() }
    }
}

fn valid_email(email: &str) -> Option<String> {
    let e = email.trim().to_lowercase();
    let (local, domain) = e.split_once('@')?;
    if local.is_empty() || local.len() > 64 || !domain.contains('.')
        || domain.starts_with('.') || domain.ends_with('.')
        || e.chars().any(|c| c.is_whitespace() || c.is_control()) || e.len() > 254 {
        return None;
    }
    Some(e)
}

fn code_hash(secret: &str, email: &str, code: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    secret.hash(&mut h); email.hash(&mut h); code.hash(&mut h);
    h.finish()
}

#[derive(Deserialize)]
struct EmailRequest { email: String }

async fn email_request(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(req): Json<EmailRequest>,
) -> Response {
    if !state.ip_limiter.check(&addr.ip().to_string()) {
        return (StatusCode::TOO_MANY_REQUESTS, Json(serde_json::json!({"error":"rate_limited","message_fa":"یه کم صبر کن و دوباره تلاش کن"}))).into_response();
    }
    let Some(email) = valid_email(&req.email) else {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error":"invalid_email","message_fa":"ایمیل درست نیست"}))).into_response();
    };
    let (Some(host), Some(from)) = (state.config.smtp_host.clone(), state.config.smtp_from.clone()) else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"error":"smtp_not_configured","message_fa":"ورود با ایمیل هنوز فعال نیست؛ با گوگل یا مهمان وارد شو"}))).into_response();
    };
    let now = crate::repo::now_unix();
    {
        let codes = state.email_codes.lock().expect("email codes");
        if let Some((_, _, _, last)) = codes.get(&email) {
            if now - last < 60 {
                return (StatusCode::TOO_MANY_REQUESTS, Json(serde_json::json!({"error":"rate_limited","message_fa":"کد تازه فرستاده شد؛ یه دقیقه صبر کن"}))).into_response();
            }
        }
    }
    let code = format!("{:06}", rand::thread_rng().gen_range(0..1_000_000));
    // Send first; only store the code if SMTP accepted it.
    let sent = send_code_email(&state.config, &host, &from, &email, &code).await;
    if let Err(err) = sent {
        tracing::error!(%err, "email code send failed");
        return (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error":"smtp_failed","message_fa":"کد فرستاده نشد؛ دوباره تلاش کن"}))).into_response();
    }
    state.email_codes.lock().expect("email codes").insert(
        email.clone(),
        (code_hash(&state.config.jwt_secret, &email, &code), now + 600, 0, now),
    );
    Json(serde_json::json!({"ok": true, "message_fa": "کد به ایمیلت فرستاده شد"})).into_response()
}

async fn send_code_email(
    config: &ServerConfig, host: &str, from: &str, to: &str, code: &str,
) -> Result<(), String> {
    use lettre::transport::smtp::authentication::Credentials;
    use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
    let email = Message::builder()
        .from(from.parse().map_err(|e| format!("from: {e}"))?)
        .to(to.parse().map_err(|e| format!("to: {e}"))?)
        .subject("کد ورود حکم شاه")
        .body(format!("کد ورودت به حکم شاه: {code}\nاین کد ۱۰ دقیقه کار می‌کنه."))
        .map_err(|e| e.to_string())?;
    let mut builder = AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host)
        .map_err(|e| e.to_string())?
        .port(config.smtp_port)
        .timeout(Some(std::time::Duration::from_secs(10)));
    if let (Some(user), Some(pass)) = (&config.smtp_user, &config.smtp_pass) {
        builder = builder.credentials(Credentials::new(user.clone(), pass.clone()));
    }
    builder.build().send(email).await.map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(Deserialize)]
struct EmailVerify {
    email: String,
    code: String,
    display_name: Option<String>,
    device_id: Option<String>,
}

async fn email_verify(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<EmailVerify>,
) -> Response {
    if !state.ip_limiter.check(&addr.ip().to_string()) {
        return (StatusCode::TOO_MANY_REQUESTS, Json(serde_json::json!({"error":"rate_limited","message_fa":"یه کم صبر کن و دوباره تلاش کن"}))).into_response();
    }
    let Some(email) = valid_email(&req.email) else {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error":"invalid_email","message_fa":"ایمیل درست نیست"}))).into_response();
    };
    let now = crate::repo::now_unix();
    let ok = {
        let mut codes = state.email_codes.lock().expect("email codes");
        match codes.get_mut(&email) {
            Some((hash, expiry, attempts, _)) => {
                *attempts += 1;
                let good = *expiry >= now && *attempts <= 5
                    && *hash == code_hash(&state.config.jwt_secret, &email, req.code.trim());
                if good || *attempts > 5 { codes.remove(&email); }
                good
            }
            None => false,
        }
    };
    if !ok {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error":"bad_code","message_fa":"کد درست نیست یا وقتش گذشته"}))).into_response();
    }
    let name = req.display_name.as_deref().and_then(validate_display_name)
        .unwrap_or_else(|| email.split('@').next().unwrap_or("بازیکن").to_string());
    let device_id = valid_device_id(req.device_id.as_deref());
    let link_user = match bearer_claims(&state, &headers) {
        Some(claims) => state.users.get_user(claims.sub).await.ok().flatten(),
        None => match &device_id {
            Some(device) => state.users.find_device_user(device).await.ok().flatten(),
            None => None,
        },
    };
    let identity_user = state.users.find_email_user(&email).await.ok().flatten();
    match resolve_linked_account(
        &state, identity_user, None, link_user,
        None, Some(&email), device_id.as_deref(), &name,
    ).await {
        Ok(user) => match issue_token(&state.config.jwt_secret, &user, state.config.jwt_ttl) {
            Ok(token) => {
                // Owner 2026-12-28 «ثبت نام با ایمیل رو هم فعال
                // کنیم»: same auto-username as Google, derived
                // from the email prefix, numbered if taken,
                // prefilled for one-tap confirm (not claimed yet).
                let suggested = if user.username.is_none() {
                    let base = crate::auth::derive_username_base(None, Some(&email));
                    let mut found = None;
                    for n in 1..=999u32 {
                        let cand = crate::auth::username_candidate(&base, n);
                        match state.users.username_taken(&cand, Some(user.id)).await {
                            Ok(false) => { found = Some(cand); break; }
                            Ok(true) => continue,
                            Err(_) => break,
                        }
                    }
                    found
                } else { None };
                Json(serde_json::json!({
                "user_id": user.id, "display_name": user.display_name,
                "username": user.username, "suggested_username": suggested,
                "avatar_id": normalize_player_avatar(user.avatar_id),
                "needs_username": user.username.is_none(), "token": token,
            })).into_response()
            }
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "auth failed").into_response(),
        },
        Err(err) => {
            tracing::error!(%err, "email login failed");
            state.log_server_error("email_login", &format!("email login failed: {err}"));
            (StatusCode::INTERNAL_SERVER_ERROR, "auth failed").into_response()
        }
    }
}

#[derive(Deserialize)]
struct GoogleLoginRequest {
    id_token: String,
    device_id: Option<String>,
}

/// Google sign-in: verify ID token (JWKS + audience), register or
/// load the user keyed by Google `sub`, issue the game JWT.
/// Response adds `needs_username` for the first-login username pick.
async fn google_login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<GoogleLoginRequest>,
) -> Response {
    if !state.ip_limiter.check(&addr.ip().to_string()) {
        return (StatusCode::TOO_MANY_REQUESTS, "rate_limited").into_response();
    }
    let Some(client_id) = state.config.google_client_id.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "google_not_configured",
                "message_fa": "ورود با گوگل هنوز فعال نشده",
            })),
        )
            .into_response();
    };
    let jwks = match crate::auth::fetch_google_jwks().await {
        Ok(jwks) => jwks,
        Err(err) => {
            tracing::error!(%err, "google jwks fetch failed");
            return (StatusCode::BAD_GATEWAY, "auth failed").into_response();
        }
    };
    let claims = match crate::auth::verify_google_id_token(&req.id_token, &jwks, &client_id) {
        Ok(claims) => claims,
        Err(_) => return (StatusCode::UNAUTHORIZED, "invalid google token").into_response(),
    };
    let name = claims
        .name
        .as_deref()
        .and_then(validate_display_name)
        .unwrap_or_else(|| "بازیکن".into());
    let device_id = valid_device_id(req.device_id.as_deref());
    let link_user = match bearer_claims(&state, &headers) {
        Some(bearer) => state.users.get_user(bearer.sub).await.ok().flatten(),
        None => match &device_id {
            Some(device) => state.users.find_device_user(device).await.ok().flatten(),
            None => None,
        },
    };
    let identity_user = state.users.find_google_user(&claims.sub).await.ok().flatten();
    let email_user = match claims.email.as_deref() {
        Some(email) => state.users.find_email_user(email).await.ok().flatten(),
        None => None,
    };
    match resolve_linked_account(
        &state, identity_user, email_user, link_user,
        Some(&claims.sub), claims.email.as_deref(), device_id.as_deref(), &name,
    ).await {
        Ok(user) => match issue_token(&state.config.jwt_secret, &user, state.config.jwt_ttl) {
            Ok(token) => {
                // Owner 2026-12-28 «خودکار از گوگل بگیر»: a new
                // Google user gets a ready-made unique username
                // derived from their Google name/email, prefilled
                // in the app for one-tap confirm (editable; not
                // claimed until they confirm, so no 30-day lock).
                let suggested = if user.username.is_none() {
                    let base = crate::auth::derive_username_base(
                        claims.name.as_deref(), claims.email.as_deref());
                    let mut found = None;
                    for n in 1..=999u32 {
                        let cand = crate::auth::username_candidate(&base, n);
                        match state.users.username_taken(&cand, Some(user.id)).await {
                            Ok(false) => { found = Some(cand); break; }
                            Ok(true) => continue,
                            Err(_) => break,
                        }
                    }
                    found
                } else { None };
                Json(serde_json::json!({
                "user_id": user.id,
                "display_name": user.display_name,
                "username": user.username,
                "suggested_username": suggested,
                "avatar_id": normalize_player_avatar(user.avatar_id),
                "needs_username": user.username.is_none(),
                "token": token,
            }))
            .into_response()
            }
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "auth failed").into_response(),
        },
        Err(err) => {
            tracing::error!(%err, "google login failed");
            state.log_server_error("google_login", &format!("google login failed: {err}"));
            (StatusCode::INTERNAL_SERVER_ERROR, "auth failed").into_response()
        }
    }
}

fn bearer_claims(state: &AppState, headers: &HeaderMap) -> Option<crate::auth::Claims> {
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))?;
    verify_token(&state.config.jwt_secret, token).ok()
}

#[derive(Deserialize)]
struct UsernameCheckQuery {
    name: String,
}

async fn check_username(
    State(state): State<Arc<AppState>>,
    Query(query): Query<UsernameCheckQuery>,
) -> Response {
    let Some(name) = crate::auth::validate_username(&query.name) else {
        return Json(serde_json::json!({
            "available": false,
            "reason": "invalid",
            "message_fa": "نام کاربری باید انگلیسی باشد: ۳ تا ۲۰ نویسه، فقط حروف انگلیسی، عدد، _ یا -",
        }))
        .into_response();
    };
    match state.users.username_taken(&name, None).await {
        Ok(false) => Json(serde_json::json!({ "available": true })).into_response(),
        Ok(true) => Json(serde_json::json!({
            "available": false,
            "reason": "taken",
            "suggestions": crate::auth::username_suggestions(&name),
        }))
        .into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "check failed").into_response(),
    }
}

#[derive(Deserialize)]
struct SetUsernameRequest {
    username: String,
    #[serde(default = "default_avatar")]
    avatar_id: i64,
}

fn default_avatar() -> i64 {
    0
}

/// پروفایل بازیکن (owner 2026-12-22): مردان ۱۰۱..۱۵۸، بانوان
/// ۲۰۱..۲۵۸؛ انتخاب نکرده یا پروفایل حذف‌شدهٔ قدیمی = ۰ (سیمرغ).
/// آواتارهای ۱..۱۲ فقط مال ربات‌ها هستند.
fn normalize_player_avatar(id: i64) -> i64 {
    if (101..=158).contains(&id) || (201..=258).contains(&id) {
        id
    } else {
        0
    }
}

#[derive(Deserialize)]
struct SetAvatarRequest {
    avatar_id: i64,
}

/// پروفایل انتخابی روی حساب ذخیره می‌شود تا روی هر دستگاهی
/// همان دیده شود.
async fn set_avatar(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<SetAvatarRequest>,
) -> Response {
    let Some(claims) = bearer_claims(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "missing token").into_response();
    };
    match state
        .users
        .set_avatar(claims.sub, normalize_player_avatar(req.avatar_id))
        .await
    {
        Ok(user) => Json(serde_json::json!({
            "user_id": user.id,
            "avatar_id": normalize_player_avatar(user.avatar_id),
        }))
        .into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "avatar failed").into_response(),
    }
}

/// First-login username pick (and later change, once per 30 days).
async fn set_username(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<SetUsernameRequest>,
) -> Response {
    let Some(claims) = bearer_claims(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, "missing token").into_response();
    };
    let Some(name) = crate::auth::validate_username(&req.username) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_username",
                "message_fa": "نام کاربری باید انگلیسی باشد: ۳ تا ۲۰ نویسه، فقط حروف انگلیسی، عدد، _ یا -",
            })),
        )
            .into_response();
    };
    match state
        .users
        .set_username(claims.sub, &name, normalize_player_avatar(req.avatar_id))
        .await
    {
        Ok(user) => Json(serde_json::json!({
            "user_id": user.id,
            "username": user.username,
            "avatar_id": normalize_player_avatar(user.avatar_id),
        }))
        .into_response(),
        Err(err) if err.0 == "username_taken" => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "username_taken",
                "message_fa": "این نام کاربری گرفته شده",
                "suggestions": crate::auth::username_suggestions(&name),
            })),
        )
            .into_response(),
        Err(err) if err.0 == "username_change_too_soon" => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "username_change_too_soon",
                "message_fa": "تغییر نام کاربری هر ۳۰ روز یک بار ممکن است",
            })),
        )
            .into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "set username failed").into_response(),
    }
}

#[derive(Deserialize)]
struct WsQuery {
    token: Option<String>,
}

async fn ws_upgrade(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(query): Query<WsQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string())
        .or(query.token);
    let Some(token) = token else {
        return (StatusCode::UNAUTHORIZED, "missing token").into_response();
    };
    let claims = match verify_token(&state.config.jwt_secret, &token) {
        Ok(claims) => claims,
        Err(_) => {
            // Distinct category so a JWT_SECRET mismatch between
            // the two servers is visible in the logs instead of
            // hiding inside generic disconnect rows.
            state.log_server_error("ws_auth", "websocket token rejected");
            return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
        }
    };
    // The user must exist (guest users are created at login).
    // A repository error (secondary server cannot reach the
    // primary) is NOT an auth failure: answering 401 made the
    // client bounce between servers; 503 lets it retry cleanly.
    match state.users.get_user(claims.sub).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            state.log_server_error("ws_auth", "websocket unknown user");
            return (StatusCode::UNAUTHORIZED, "unknown user").into_response();
        }
        Err(_) => {
            state.log_server_error("ws_auth", "websocket account lookup failed");
            return (StatusCode::SERVICE_UNAVAILABLE, "account unavailable")
                .into_response();
        }
    }
    if let Some(admin) = state.admin_repo() {
        if admin.admin_is_banned(claims.sub).await.unwrap_or(false) {
            return (StatusCode::FORBIDDEN, "banned").into_response();
        }
        let _ = admin.admin_touch_last_seen(claims.sub, crate::repo::now_unix()).await;
    }
    let ip = addr.ip().to_string();
    ws.on_upgrade(move |socket| handle_socket(state, socket, claims.sub, claims.name, ip))
}

async fn handle_socket(
    state: Arc<AppState>,
    socket: WebSocket,
    user_id: Uuid,
    display_name: String,
    ip: String,
) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<String>(256);
    // Protocol-level Pong replies travel on their own channel:
    // answering a Ping with a text frame does not satisfy the
    // client's ping deadline (OkHttp kills the socket), which
    // showed up as "sent ping but didn't receive pong" drops.
    let (pong_tx, mut pong_rx) = mpsc::channel::<Vec<u8>>(16);
    let forward = tokio::spawn(async move {
        // Server heartbeat: a protocol Ping every 20s keeps
        // proxies/NAT (Altare, nginx, mobile carriers) from
        // silently dropping an idle socket, and flushes the
        // queued automatic Pong replies. Without it an idle
        // connection looked connected but never delivered
        // (owner report 2026-12-14: unstable connection).
        let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
        heartbeat.tick().await;
        loop {
            tokio::select! {
                frame = rx.recv() => {
                    let Some(frame) = frame else { break };
                    if sink.send(Message::Text(frame.into())).await.is_err() {
                        break;
                    }
                }
                payload = pong_rx.recv() => {
                    let Some(payload) = payload else { break };
                    if sink
                        .send(Message::Pong(payload.into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                _ = heartbeat.tick() => {
                    if sink
                        .send(Message::Ping(Vec::<u8>::new().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    let send = |msg: &ServerMsg| {
        let _ = tx.try_send(msg.to_wire());
    };
    send(&ServerMsg::Welcome { user_id });
    state.register_online(user_id, &display_name, &tx);
    // Reconnect: reattach to an existing seat, if any.
    state.attach_existing_seat(user_id, &tx).await;
    // شاهی sync on every (re)connect: the server balance is
    // the source of truth, whatever the client cached offline.
    state.spawn_sync_wallet(user_id);

    loop {
        // Dead-socket detection: the client sends an app ping +
        // presence every 10s and answers our protocol Ping with
        // a Pong, so 25s of total silence means the phone's
        // route died half-open. Without this the seat looked
        // connected while the client was reconnecting (possibly
        // bouncing off the other server with a 401), the turn
        // clock kept running and the 15s lights burned to the
        // third-light ejection (owner 2026-12-27). Closing
        // here runs the normal disconnect path instead: match
        // pauses, 90s to return, no lights burned while absent.
        let frame = match tokio::time::timeout(Duration::from_secs(25), stream.next()).await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(_elapsed) => {
                state.log_server_warn(
                    "ws_disconnect",
                    "websocket silence timeout: no frame for 25s, treating as disconnect",
                );
                break;
            }
        };
        let frame = match frame {
            Ok(frame) => frame,
            Err(err) => {
                // Abnormal drop (not a clean Close frame). A
                // reset without handshake is the normal shape
                // of a phone losing its network / switching
                // apps, not a server fault: warn, throttled.
                let message = format!("websocket read error: {err}");
                if message.contains("Connection reset without closing handshake") {
                    state.log_server_warn("ws_disconnect", &message);
                } else {
                    state.log_server_error("ws_disconnect", &message);
                }
                break;
            }
        };
        match frame {
            Message::Text(text) => {
                if !state.user_limiter.check(&user_id.to_string()) || !state.ip_limiter.check(&ip) {
                    send(&ServerMsg::error(
                        "rate_limited",
                        "درخواست‌ها زیاد است، کمی صبر کن",
                    ));
                    continue;
                }
                // Stale socket (a reconnect replaced it): its
                // queued messages — actions included — must not
                // reach the healthy new seat.
                if !state.is_current_socket(user_id, &tx) {
                    continue;
                }
                match parse_client_msg(&text) {
                    Ok(msg) => {
                        state.dispatch(user_id, &display_name, &tx, msg).await;
                    }
                    Err(err) => send(&err.to_server_msg()),
                }
            }
            Message::Ping(payload) => {
                let _ = pong_tx.try_send(payload.to_vec());
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    // Only the current socket's drop is a disconnect. An old
    // socket finally closing after a reconnect must not
    // unregister the user or cut their healthy seat.
    if state.unregister_online(user_id, &tx) {
        state.handle_disconnect(user_id, &tx).await;
    }
    forward.abort();
}

impl AppState {
    /// Pushes the server-authoritative شاهی balance to the
    /// user's current socket. Fetched inside a per-user shard
    /// lock at send time, so frames can never arrive with a
    /// stale balance overwriting a newer one. On wallet error
    /// nothing is sent — a guessed 0 would desync the client.
    async fn sync_wallet(&self, user_id: Uuid) {
        let shard = (user_id.as_u128() % 16) as usize;
        let _guard = self.wallet_sync[shard].lock().await;
        match self.wallets.ledger(user_id).await {
            Ok(ledger) if ledger.is_empty() => {
                let _ = self
                    .wallets
                    .credit(user_id, 200, "starter", Some("starter"))
                    .await;
            }
            Ok(_) => {}
            Err(err) => {
                tracing::error!(%err, %user_id, "wallet sync ledger failed");
                self.log_server_error(
                    "wallet_sync",
                    &format!("wallet sync ledger failed: {err}"),
                );
                return;
            }
        }
        let balance = match self.wallets.balance(user_id).await {
            Ok(balance) => balance,
            Err(err) => {
                tracing::error!(%err, %user_id, "wallet sync balance failed");
                self.log_server_error(
                    "wallet_sync",
                    &format!("wallet sync balance failed: {err}"),
                );
                return;
            }
        };
        let tx = {
            let reg = self.registry.lock().expect("registry lock");
            reg.online.get(&user_id).map(|(_, tx)| tx.clone())
        };
        if let Some(tx) = tx {
            let _ = tx.try_send(
                ServerMsg::Wallet {
                    balance_shahi: balance,
                }
                .to_wire(),
            );
        }
    }

    fn spawn_sync_wallet(self: &Arc<Self>, user_id: Uuid) {
        let state = self.clone();
        tokio::spawn(async move {
            state.sync_wallet(user_id).await;
        });
    }

    /// Is `tx` the user's current (newest) socket? A replaced
    /// socket is stale: its messages and its eventual
    /// disconnect must not touch the healthy new connection.
    fn is_current_socket(&self, user_id: Uuid, tx: &mpsc::Sender<String>) -> bool {
        let reg = self.registry.lock().expect("registry lock");
        reg.online
            .get(&user_id)
            .map_or(false, |(_, current)| current.same_channel(tx))
    }

    /// On (re)connect: if the user holds a seat, reattach this socket.
    async fn attach_existing_seat(&self, user_id: Uuid, tx: &mpsc::Sender<String>) {
        enum Attach {
            Playing(mpsc::Sender<TableCmd>, u8, Option<Instant>),
            Waiting(Uuid),
            None,
        }
        let queue_state = {
            let mut reg = self.registry.lock().expect("registry lock");
            // Refresh queue socket if queued, and resend the
            // queue state: a reconnected waiting-room client
            // otherwise sits with no queue/room frame while the
            // bot-fill timer runs (owner 2026-12-18).
            reg.queued_users.get(&user_id).copied().and_then(|key| {
                let queue = reg.queues.get_mut(&key)?;
                let level = queue
                    .iter()
                    .find(|e| e.user_id == user_id)
                    .map(|e| e.bracket)?;
                for entry in queue.iter_mut() {
                    if entry.user_id == user_id {
                        entry.tx = tx.clone();
                    }
                }
                let waiting = queue.iter().filter(|e| e.bracket == level).count();
                Some(ServerMsg::QueueState {
                    game: key.0,
                    waiting,
                    player_count: key.1,
                })
            })
        };
        if let Some(msg) = queue_state {
            let _ = tx.try_send(msg.to_wire());
        }
        let attach = {
            let mut reg = self.registry.lock().expect("registry lock");
            match reg.user_seat.get(&user_id).copied() {
                Some((room_id, seat)) => match reg.rooms.get_mut(&room_id) {
                    Some(room) => {
                        // Always refresh the occupant socket: room
                        // broadcasts and the begin-match liveness
                        // check read it.
                        let away_since = match &mut room.seats[seat as usize] {
                            Occupant::Human {
                                tx: seat_tx,
                                away_since,
                                ..
                            } => {
                                *seat_tx = Some(tx.clone());
                                *away_since
                            }
                            _ => None,
                        };
                        match (room.status, room.table_tx.clone()) {
                            (RoomStatus::Playing, Some(table_tx)) => {
                                Attach::Playing(table_tx, seat, away_since)
                            }
                            // Playing but no table yet: begin_match
                            // is in its wallet phase. Reattach as
                            // waiting — the start-moment liveness
                            // check then seats this live socket
                            // instead of the dropped one.
                            _ => Attach::Waiting(room_id),
                        }
                    }
                    None => Attach::None,
                },
                None => Attach::None,
            }
        };
        match attach {
            Attach::Playing(table_tx, seat, away_since) => {
                let _ = table_tx
                    .send(TableCmd::Connect {
                        seat,
                        tx: tx.clone(),
                        away_since,
                    })
                    .await;
            }
            Attach::Waiting(room_id) => self.broadcast_room_state(room_id),
            Attach::None => {}
        }
    }

    /// Current-socket disconnect (stale sockets never reach
    /// here). Queued users keep their queue entry for a
    /// reconnect, but form_quick_match prunes entries whose
    /// socket is no longer the online one, so a queue drop can
    /// never seat a dead player.
    async fn handle_disconnect(&self, user_id: Uuid, tx: &mpsc::Sender<String>) {
        enum Gone {
            Playing(mpsc::Sender<TableCmd>, u8),
            Waiting(Uuid),
            None,
        }
        let gone = {
            let mut reg = self.registry.lock().expect("registry lock");
            match reg.user_seat.get(&user_id).copied() {
                Some((room_id, seat)) => match reg.rooms.get_mut(&room_id) {
                    Some(room) if room.status == RoomStatus::Playing => {
                        if let Occupant::Human { tx: seat_tx, .. } =
                            &mut room.seats[seat as usize]
                        {
                            *seat_tx = None;
                        }
                        match room.table_tx.clone() {
                            Some(table_tx) => Gone::Playing(table_tx, seat),
                            // Start moment: begin_match is in its
                            // wallet phase and will see this seat
                            // offline at its liveness check — the
                            // match will not start on a dead seat.
                            None => Gone::None,
                        }
                    }
                    Some(room) => {
                        // Waiting room: free the seat. If the host left,
                        // close the room and free everyone — and tell
                        // the remaining members, or they sit in the
                        // waiting room forever with no error.
                        if room.host == user_id {
                            let members: Vec<Uuid> = room
                                .seats
                                .iter()
                                .filter_map(|o| match o {
                                    Occupant::Human { user_id, .. } => Some(*user_id),
                                    _ => None,
                                })
                                .collect();
                            let notify: Vec<mpsc::Sender<String>> = room
                                .seats
                                .iter()
                                .filter_map(|o| match o {
                                    Occupant::Human {
                                        user_id: member,
                                        tx: Some(tx),
                                        ..
                                    } if *member != user_id => Some(tx.clone()),
                                    _ => None,
                                })
                                .collect();
                            let code = room.code.clone();
                            // Drop the room borrow before touching the
                            // rest of the registry.
                            let _ = room;
                            for member in members {
                                reg.user_seat.remove(&member);
                            }
                            if let Some(code) = code {
                                reg.code_to_room.remove(&code);
                            }
                            reg.rooms.remove(&room_id);
                            let wire = ServerMsg::error(
                                "host_left",
                                "میزبان اتاق را ترک کرد؛ اتاق بسته شد",
                            )
                            .to_wire();
                            for tx in notify {
                                let _ = tx.try_send(wire.clone());
                            }
                            Gone::None
                        } else {
                            room.seats[seat as usize] = Occupant::Empty;
                            let _ = room;
                            reg.user_seat.remove(&user_id);
                            Gone::Waiting(room_id)
                        }
                    }
                    None => Gone::None,
                },
                None => Gone::None,
            }
        };
        match gone {
            Gone::Playing(table_tx, seat) => {
                let _ = table_tx
                    .send(TableCmd::Disconnect {
                        seat,
                        tx: tx.clone(),
                    })
                    .await;
            }
            Gone::Waiting(room_id) => self.broadcast_room_state(room_id),
            Gone::None => {}
        }
    }

    async fn dispatch(
        self: &Arc<Self>,
        user_id: Uuid,
        display_name: &str,
        tx: &mpsc::Sender<String>,
        msg: ClientMsg,
    ) {
        let result = match msg {
            ClientMsg::Ping => {
                let _ = tx.try_send(ServerMsg::Pong.to_wire());
                Ok(())
            }
            ClientMsg::CreateRoom {
                game,
                rules,
                bot_fill,
                bot_fill_timeout_ms,
                turn_timeout_ms,
            } => {
                self.create_room(
                    user_id,
                    display_name,
                    tx,
                    game,
                    rules,
                    bot_fill,
                    bot_fill_timeout_ms,
                    turn_timeout_ms,
                )
                .await
            }
            ClientMsg::JoinRoom { code } => self.join_room(user_id, display_name, tx, &code).await,
            ClientMsg::QuickMatch {
                game,
                rules,
                bot_fill_timeout_ms,
                turn_timeout_ms,
            } => {
                self.quick_match(
                    user_id,
                    display_name,
                    tx,
                    game,
                    rules,
                    bot_fill_timeout_ms,
                    turn_timeout_ms,
                )
                .await
            }
            ClientMsg::LeaveQueue => {
                self.leave_queue(user_id);
                Ok(())
            }
            ClientMsg::StartRoom => self.start_room(user_id).await,
            ClientMsg::LeaveRoom => self.leave_room(user_id, tx).await,
            ClientMsg::Presence { away } => self.presence(user_id, tx, away).await,
            ClientMsg::Action { seq, action } => self.forward_action(user_id, tx, seq, action).await,
            ClientMsg::Resync => self.resync(user_id, tx).await,
            ClientMsg::Chat { text } => self.chat(user_id, display_name, tx, "text", text, None).await,
            ClientMsg::QuickChat { phrase_id } => match crate::chat::quick_phrase(&phrase_id) {
                Some(text) => {
                    self.chat(
                        user_id,
                        display_name,
                        tx,
                        "quick",
                        text.to_string(),
                        Some(phrase_id),
                    )
                    .await
                }
                None => Err(ProtocolError::new(
                    "malformed_message",
                    "پیام آماده نامعتبر است",
                )),
            },
            ClientMsg::Mute { seat, muted } => self.mute(user_id, tx, seat, muted).await,
            ClientMsg::Report { seat, reason } => self.report(user_id, seat, reason).await,
            ClientMsg::LobbyJoin => self.lobby_join(user_id).await,
            ClientMsg::LobbyLeave => {
                self.lobby_leave(user_id);
                Ok(())
            }
            ClientMsg::LobbyChat { text } => self.lobby_chat(user_id, display_name, text).await,
            ClientMsg::LobbyMute {
                user_id: target,
                muted,
            } => {
                self.lobby_mute(user_id, target, muted);
                Ok(())
            }
            ClientMsg::LobbyReport {
                user_id: target,
                reason,
            } => self.lobby_report(user_id, target, reason).await,
            ClientMsg::FriendRequest { user_id: target } => {
                self.friend_request(user_id, display_name, target)
            }
            ClientMsg::FriendAccept { user_id: target } => {
                self.friend_accept(user_id, target);
                Ok(())
            }
            ClientMsg::FriendDecline { user_id: target } => {
                self.friend_decline(user_id, target);
                Ok(())
            }
            ClientMsg::FriendList => {
                self.send_friend_list(user_id);
                Ok(())
            }
            ClientMsg::LobbyInvite {
                game,
                rules,
                table_theme,
            } => {
                self.lobby_invite(user_id, display_name, tx, game, rules, table_theme)
                    .await
            }
            ClientMsg::GameInvite { user_id: target } => {
                self.game_invite(user_id, display_name, target)
            }
        };
        if let Err(err) = result {
            let _ = tx.try_send(err.to_server_msg().to_wire());
        }
    }

    // ---- public lobby chat + friends ----

    fn register_online(&self, user_id: Uuid, display_name: &str, tx: &mpsc::Sender<String>) {
        {
            let mut reg = self.registry.lock().expect("registry lock");
            reg.online
                .insert(user_id, (display_name.to_string(), tx.clone()));
            reg.names.insert(user_id, display_name.to_string());
        }
        // Keep the public-chat online count live even when the new
        // connection never opens the lobby.
        self.broadcast_lobby_presence();
    }

    /// Removes the online entry only if `tx` is still the
    /// current socket. Returns whether this was the live
    /// connection (and therefore a real disconnect).
    fn unregister_online(&self, user_id: Uuid, tx: &mpsc::Sender<String>) -> bool {
        {
            let mut reg = self.registry.lock().expect("registry lock");
            let current = reg
                .online
                .get(&user_id)
                .map_or(false, |(_, current)| current.same_channel(tx));
            if !current {
                return false;
            }
            reg.online.remove(&user_id);
            reg.lobby_members.remove(&user_id);
        }
        self.broadcast_lobby_presence();
        true
    }

    fn public_user(reg: &Registry, user_id: Uuid) -> PublicUser {
        // Personas resolve to their fixed username/presence so a
        // friend request to one reads exactly like a request to
        // a human player (add-friend button, owner 2026-12-21) —
        // never a placeholder name that would give the bot away.
        if let Some(idx) = crate::personas::persona_index_for_user_id(user_id) {
            return PublicUser {
                user_id,
                display_name: crate::personas::persona(idx).username.to_string(),
                online: crate::personas::online_personas(crate::personas::now_unix())
                    .contains(&idx),
            };
        }
        PublicUser {
            user_id,
            display_name: reg
                .names
                .get(&user_id)
                .cloned()
                .unwrap_or_else(|| "بازیکن".into()),
            online: reg.online.contains_key(&user_id),
        }
    }

    fn broadcast_lobby_presence(&self) {
        let (users, online_count, targets) = {
            let reg = self.registry.lock().expect("registry lock");
            // Rotating persona presence (owner 2026-12-16):
            // only personas in their online hours right now are
            // shown, and the count moves with them — never all
            // 50, never a fixed or inflated number.
            let present = crate::personas::online_personas(crate::personas::now_unix());
            let online_count = reg.online.len() + present.len();
            let mut users: Vec<PublicUser> = reg
                .lobby_members
                .iter()
                .map(|id| Self::public_user(&reg, *id))
                .collect();
            users.extend(present.iter().map(|&idx| PublicUser {
                user_id: crate::personas::persona_user_id(idx),
                display_name: crate::personas::persona(idx).username.to_string(),
                online: true,
            }));
            let targets: Vec<mpsc::Sender<String>> = reg
                .lobby_members
                .iter()
                .filter_map(|id| reg.online.get(id).map(|(_, tx)| tx.clone()))
                .collect();
            (users, online_count, targets)
        };
        let wire = ServerMsg::LobbyPresence {
            users,
            online_count,
        }
        .to_wire();
        for tx in targets {
            let _ = tx.try_send(wire.clone());
        }
    }

    fn push_lobby_history(reg: &mut Registry, item: LobbyHistoryItem) {
        reg.lobby_history.push_back(item);
        while reg.lobby_history.len() > 50 {
            reg.lobby_history.pop_front();
        }
    }

    /// Public chat (owner 2026-12-27): open again, gated by
    /// player level. Below level 3 chat is fully locked (no read, no send); joining/reading, posting
    /// and lobby invites need level >= 3, enforced here on the
    /// server so an old/modified client cannot bypass it.
    fn require_public_chat_open(&self) -> Result<(), ProtocolError> {
        if self.config.public_chat_enabled {
            Ok(())
        } else {
            Err(ProtocolError::new(
                "public_chat_closed",
                "گفتگوی عمومی فعلاً بسته‌ست",
            ))
        }
    }

    async fn require_chat_level(&self, user_id: Uuid) -> Result<(), ProtocolError> {
        if self.level_for_user(user_id).await >= 3 {
            Ok(())
        } else {
            Err(ProtocolError::new(
                "chat_level_required",
                "گفتگو از سطح ۳ باز می‌شه؛ بازی کن تا سطحت بالا بره",
            ))
        }
    }

    async fn lobby_join(&self, user_id: Uuid) -> Result<(), ProtocolError> {
        self.require_public_chat_open()?;
        // Below level 3: no history, no live messages, no entry.
        self.require_chat_level(user_id).await?;
        let (history, target) = {
            let mut reg = self.registry.lock().expect("registry lock");
            reg.lobby_members.insert(user_id);
            let muted = reg.lobby_muted.get(&user_id).cloned().unwrap_or_default();
            let history: Vec<String> = reg
                .lobby_history
                .iter()
                .filter(|item| !muted.contains(&item.sender()))
                .map(|item| item.to_wire_history())
                .collect();
            let target = reg.online.get(&user_id).map(|(_, tx)| tx.clone());
            (history, target)
        };
        // Resync: replay recent messages to the (re)joining user
        // only. Clients dedupe by message id, so returning from
        // another app shows what was missed without duplicates.
        if let Some(tx) = target {
            for wire in history {
                let _ = tx.try_send(wire);
            }
        }
        self.broadcast_lobby_presence();
        Ok(())
    }

    fn lobby_leave(&self, user_id: Uuid) {
        {
            let mut reg = self.registry.lock().expect("registry lock");
            reg.lobby_members.remove(&user_id);
        }
        self.broadcast_lobby_presence();
    }

    /// Public-lobby activity needs a registered English
    /// username (owner 2026-12-16) — enforced server-side so
    /// it cannot be bypassed by an old/modified client.
    async fn require_username(&self, user_id: Uuid) -> Result<(), ProtocolError> {
        let user = self.users.get_user(user_id).await.ok().flatten();
        if user.and_then(|u| u.username).is_none() {
            return Err(ProtocolError::new(
                "username_required",
                "اول یه نام کاربری انگلیسی انتخاب کن، بعد بیا توی گفتگوی عمومی حرف بزن و دعوت بفرست",
            ));
        }
        Ok(())
    }

    async fn lobby_chat(
        self: &Arc<Self>,
        user_id: Uuid,
        display_name: &str,
        text: String,
    ) -> Result<(), ProtocolError> {
        self.require_public_chat_open()?;
        self.require_username(user_id).await?;
        self.require_chat_level(user_id).await?;
        if let Some(wait) = self.lobby_limiter.check_wait(&user_id.to_string()) {
            return Err(ProtocolError::new(
                "rate_limited",
                format!("برای پیام بعدی {wait} ثانیه صبر کن"),
            ));
        }
        let text = crate::chat::sanitize_chat(&text)
            .ok_or_else(|| ProtocolError::new("malformed_message", "پیام نامعتبر است"))?;
        {
            let reg = self.registry.lock().expect("registry lock");
            if !reg.lobby_members.contains(&user_id) {
                return Err(ProtocolError::new("not_in_lobby", "اول وارد گفتگوی عمومی شو"));
            }
        }
        // Shared public chat (phase 3): one UUID per message on
        // both servers; stored locally, relayed to the primary
        // (secondary) or pulled by it (primary). During an
        // outage the message queues in the outbox.
        let msg = ChatSyncMessage {
            uuid: Uuid::new_v4(),
            user_id,
            display_name: display_name.to_string(),
            text: text.clone(),
            created_at: crate::repo::now_unix(),
        };
        let id = self.record_chat_message(&msg, true).await;
        // Personas answer only a real user's message (owner
        // 2026-12-19): never on their own, never an invite, and
        // only one or two of them, spaced naturally — never all
        // together. The first answers after a few seconds; a
        // second sometimes follows later with a short reaction.
        let present = crate::personas::online_personas(crate::personas::now_unix());
        if !present.is_empty() {
            let first = present[(id as usize * 3 + 1) % present.len()];
            let reply = crate::personas::reply_for(&text, id).to_string();
            let state = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(
                    4 + (id.wrapping_mul(97) % 7),
                ))
                .await;
                state.post_persona_chat(first, &reply);
            });
            if present.len() > 1 && (id.wrapping_mul(2654435761) % 100) < 35 {
                let mut second =
                    present[(id as usize * 5 + 2) % present.len()];
                if second == first {
                    second = present[(id as usize * 5 + 3) % present.len()];
                }
                if second != first {
                    let reaction =
                        crate::personas::pick_reaction(id ^ 0xbeef).to_string();
                    let state = self.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(
                            13 + (id.wrapping_mul(57) % 10),
                        ))
                        .await;
                        state.post_persona_chat(second, &reaction);
                    });
                }
            }
        }
        Ok(())
    }

    /// Creates a waiting room for the sender and invites everyone
    /// in the public lobby to join it with one tap. Same 30s
    /// cooldown as lobby messages, so invites cannot spam.
    async fn lobby_invite(
        self: &Arc<Self>,
        user_id: Uuid,
        display_name: &str,
        tx: &mpsc::Sender<String>,
        game: GameKind,
        rules: Option<serde_json::Value>,
        table_theme: Option<String>,
    ) -> Result<(), ProtocolError> {
        self.require_public_chat_open()?;
        self.require_username(user_id).await?;
        self.require_chat_level(user_id).await?;
        // Only the shipped table themes may ride an invite.
        let table_theme = valid_invite_table_theme(table_theme)?;
        if let Some(wait) = self.lobby_invite_limiter.check_wait(&user_id.to_string()) {
            return Err(ProtocolError::new(
                "rate_limited",
                format!("برای فراخوان بعدی {wait} ثانیه صبر کن"),
            ));
        }
        self.create_room(user_id, display_name, tx, game, rules, Some(true), None, None)
            .await?;
        let from = PublicUser {
            user_id,
            display_name: display_name.to_string(),
            online: true,
        };
        let (id, code, player_count, target_points, stake_entry, targets) = {
            let mut reg = self.registry.lock().expect("registry lock");
            let (room_id, _) = reg
                .user_seat
                .get(&user_id)
                .copied()
                .ok_or_else(|| ProtocolError::new("not_in_room", "سر هیچ میزی نیستی"))?;
            if let Some(room) = reg.rooms.get_mut(&room_id) {
                room.table_theme = table_theme.clone();
            }
            let (code, player_count, target_points, stake_entry) = reg
                .rooms
                .get(&room_id)
                .map(|r| {
                    (
                        r.code.clone(),
                        r.rules.player_count(),
                        r.rules.target_points(),
                        r.rules.stake_entry(),
                    )
                })
                .and_then(|(code, pc, tp, se)| code.map(|c| (c, pc, tp, se)))
                .ok_or_else(|| ProtocolError::new("no_room_code", "نشانه سرا ساخته نشد"))?;
            reg.lobby_next_id += 1;
            let id = reg.lobby_next_id;
            Self::push_lobby_history(
                &mut reg,
                LobbyHistoryItem::Invite {
                    id,
                    from: from.clone(),
                    code: code.clone(),
                    game,
                    player_count,
                    table_theme: table_theme.clone(),
                    target_points,
                    stake_entry,
                },
            );
            let targets = reg
                .lobby_members
                .iter()
                .filter(|id| **id != user_id)
                .filter(|id| {
                    !reg.lobby_muted
                        .get(id)
                        .map(|m| m.contains(&user_id))
                        .unwrap_or(false)
                })
                .filter_map(|id| reg.online.get(id).map(|(_, t)| t.clone()))
                .collect::<Vec<_>>();
            (id, code, player_count, target_points, stake_entry, targets)
        };
        let wire = ServerMsg::LobbyInvite {
            id,
            from,
            code,
            game,
            player_count,
            table_theme,
            target_points,
            stake_entry,
            stake_prize: stake_entry * 2,
        }
        .to_wire();
        for t in targets {
            let _ = t.try_send(wire.clone());
        }
        Ok(())
    }

    fn lobby_mute(&self, user_id: Uuid, target: Uuid, muted: bool) {
        let mut reg = self.registry.lock().expect("registry lock");
        let entry = reg.lobby_muted.entry(user_id).or_default();
        if muted {
            entry.insert(target);
        } else {
            entry.remove(&target);
        }
    }

    async fn lobby_report(
        &self,
        user_id: Uuid,
        target: Uuid,
        reason: Option<String>,
    ) -> Result<(), ProtocolError> {
        let record = ReportRecord {
            id: Uuid::new_v4(),
            reporter_user_id: user_id,
            reported_user_id: Some(target),
            room_id: None,
            reason,
            created_at: crate::repo::now_unix(),
        };
        let _ = self.moderation.save_report(&record).await;
        let tx = {
            let reg = self.registry.lock().expect("registry lock");
            reg.online.get(&user_id).map(|(_, tx)| tx.clone())
        };
        if let Some(tx) = tx {
            let _ = tx.try_send(ServerMsg::ReportAck.to_wire());
        }
        Ok(())
    }

    fn friend_pair(a: Uuid, b: Uuid) -> (Uuid, Uuid) {
        if a < b {
            (a, b)
        } else {
            (b, a)
        }
    }

    fn friend_request(
        self: &Arc<Self>,
        user_id: Uuid,
        display_name: &str,
        target: Uuid,
    ) -> Result<(), ProtocolError> {
        if target == user_id {
            return Err(ProtocolError::malformed());
        }
        let notify = {
            let mut reg = self.registry.lock().expect("registry lock");
            if reg
                .friendships
                .contains(&Self::friend_pair(user_id, target))
            {
                return Err(ProtocolError::new("already_friends", "همین حالا دوست هستید"));
            }
            // Mutual request = accept.
            if reg.friend_requests.remove(&(target, user_id)) {
                reg.friendships.insert(Self::friend_pair(user_id, target));
                None
            } else {
                reg.friend_requests.insert((user_id, target));
                reg.online.get(&target).map(|(_, tx)| tx.clone())
            }
        };
        if let Some(tx) = notify {
            let _ = tx.try_send(
                ServerMsg::FriendRequestReceived {
                    from: PublicUser {
                        user_id,
                        display_name: display_name.to_string(),
                        online: true,
                    },
                }
                .to_wire(),
            );
        }
        self.send_friend_list(user_id);
        self.send_friend_list(target);
        // A persona target accepts after a natural human delay
        // (add-friend button, owner 2026-12-21): the request sits
        // pending like a real player's, then the friendship forms
        // and the requester's friend list refreshes. No bot sign
        // anywhere; if the request was withdrawn meanwhile, the
        // accept simply does nothing.
        if crate::personas::persona_index_for_user_id(target).is_some() {
            let app = Arc::clone(self);
            let seed = user_id.as_u128() ^ target.as_u128();
            let delay_secs = 90 + (seed % 331) as u64; // 90..=420s
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;
                let accepted = {
                    let mut reg = app.registry.lock().expect("registry lock");
                    if reg.friend_requests.remove(&(user_id, target)) {
                        reg.friendships
                            .insert(Self::friend_pair(user_id, target));
                        true
                    } else {
                        false
                    }
                };
                if accepted {
                    app.send_friend_list(user_id);
                }
            });
        }
        Ok(())
    }

    fn friend_accept(&self, user_id: Uuid, target: Uuid) {
        {
            let mut reg = self.registry.lock().expect("registry lock");
            if reg.friend_requests.remove(&(target, user_id)) {
                reg.friendships.insert(Self::friend_pair(user_id, target));
            }
        }
        self.send_friend_list(user_id);
        self.send_friend_list(target);
    }

    fn friend_decline(&self, user_id: Uuid, target: Uuid) {
        {
            let mut reg = self.registry.lock().expect("registry lock");
            reg.friend_requests.remove(&(target, user_id));
            reg.friend_requests.remove(&(user_id, target));
        }
        self.send_friend_list(user_id);
        self.send_friend_list(target);
    }

    fn send_friend_list(&self, user_id: Uuid) {
        let (msg, tx) = {
            let reg = self.registry.lock().expect("registry lock");
            let friends = reg
                .friendships
                .iter()
                .filter(|(a, b)| *a == user_id || *b == user_id)
                .map(|(a, b)| Self::public_user(&reg, if *a == user_id { *b } else { *a }))
                .collect();
            let incoming = reg
                .friend_requests
                .iter()
                .filter(|(_, to)| *to == user_id)
                .map(|(from, _)| Self::public_user(&reg, *from))
                .collect();
            let outgoing = reg
                .friend_requests
                .iter()
                .filter(|(from, _)| *from == user_id)
                .map(|(_, to)| Self::public_user(&reg, *to))
                .collect();
            (
                ServerMsg::FriendList {
                    friends,
                    incoming,
                    outgoing,
                },
                reg.online.get(&user_id).map(|(_, tx)| tx.clone()),
            )
        };
        if let Some(tx) = tx {
            let _ = tx.try_send(msg.to_wire());
        }
    }

    fn game_invite(
        &self,
        user_id: Uuid,
        display_name: &str,
        target: Uuid,
    ) -> Result<(), ProtocolError> {
        let (code, tx) = {
            let reg = self.registry.lock().expect("registry lock");
            let code = reg
                .user_seat
                .get(&user_id)
                .and_then(|(room_id, _)| reg.rooms.get(room_id))
                .and_then(|room| room.code.clone())
                .ok_or_else(|| {
                    ProtocolError::new("no_room_code", "اول یک اتاق خصوصی بساز، بعد دعوت کن")
                })?;
            let tx = reg.online.get(&target).map(|(_, tx)| tx.clone());
            (code, tx)
        };
        match tx {
            Some(tx) => {
                let _ = tx.try_send(
                    ServerMsg::GameInvite {
                        from: PublicUser {
                            user_id,
                            display_name: display_name.to_string(),
                            online: true,
                        },
                        code,
                    }
                    .to_wire(),
                );
                Ok(())
            }
            None => Err(ProtocolError::new("user_offline", "این بازیکن آنلاین نیست")),
        }
    }

    fn ensure_free(&self, reg: &mut Registry, user_id: Uuid) -> Result<(), ProtocolError> {
        clean_stale_seat(reg, user_id);
        if reg.user_seat.contains_key(&user_id) || reg.queued_users.contains_key(&user_id) {
            return Err(ProtocolError::new(
                "already_in_room",
                "همین حالا سر یک میز هستی",
            ));
        }
        Ok(())
    }

    /// A human's display level from the authoritative rating
    /// (seat frame ⭐ beside every name, owner 2026-12-20/21).
    async fn level_for_user(&self, user_id: Uuid) -> i64 {
        self.ratings
            .rating(user_id)
            .await
            .map(|r| r.level())
            .unwrap_or(1)
    }

    /// Internal matchmaking bracket from rating points (fairness
    /// only; the displayed level is XP-based since 2026-12-27).
    async fn bracket_for_user(&self, user_id: Uuid) -> i64 {
        self.ratings
            .rating(user_id)
            .await
            .map(|r| crate::rating::level_for(r.points, r.wins + r.losses))
            .unwrap_or(1)
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_room(
        self: &Arc<Self>,
        user_id: Uuid,
        display_name: &str,
        tx: &mpsc::Sender<String>,
        game: GameKind,
        rules: Option<serde_json::Value>,
        bot_fill: Option<bool>,
        bot_fill_timeout_ms: Option<u64>,
        turn_timeout_ms: Option<u64>,
    ) -> Result<(), ProtocolError> {
        let rules = RoomRules::parse(game, rules)?;
        let settings = self.settings_from(bot_fill, bot_fill_timeout_ms, turn_timeout_ms)?;
        let level = self.level_for_user(user_id).await;
        let room_id = {
            let mut reg = self.registry.lock().expect("registry lock");
            // An explicit create supersedes a quick-match queue
            // entry (e.g. left behind by a disconnect): joining
            // or creating after another game must not stay
            // blocked by the stale queue.
            remove_from_queue(&mut reg, user_id);
            self.ensure_free(&mut reg, user_id)?;
            let code = generate_room_code(&reg);
            let room_id = Uuid::new_v4();
            let mut seats = [
                Occupant::Empty,
                Occupant::Empty,
                Occupant::Empty,
                Occupant::Empty,
            ];
            seats[0] = Occupant::Human {
                user_id,
                display_name: display_name.to_string(),
                level,
                tx: Some(tx.clone()),
                away_since: None,
            };
            reg.code_to_room.insert(code.clone(), room_id);
            reg.user_seat.insert(user_id, (room_id, 0));
            reg.rooms.insert(
                room_id,
                Room {
                    code: Some(code),
                    rules,
                    table_theme: None,
                    settings,
                    host: user_id,
                    seeded: false,
                    level_hint: 3,
                    status: RoomStatus::Waiting,
                    seats,
                    table_tx: None,
                    departed: Vec::new(),
                },
            );
            room_id
        };
        let _ = self.presence.set_presence(user_id, room_id).await;
        self.broadcast_room_state(room_id);
        Ok(())
    }

    async fn join_room(
        self: &Arc<Self>,
        user_id: Uuid,
        display_name: &str,
        tx: &mpsc::Sender<String>,
        code: &str,
    ) -> Result<(), ProtocolError> {
        let code = normalize_room_code(&code);
        let level = self.level_for_user(user_id).await;
        // Phase 1 (locked, no awaits): seat the human. A game
        // already running among personas: the human takes a
        // persona's seat and play continues with them.
        let outcome = {
            let mut reg = self.registry.lock().expect("registry lock");
            // An explicit join-by-code supersedes a quick-match
            // queue entry left by a disconnect or a previous
            // game, and a stale seat from a finished game.
            remove_from_queue(&mut reg, user_id);
            clean_stale_seat(&mut reg, user_id);
            let room_id = reg
                .code_to_room
                .get(&code)
                .copied()
                .ok_or_else(|| ProtocolError::new("room_not_found", "چنین اتاقی پیدا نشد"))?;
            // Already seated here: idempotent reattach.
            if let Some((seated_room, seat)) = reg.user_seat.get(&user_id).copied() {
                if seated_room == room_id {
                    if let Some(room) = reg.rooms.get_mut(&room_id) {
                        let away_since = match &mut room.seats[seat as usize] {
                            Occupant::Human {
                                tx: seat_tx,
                                away_since,
                                ..
                            } => {
                                *seat_tx = Some(tx.clone());
                                *away_since
                            }
                            _ => None,
                        };
                        let table_tx = match room.status {
                            RoomStatus::Playing => room.table_tx.clone(),
                            _ => None,
                        };
                        JoinOutcome::Reattach {
                            room_id,
                            seat,
                            table_tx,
                            away_since,
                        }
                    } else {
                        reg.user_seat.remove(&user_id);
                        return Err(ProtocolError::new(
                            "room_not_found",
                            "چنین اتاقی پیدا نشد",
                        ));
                    }
                } else {
                    // Seated in another room: a waiting room is
                    // left behind (explicit join wins); a live
                    // match must be left explicitly first.
                    leave_waiting_room(&mut reg, user_id)?;
                    join_target(&mut reg, user_id, display_name, level, tx, &code, room_id)?
                }
            } else {
                join_target(&mut reg, user_id, display_name, level, tx, &code, room_id)?
            }
        };
        let (room_id, full, seeded) = match outcome {
            JoinOutcome::Waiting { room_id, full, seeded } => (room_id, full, seeded),
            JoinOutcome::Reattach {
                room_id,
                seat,
                table_tx,
                away_since,
            } => {
                if let Some(table_tx) = table_tx {
                    let _ = table_tx
                        .send(TableCmd::Connect {
                            seat,
                            tx: tx.clone(),
                            away_since,
                        })
                        .await;
                }
                let _ = self.presence.set_presence(user_id, room_id).await;
                self.broadcast_room_state(room_id);
                return Ok(());
            }
            JoinOutcome::Replaced {
                room_id,
                seat,
                bot_idx,
                table_tx,
                stake_entry,
            } => {
                // Entry fee like any online table (refunded on
                // abort via entry_paid); prize stays the fixed
                // system prize if their team wins. A wheel entry
                // ticket pays instead of شاهی when held; this
                // match is already running, so there is no abort
                // path that would need the ticket restored.
                let reference = format!("match_entry:{room_id}");
                if collect_entry(&self.wallets, user_id, stake_entry, &reference)
                    .await
                    .is_err()
                {
                    let mut reg = self.registry.lock().expect("registry lock");
                    if let Some(room) = reg.rooms.get_mut(&room_id) {
                        if matches!(
                            &room.seats[seat],
                            Occupant::Human { user_id: seated, .. } if *seated == user_id
                        ) {
                            room.seats[seat] = Occupant::Bot(bot_idx);
                        }
                    }
                    if let Some((paid, _)) = reg.entry_paid.get_mut(&room_id) {
                        paid.retain(|u| *u != user_id);
                    }
                    reg.user_seat.remove(&user_id);
                    return Err(ProtocolError::new(
                        "insufficient_shahi",
                        "شاهی‌ت برای ورود این میز بس نیست",
                    ));
                }
                self.spawn_sync_wallet(user_id);
                // Backgrounded during the debit: presence was
                // recorded on the occupant while the actor seat
                // was still a bot, so hand the stamp over or
                // the seat would burn lights while away.
                let away_since = {
                    let reg = self.registry.lock().expect("registry lock");
                    match reg.rooms.get(&room_id).map(|r| &r.seats[seat]) {
                        Some(Occupant::Human {
                            user_id: seated,
                            away_since,
                            ..
                        }) if *seated == user_id => *away_since,
                        _ => None,
                    }
                };
                let _ = table_tx
                    .send(TableCmd::ReplaceBot {
                        seat: seat as u8,
                        user_id,
                        display_name: display_name.to_string(),
                        level,
                        tx: tx.clone(),
                        away_since,
                    })
                    .await;
                // Dropped while the entry debit was in flight:
                // the disconnect command may have reached the
                // actor before the seat became human and been
                // ignored. Re-send it after ReplaceBot (same
                // channel, ordered) so the seat pauses for
                // reconnect instead of burning lights dead.
                if !self.is_current_socket(user_id, tx) {
                    let _ = table_tx
                        .send(TableCmd::Disconnect {
                            seat: seat as u8,
                            tx: tx.clone(),
                        })
                        .await;
                }
                // Backgrounded after the away stamp was read
                // above but before ReplaceBot landed: the
                // forwarded Presence hit a still-bot seat and
                // was ignored. Re-check and re-send after
                // ReplaceBot (ordered) so the seat pauses.
                // A presence landing after this re-check is
                // forwarded to the now-human seat normally.
                let away_now = {
                    let reg = self.registry.lock().expect("registry lock");
                    matches!(
                        reg.rooms.get(&room_id).map(|r| &r.seats[seat]),
                        Some(Occupant::Human {
                            user_id: seated,
                            away_since: Some(_),
                            ..
                        }) if *seated == user_id
                    )
                };
                if away_now && away_since.is_none() {
                    let _ = table_tx
                        .send(TableCmd::Presence {
                            seat: seat as u8,
                            away: true,
                            tx: tx.clone(),
                        })
                        .await;
                }
                let _ = self.presence.set_presence(user_id, room_id).await;
                self.broadcast_room_state(room_id);
                return Ok(());
            }
        };
        let _ = self.presence.set_presence(user_id, room_id).await;
        self.broadcast_room_state(room_id);
        if full {
            self.begin_match(room_id).await;
        } else if seeded {
            // Half-filled persona room: give a second human a
            // few seconds to take the last seat (humans first),
            // then start with personas filling the rest.
            let state = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(6)).await;
                let ready = {
                    let reg = state.registry.lock().expect("registry lock");
                    reg.rooms.get(&room_id).is_some_and(|room| {
                        room.status == RoomStatus::Waiting
                            && room.seeded
                            && room
                                .seats
                                .iter()
                                .any(|o| matches!(o, Occupant::Human { .. }))
                    })
                };
                if ready {
                    state.begin_match(room_id).await;
                }
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn quick_match(
        self: &Arc<Self>,
        user_id: Uuid,
        display_name: &str,
        tx: &mpsc::Sender<String>,
        game: GameKind,
        rules: Option<serde_json::Value>,
        bot_fill_timeout_ms: Option<u64>,
        turn_timeout_ms: Option<u64>,
    ) -> Result<(), ProtocolError> {
        let rules = RoomRules::parse(game, rules)?;
        let player_count = rules.player_count();
        let key = (game, player_count, rules.target_points(), rules.stake_entry());
        let settings = self.settings_from(Some(true), bot_fill_timeout_ms, turn_timeout_ms)?;
        // Same-strength matchmaking by rating bracket; seat
        // shows the XP level (owner 2026-12-27).
        let level = self.level_for_user(user_id).await;
        let bracket = self.bracket_for_user(user_id).await;
        let (waiting, timeout_ms) = {
            let mut reg = self.registry.lock().expect("registry lock");
            self.ensure_free(&mut reg, user_id)?;
            let timeout_ms = settings.bot_fill_timeout_ms;
            let queue = reg.queues.entry(key).or_default();
            queue.push(QueueEntry {
                user_id,
                display_name: display_name.to_string(),
                tx: tx.clone(),
                away_since: None,
                rules,
                settings,
                level,
                bracket,
            });
            // Waiting = same-level players only: other levels
            // are never seated with this player.
            let waiting = queue.iter().filter(|e| e.bracket == level).count();
            reg.queued_users.insert(user_id, key);
            let generation = reg.queue_generation.entry(key).or_insert(0);
            *generation += 1;
            (waiting, timeout_ms)
        };
        let _ = tx.try_send(
            ServerMsg::QueueState {
                game,
                waiting,
                player_count,
            }
            .to_wire(),
        );
        if waiting >= player_count as usize {
            self.form_quick_match(game, player_count, key.2, key.3, false, None).await;
        } else {
            // Bot-fill timer per waiting player: after the
            // timeout, seat the same-level players who are
            // queued and fill the rest with bots — never pull
            // in a different level to fill the table.
            let state = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
                let still = {
                    let reg = state.registry.lock().expect("registry lock");
                    reg.queued_users.contains_key(&user_id)
                };
                if still {
                    state
                        .form_quick_match(game, player_count, key.2, key.3, true, Some(user_id))
                        .await;
                }
            });
        }
        Ok(())
    }

    /// Forms a quick-match room from same-level queued players
    /// (owner 2026-12-14: «هر سطح کاربر با همان سطح رقابت کند»).
    /// With `bot_fill`, fewer than `player_count` humans of that
    /// level is fine (bots fill); otherwise a full same-level
    /// group is required. `anchor` pins the level to that
    /// player's (bot-fill timer); without it, the first level
    /// group that can fill a table is seated.
    async fn form_quick_match(
        self: &Arc<Self>,
        game: GameKind,
        player_count: u8,
        target_points: u32,
        stake_entry: i64,
        bot_fill: bool,
        anchor: Option<Uuid>,
    ) {
        let key = (game, player_count, target_points, stake_entry);
        let room_id = {
            let mut reg = self.registry.lock().expect("registry lock");
            // Prune queue entries whose socket dropped and never
            // reconnected: seating one would create a dead seat
            // that burns its turn lights. Alive = the entry
            // socket is still the user's online socket.
            {
                let dead: Vec<Uuid> = reg
                    .queues
                    .get(&key)
                    .map(|queue| {
                        queue
                            .iter()
                            .filter(|e| {
                                !reg.online.get(&e.user_id).map_or(false, |(_, tx)| {
                                    tx.same_channel(&e.tx)
                                })
                            })
                            .map(|e| e.user_id)
                            .collect()
                    })
                    .unwrap_or_default();
                if !dead.is_empty() {
                    if let Some(queue) = reg.queues.get_mut(&key) {
                        queue.retain(|e| !dead.contains(&e.user_id));
                    }
                    for user_id in dead {
                        reg.queued_users.remove(&user_id);
                    }
                    let generation = reg.queue_generation.entry(key).or_insert(0);
                    *generation += 1;
                }
            }
            let entries: Vec<QueueEntry> = {
                let queue = reg.queues.entry(key).or_default();
                if queue.is_empty() {
                    return;
                }
                let level = match anchor {
                    Some(user_id) => match queue.iter().find(|e| e.user_id == user_id) {
                        Some(entry) => entry.bracket,
                        None => return,
                    },
                    None => {
                        // First queued level with a full table.
                        let mut found = None;
                        for entry in queue.iter() {
                            let count =
                                queue.iter().filter(|e| e.bracket == entry.bracket).count();
                            if count >= player_count as usize {
                                found = Some(entry.bracket);
                                break;
                            }
                        }
                        match found {
                            Some(level) => level,
                            None => return,
                        }
                    }
                };
                let same_level = queue.iter().filter(|e| e.bracket == level).count();
                if !bot_fill && same_level < player_count as usize {
                    return;
                }
                // Take up to player_count same-level entries in
                // queue order; other levels stay queued.
                let mut taken: Vec<QueueEntry> = Vec::new();
                let mut rest: Vec<QueueEntry> = Vec::new();
                for entry in queue.drain(..) {
                    if entry.bracket == level && taken.len() < player_count as usize {
                        taken.push(entry);
                    } else {
                        rest.push(entry);
                    }
                }
                *queue = rest;
                if taken.is_empty() {
                    return;
                }
                taken
            };
            for entry in &entries {
                reg.queued_users.remove(&entry.user_id);
            }
            let generation = reg.queue_generation.entry(key).or_insert(0);
            *generation += 1;
            let room_id = Uuid::new_v4();
            // First queued player's rules/settings win.
            let rules = entries[0].rules.clone();
            let settings = entries[0].settings;
            let level_hint = entries[0].level;
            let host = entries[0].user_id;
            let mut seats = [
                Occupant::Empty,
                Occupant::Empty,
                Occupant::Empty,
                Occupant::Empty,
            ];
            for (i, entry) in entries.into_iter().enumerate() {
                reg.user_seat.insert(entry.user_id, (room_id, i as u8));
                seats[i] = Occupant::Human {
                    user_id: entry.user_id,
                    display_name: entry.display_name,
                    level: entry.level,
                    tx: Some(entry.tx),
                    away_since: entry.away_since,
                };
            }
            reg.rooms.insert(
                room_id,
                Room {
                    code: None,
                    rules,
                    table_theme: None,
                    settings,
                    host,
                    seeded: false,
                    level_hint,
                    status: RoomStatus::Waiting,
                    seats,
                    table_tx: None,
                    departed: Vec::new(),
                },
            );
            room_id
        };
        self.begin_match(room_id).await;
    }

    fn leave_queue(&self, user_id: Uuid) {
        let mut reg = self.registry.lock().expect("registry lock");
        remove_from_queue(&mut reg, user_id);
    }

    async fn start_room(self: &Arc<Self>, user_id: Uuid) -> Result<(), ProtocolError> {
        let room_id = {
            let reg = self.registry.lock().expect("registry lock");
            let (room_id, _) = reg
                .user_seat
                .get(&user_id)
                .copied()
                .ok_or_else(|| ProtocolError::new("not_in_room", "سر هیچ میزی نیستی"))?;
            let room = reg
                .rooms
                .get(&room_id)
                .ok_or_else(|| ProtocolError::new("not_in_room", "سر هیچ میزی نیستی"))?;
            if room.host != user_id {
                return Err(ProtocolError::new(
                    "not_host",
                    "فقط سازنده اتاق می‌تواند بازی را شروع کند",
                ));
            }
            if room.status != RoomStatus::Waiting {
                return Err(ProtocolError::new(
                    "match_not_started",
                    "بازی همین حالا در جریان است",
                ));
            }
            let humans = room
                .seats
                .iter()
                .filter(|o| matches!(o, Occupant::Human { .. }))
                .count();
            if humans < room.rules.player_count() as usize && !room.settings.bot_fill {
                return Err(ProtocolError::new("room_not_full", "میز هنوز پر نشده است"));
            }
            room_id
        };
        self.begin_match(room_id).await;
        Ok(())
    }

    async fn leave_room(
        &self,
        user_id: Uuid,
        tx: &mpsc::Sender<String>,
    ) -> Result<(), ProtocolError> {
        // Voluntary exit mid-match (owner 2026-12-18): a bot
        // takes the seat permanently, the user cannot re-enter
        // this match, gets no reward, and play continues for
        // everyone else. (A dropped socket is different: pause +
        // reconnect window, see handle_disconnect.) Leaving a
        // waiting room frees the seat as before.
        let playing = {
            let mut reg = self.registry.lock().expect("registry lock");
            // Stale socket: a reconnect already replaced it.
            // Converting the registry seat to a bot while the
            // actor rejects the stale Leave would leave the
            // leaver receiving the bot seat's hand and still
            // recorded for prize/rating (audit 2026-12-27).
            if !reg
                .online
                .get(&user_id)
                .map_or(false, |(_, current)| current.same_channel(tx))
            {
                return Ok(());
            }
            match reg.user_seat.get(&user_id).copied() {
                Some((room_id, seat)) => match reg.rooms.get_mut(&room_id) {
                    Some(room) if room.status == RoomStatus::Playing => {
                        let table_tx = room.table_tx.clone();
                        room.departed.push(user_id);
                        // A persona not already seated takes the
                        // seat (never a fixed Bot(0) duplicate);
                        // the actor converts its seat to the
                        // same persona, so a later joiner in a
                        // seeded room truly replaces a bot
                        // instead of paying entry for a spectator
                        // seat (audit 2026-12-24).
                        let seated: Vec<usize> = room
                            .seats
                            .iter()
                            .filter_map(|o| match o {
                                Occupant::Bot(idx) => Some(*idx),
                                _ => None,
                            })
                            .collect();
                        let persona_idx = (0..crate::personas::PERSONAS.len())
                            .find(|idx| !seated.contains(idx))
                            .unwrap_or(0);
                        room.seats[seat as usize] =
                            Occupant::Bot(persona_idx);
                        reg.user_seat.remove(&user_id);
                        table_tx.map(|tx| (tx, seat, persona_idx))
                    }
                    _ => None,
                },
                None => None,
            }
        };
        if let Some((table_tx, seat, persona_idx)) = playing {
            let _ = table_tx
                .send(TableCmd::Leave {
                    seat,
                    persona_idx,
                    tx: tx.clone(),
                })
                .await;
            let _ = self.presence.clear_presence(user_id).await;
            return Ok(());
        }
        self.handle_disconnect(user_id, tx).await;
        Ok(())
    }

    async fn forward_action(
        &self,
        user_id: Uuid,
        tx: &mpsc::Sender<String>,
        seq: u64,
        action: crate::protocol::Intent,
    ) -> Result<(), ProtocolError> {
        let (table_tx, seat) = {
            let mut reg = self.registry.lock().expect("registry lock");
            let (room_id, seat) = reg
                .user_seat
                .get(&user_id)
                .copied()
                .ok_or_else(|| ProtocolError::new("not_in_room", "سر هیچ میزی نیستی"))?;
            // Acting on the current socket means foreground:
            // clear the registry away stamp the actor also
            // clears, or a later reconnect would resurrect it.
            if reg
                .online
                .get(&user_id)
                .map_or(false, |(_, current)| current.same_channel(tx))
            {
                if let Some(room) = reg.rooms.get_mut(&room_id) {
                    if let Occupant::Human { away_since, .. } =
                        &mut room.seats[seat as usize]
                    {
                        *away_since = None;
                    }
                }
            }
            let room = reg
                .rooms
                .get(&room_id)
                .ok_or_else(|| ProtocolError::new("not_in_room", "سر هیچ میزی نیستی"))?;
            match (&room.table_tx, room.status) {
                (Some(tx), RoomStatus::Playing) => (tx.clone(), seat),
                _ => {
                    return Err(ProtocolError::new(
                        "match_not_started",
                        "بازی هنوز شروع نشده است",
                    ))
                }
            }
        };
        table_tx
            .send(TableCmd::Intent {
                seat,
                seq,
                intent: action,
                tx: tx.clone(),
            })
            .await
            .map_err(|_| ProtocolError::new("match_not_started", "بازی تمام شده است"))
    }

    /// Table chat: rate-limited, sanitized/filtered, relayed to the
    /// room (waiting room via registry, live match via table actor).
    async fn chat(
        &self,
        user_id: Uuid,
        display_name: &str,
        tx: &mpsc::Sender<String>,
        kind: &str,
        text: String,
        phrase_id: Option<String>,
    ) -> Result<(), ProtocolError> {
        if !self.chat_limiter.check(&user_id.to_string()) {
            return Err(ProtocolError::new(
                "rate_limited",
                "پیام‌ها زیاد است، کمی صبر کن",
            ));
        }
        let text = if kind == "text" {
            crate::chat::sanitize_chat(&text)
                .ok_or_else(|| ProtocolError::new("malformed_message", "پیام نامعتبر است"))?
        } else {
            text
        };
        enum Route {
            Playing(mpsc::Sender<TableCmd>, u8),
            Waiting(Vec<(mpsc::Sender<String>, String)>),
        }
        let route = {
            let mut reg = self.registry.lock().expect("registry lock");
            let (room_id, seat) = reg
                .user_seat
                .get(&user_id)
                .copied()
                .ok_or_else(|| ProtocolError::new("not_in_room", "سر هیچ میزی نیستی"))?;
            // Chatting on the current socket means foreground
            // (same stamp clearing as acting).
            if reg
                .online
                .get(&user_id)
                .map_or(false, |(_, current)| current.same_channel(tx))
            {
                if let Some(room) = reg.rooms.get_mut(&room_id) {
                    if let Occupant::Human { away_since, .. } =
                        &mut room.seats[seat as usize]
                    {
                        *away_since = None;
                    }
                }
            }
            let room = reg
                .rooms
                .get(&room_id)
                .ok_or_else(|| ProtocolError::new("not_in_room", "سر هیچ میزی نیستی"))?;
            match (&room.table_tx, room.status) {
                (Some(tx), RoomStatus::Playing) => Route::Playing(tx.clone(), seat),
                _ => {
                    let msg = ServerMsg::Chat {
                        seat,
                        display_name: display_name.to_string(),
                        kind: kind.to_string(),
                        text: text.clone(),
                        phrase_id: phrase_id.clone(),
                    };
                    let frames = room
                        .seats
                        .iter()
                        .filter_map(|occupant| match occupant {
                            Occupant::Human { tx: Some(tx), .. } => {
                                Some((tx.clone(), msg.to_wire()))
                            }
                            _ => None,
                        })
                        .collect();
                    Route::Waiting(frames)
                }
            }
        };
        match route {
            Route::Playing(table_tx, seat) => table_tx
                .send(TableCmd::Chat {
                    seat,
                    kind: kind.to_string(),
                    text,
                    phrase_id,
                    tx: tx.clone(),
                })
                .await
                .map_err(|_| ProtocolError::new("match_not_started", "بازی تمام شده است")),
            Route::Waiting(frames) => {
                for (tx, frame) in frames {
                    let _ = tx.try_send(frame);
                }
                Ok(())
            }
        }
    }

    async fn mute(
        &self,
        user_id: Uuid,
        tx: &mpsc::Sender<String>,
        muted_seat: u8,
        muted: bool,
    ) -> Result<(), ProtocolError> {
        if muted_seat > 3 {
            return Err(ProtocolError::malformed());
        }
        let target = {
            let reg = self.registry.lock().expect("registry lock");
            reg.user_seat
                .get(&user_id)
                .copied()
                .and_then(|(room_id, seat)| {
                    reg.rooms
                        .get(&room_id)
                        .and_then(|room| room.table_tx.clone().map(|tx| (tx, seat)))
                })
        };
        if let Some((table_tx, seat)) = target {
            let _ = table_tx
                .send(TableCmd::Mute {
                    seat,
                    muted_seat,
                    muted,
                    tx: tx.clone(),
                })
                .await;
        }
        Ok(())
    }

    async fn report(
        &self,
        user_id: Uuid,
        seat: u8,
        reason: Option<String>,
    ) -> Result<(), ProtocolError> {
        if seat > 3 {
            return Err(ProtocolError::malformed());
        }
        let (room_id, reported_user_id) = {
            let reg = self.registry.lock().expect("registry lock");
            match reg.user_seat.get(&user_id).copied() {
                Some((room_id, _)) => {
                    let reported = reg.rooms.get(&room_id).and_then(|room| {
                        match room.seats.get(seat as usize) {
                            Some(Occupant::Human { user_id, .. }) => Some(*user_id),
                            _ => None,
                        }
                    });
                    (Some(room_id), reported)
                }
                None => (None, None),
            }
        };
        let record = ReportRecord {
            id: Uuid::new_v4(),
            reporter_user_id: user_id,
            reported_user_id,
            room_id,
            reason: reason.map(|r| r.chars().take(500).collect()),
            created_at: crate::repo::now_unix(),
        };
        self.moderation
            .save_report(&record)
            .await
            .map_err(|_| ProtocolError::new("malformed_message", "ثبت گزارش ناموفق بود"))?;
        // Ack through the reporter's socket if we can find it.
        let tx = {
            let reg = self.registry.lock().expect("registry lock");
            reg.user_seat
                .get(&user_id)
                .copied()
                .and_then(|(room_id, seat)| {
                    reg.rooms
                        .get(&room_id)
                        .and_then(|room| match room.seats.get(seat as usize) {
                            Some(Occupant::Human { tx, .. }) => tx.clone(),
                            _ => None,
                        })
                })
        };
        if let Some(tx) = tx {
            let _ = tx.try_send(ServerMsg::ReportAck.to_wire());
        }
        Ok(())
    }

    /// App backgrounded/foregrounded: forward to the table so
    /// the match pauses while the player is away and bots do
    /// not play it without them (owner 2026-12-15).
    async fn presence(
        &self,
        user_id: Uuid,
        tx: &mpsc::Sender<String>,
        away: bool,
    ) -> Result<(), ProtocolError> {
        let target = {
            let mut reg = self.registry.lock().expect("registry lock");
            // Stale socket (replaced by a reconnect): its
            // presence must not pause/resume the healthy seat.
            if !reg
                .online
                .get(&user_id)
                .map_or(false, |(_, current)| current.same_channel(tx))
            {
                return Ok(());
            }
            // Record the stamp wherever the user currently is
            // — quick queue, waiting room, start moment
            // (table not spawned yet), replacing a bot during
            // the entry debit, or live match — so no
            // transition loses it. Previously presence with
            // no table actor was dropped and the match then
            // started unpaused under a backgrounded player.
            let stamp = |slot: &mut Option<Instant>| {
                if away {
                    if slot.is_none() {
                        *slot = Some(Instant::now());
                    }
                } else {
                    *slot = None;
                }
            };
            if let Some(key) = reg.queued_users.get(&user_id).copied() {
                if let Some(queue) = reg.queues.get_mut(&key) {
                    for entry in queue.iter_mut() {
                        if entry.user_id == user_id {
                            stamp(&mut entry.away_since);
                        }
                    }
                }
            }
            let seat_ref = reg.user_seat.get(&user_id).copied();
            if let Some((room_id, seat)) = seat_ref {
                if let Some(room) = reg.rooms.get_mut(&room_id) {
                    if let Occupant::Human { away_since, .. } =
                        &mut room.seats[seat as usize]
                    {
                        stamp(away_since);
                    }
                }
            }
            seat_ref.and_then(|(room_id, seat)| {
                reg.rooms
                    .get(&room_id)
                    .and_then(|room| room.table_tx.clone().map(|tx| (tx, seat)))
            })
        };
        if let Some((table_tx, seat)) = target {
            let _ = table_tx
                .send(TableCmd::Presence {
                    seat,
                    away,
                    tx: tx.clone(),
                })
                .await;
        }
        Ok(())
    }

    async fn resync(
        &self,
        user_id: Uuid,
        tx: &mpsc::Sender<String>,
    ) -> Result<(), ProtocolError> {
        // Queued (quick-match waiting room): resend queue state.
        // Waiting room: rebroadcast room state. Playing: table
        // resync. A reconnect must always answer with the frame
        // the waiting screen needs (owner 2026-12-18).
        enum Target {
            Queue(ServerMsg),
            Waiting(Uuid),
            Playing(mpsc::Sender<TableCmd>, u8),
            None,
        }
        let target = {
            let mut reg = self.registry.lock().expect("registry lock");
            if let Some(key) = reg.queued_users.get(&user_id).copied() {
                match reg.queues.get(&key).and_then(|queue| {
                    queue
                        .iter()
                        .find(|e| e.user_id == user_id)
                        .map(|e| (e.level, queue))
                }) {
                    Some((level, queue)) => Target::Queue(ServerMsg::QueueState {
                        game: key.0,
                        waiting: queue.iter().filter(|e| e.level == level).count(),
                        player_count: key.1,
                    }),
                    None => Target::None,
                }
            } else {
                match reg.user_seat.get(&user_id).copied() {
                    Some((room_id, seat)) => match reg.rooms.get_mut(&room_id) {
                        Some(room) => {
                            // Refresh the occupant socket so the
                            // room broadcast reaches this live
                            // connection, not a replaced one.
                            if let Occupant::Human { tx: seat_tx, .. } =
                                &mut room.seats[seat as usize]
                            {
                                *seat_tx = Some(tx.clone());
                            }
                            match (room.status, room.table_tx.clone()) {
                                (RoomStatus::Playing, Some(table_tx)) => {
                                    Target::Playing(table_tx, seat)
                                }
                                // Waiting, or start moment (table
                                // not spawned yet): room state.
                                _ => Target::Waiting(room_id),
                            }
                        }
                        None => Target::None,
                    },
                    None => Target::None,
                }
            }
        };
        match target {
            Target::Queue(msg) => {
                let _ = tx.try_send(msg.to_wire());
            }
            Target::Waiting(room_id) => self.broadcast_room_state(room_id),
            Target::Playing(table_tx, seat) => {
                let _ = table_tx
                    .send(TableCmd::Resync {
                        seat,
                        tx: tx.clone(),
                    })
                    .await;
            }
            Target::None => {}
        }
        Ok(())
    }

    /// Transitions a waiting room to playing: bots fill empty seats,
    /// the table actor spawns and broadcasts initial state.
    async fn begin_match(self: &Arc<Self>, room_id: Uuid) {
        let spawn = {
            let mut reg = self.registry.lock().expect("registry lock");
            let Some(room) = reg.rooms.get_mut(&room_id) else {
                return;
            };
            if room.status != RoomStatus::Waiting {
                return;
            }
            room.status = RoomStatus::Playing;
            let player_count = room.rules.player_count() as usize;
            // Personas for empty seats: fixed recurring players
            // near the room level, distinct within the table and
            // not repeating a persona already seated (seeded
            // rooms). Humans always seat first; personas only
            // fill what is left (owner 2026-12-16).
            let seated_personas: Vec<usize> = room.seats[..player_count]
                .iter()
                .filter_map(|o| match o {
                    Occupant::Bot(idx) => Some(*idx),
                    _ => None,
                })
                .collect();
            let empty_count = room.seats[..player_count]
                .iter()
                .filter(|o| matches!(o, Occupant::Empty))
                .count();
            let seed = room_id.as_u128() as u64 ^ (room_id.as_u128() >> 64) as u64;
            let mut fresh = crate::personas::pick_personas(
                seed,
                empty_count + seated_personas.len(),
                room.level_hint,
            )
            .into_iter()
            .filter(|idx| !seated_personas.contains(idx));
            let mut assignments: Vec<SeatAssignment> = Vec::with_capacity(player_count);
            let mut initial_tx: Vec<Option<mpsc::Sender<String>>> =
                Vec::with_capacity(player_count);
            let mut initial_away: Vec<bool> = Vec::with_capacity(player_count);
            for occupant in room.seats[..player_count].iter_mut() {
                match occupant {
                    Occupant::Human {
                        user_id,
                        display_name,
                        level,
                        tx,
                        away_since,
                    } => {
                        assignments.push(SeatAssignment::Human {
                            user_id: *user_id,
                            display_name: display_name.clone(),
                            level: *level,
                        });
                        initial_tx.push(tx.clone());
                        initial_away.push(away_since.is_some());
                    }
                    Occupant::Bot(idx) => {
                        assignments.push(SeatAssignment::Bot(*idx));
                        initial_tx.push(None);
                        initial_away.push(false);
                    }
                    Occupant::Empty => {
                        let idx = fresh.next().unwrap_or(0);
                        *occupant = Occupant::Bot(idx);
                        assignments.push(SeatAssignment::Bot(idx));
                        initial_tx.push(None);
                        initial_away.push(false);
                    }
                }
            }
            TableSpawn {
                room_id,
                room_code: room.code.clone(),
                rules: room.rules.clone(),
                settings: room.settings,
                seats: assignments,
                initial_tx,
                initial_away,
                config: self.config.clone(),
                supervisor_tx: self.supervisor_tx.clone(),
                bot_profile: hokm_engine::adaptive::BotProfile::new(),
            }
        };
        let mut spawn = spawn;
        // یادگیری ربات‌ها: persona bots adapt to the humans at
        // this table (average learned profile; new users normal).
        {
            let game = spawn.rules.game().as_str();
            let mut profiles = Vec::new();
            for seat in spawn.seats.iter() {
                if let SeatAssignment::Human { user_id, .. } = seat {
                    if let Ok(profile) =
                        self.ratings.bot_profile(*user_id, game).await
                    {
                        profiles.push(profile);
                    }
                }
            }
            spawn.bot_profile =
                hokm_engine::adaptive::average_profile(&profiles);
        }
        // Online entry: the room's stake tier (50/200/500) from
        // every HUMAN seat only (bots pay nothing). Insufficient
        // balance blocks the match: nobody is debited and the
        // room returns to waiting.
        let stake_entry = spawn.rules.stake_entry();
        let humans: Vec<Uuid> = spawn.seats.iter().filter_map(|seat| match seat {
            SeatAssignment::Human { user_id, .. } => Some(*user_id),
            SeatAssignment::Bot(_) => None,
        }).collect();
        // Wallet checks in parallel (owner 2026-12-15: اتصال
        // هنگ می‌کنه): on the Iran server every wallet call is
        // a round trip to Altare, and sequential ledger+balance
        // per human stalled match start for seconds.
        let balances = futures_util::future::join_all(humans.iter().map(|user_id| {
            let wallets = self.wallets.clone();
            let user_id = *user_id;
            async move {
                let ledger = wallets.ledger(user_id).await.unwrap_or_default();
                if ledger.is_empty() {
                    let _ = wallets.credit(user_id, 200, "starter", Some("starter")).await;
                }
                // A wheel entry ticket covers the entry, so a
                // ticket holder is not blocked by a low balance.
                let tickets = wallets.entry_ticket_count(user_id).await.unwrap_or(0);
                (user_id, wallets.balance(user_id).await.unwrap_or(0), tickets)
            }
        }))
        .await;
        let insufficient: Option<Uuid> = balances
            .iter()
            .find(|(_, balance, tickets)| *balance < stake_entry && *tickets == 0)
            .map(|(user_id, _, _)| *user_id);
        if let Some(broke) = insufficient {
            {
                let mut reg = self.registry.lock().expect("registry lock");
                if let Some(room) = reg.rooms.get_mut(&room_id) {
                    room.status = RoomStatus::Waiting;
                    if !room.seeded {
                        for occupant in room.seats.iter_mut() {
                            if matches!(occupant, Occupant::Bot(_)) {
                                *occupant = Occupant::Empty;
                            }
                        }
                    }
                }
            }
            for seat in spawn.seats.iter() {
                if let SeatAssignment::Human { user_id, .. } = seat {
                    let tx = {
                        let reg = self.registry.lock().expect("registry lock");
                        reg.online.get(user_id).map(|(_, tx)| tx.clone())
                    };
                    let Some(tx) = tx else { continue };
                    let message = if *user_id == broke {
                        format!(
                            "شاهی‌ت برای ورود این میز ({}) بس نیست؛ تبلیغ ببین و شاهی بگیر یا میز ارزون‌تر انتخاب کن",
                            fa_digits(stake_entry)
                        )
                    } else {
                        "بازی آغاز نشد؛ شاهی یکی از بازیکن‌ها برای این میز بس نیست".to_string()
                    };
                    let _ = tx.try_send(ServerMsg::Error {
                        code: "insufficient_shahi".to_string(),
                        message_fa: message,
                    }.to_wire());
                }
            }
            self.broadcast_room_state(room_id);
            return;
        }
        // Debits in parallel too; fail closed if any entry
        // cannot be collected. The reference is per attempt:
        // a refunded attempt must not make the next start's
        // debit an idempotent no-op (free entry, wrong شاهی).
        let attempt = Uuid::new_v4();
        let room_id_for_ref = spawn.room_id;
        let debit_results = futures_util::future::join_all(humans.iter().map(|user_id| {
            let wallets = self.wallets.clone();
            let user_id = *user_id;
            async move {
                let reference = format!("match_entry:{room_id_for_ref}:{attempt}");
                // Wheel entry ticket first, else شاهی debit
                // (see collect_entry for the double-charge rules).
                let result =
                    collect_entry(&wallets, user_id, stake_entry, &reference).await;
                (user_id, result)
            }
        }))
        .await;
        let mut debited: Vec<Uuid> = Vec::new();
        let mut ticket_paid: Vec<Uuid> = Vec::new();
        let mut debit_failed = false;
        for (user_id, result) in debit_results {
            match result {
                Ok(true) => {
                    ticket_paid.push(user_id);
                }
                Ok(false) => {
                    debited.push(user_id);
                }
                Err(err) => {
                    tracing::warn!(%err, %user_id, "online entry debit failed after balance check");
                    debit_failed = true;
                }
            }
        }
        if debit_failed {
            // Abort before start: refund شاهی debits AND restore
            // consumed tickets, so nobody pays for a match that
            // never began and nobody is charged twice on retry.
            for user_id in &ticket_paid {
                let reference = format!("match_entry:{}:{attempt}", spawn.room_id);
                let _ = self.wallets.release_entry_ticket(*user_id, &reference).await;
            }
            for user_id in &debited {
                let reference =
                    format!("match_entry_refund:{}:{attempt}", spawn.room_id);
                let _ = self
                    .wallets
                    .credit(*user_id, stake_entry, "match_entry_refund", Some(&reference))
                    .await;
                self.spawn_sync_wallet(*user_id);
            }
            {
                let mut reg = self.registry.lock().expect("registry lock");
                if let Some(room) = reg.rooms.get_mut(&room_id) {
                    room.status = RoomStatus::Waiting;
                    if !room.seeded {
                        for occupant in room.seats.iter_mut() {
                            if matches!(occupant, Occupant::Bot(_)) {
                                *occupant = Occupant::Empty;
                            }
                        }
                    }
                }
            }
            for user_id in &humans {
                let tx = {
                    let reg = self.registry.lock().expect("registry lock");
                    reg.online.get(user_id).map(|(_, tx)| tx.clone())
                };
                if let Some(tx) = tx {
                    let _ = tx.try_send(ServerMsg::Error {
                        code: "wallet_unavailable".to_string(),
                        message_fa: "بازی آغاز نشد؛ شاهی برخط در دسترس نیست، کمی بعد بیازما".to_string(),
                    }.to_wire());
                }
            }
            self.broadcast_room_state(room_id);
            return;
        }
        // Start-moment liveness check, under the same lock that
        // publishes the table: a human who dropped (or left)
        // during the wallet phase must not be seated as a dead
        // seat burning turn lights, and a human who reconnected
        // during it must be seated on their live socket. A drop
        // after this lock sees table_tx and pauses normally.
        let mut spawn = spawn;
        let dead: Vec<Uuid> = {
            let mut reg = self.registry.lock().expect("registry lock");
            let online_txs: HashMap<Uuid, mpsc::Sender<String>> = humans
                .iter()
                .filter_map(|user_id| {
                    reg.online
                        .get(user_id)
                        .map(|(_, tx)| (*user_id, tx.clone()))
                })
                .collect();
            let mut dead: Vec<Uuid> = Vec::new();
            let mut remove_room: Option<Option<String>> = None;
            let mut started = false;
            match reg.rooms.get_mut(&room_id) {
                Some(room)
                    if room.status == RoomStatus::Playing && room.table_tx.is_none() =>
                {
                    for (i, assignment) in spawn.seats.iter().enumerate() {
                        let SeatAssignment::Human { user_id, .. } = assignment else {
                            continue;
                        };
                        let occupant_away = match &room.seats[i] {
                            Occupant::Human {
                                user_id: seated,
                                away_since,
                                ..
                            } if seated == user_id => Some(away_since.is_some()),
                            _ => None,
                        };
                        match (occupant_away, online_txs.get(user_id)) {
                            (Some(away), Some(tx)) => {
                                let tx = tx.clone();
                                spawn.initial_tx[i] = Some(tx.clone());
                                // Away stamp may have landed
                                // during the wallet phase, after
                                // the spawn snapshot: refresh it
                                // under the publish lock or the
                                // match starts unpaused under a
                                // backgrounded player.
                                spawn.initial_away[i] = away;
                                if let Occupant::Human { tx: seat_tx, .. } =
                                    &mut room.seats[i]
                                {
                                    *seat_tx = Some(tx);
                                }
                            }
                            _ => dead.push(*user_id),
                        }
                    }
                    if dead.is_empty() {
                        started = true;
                    } else {
                        // Do not start on a dead seat: refund
                        // below, free the dead seats, room waits.
                        room.status = RoomStatus::Waiting;
                        for (i, assignment) in spawn.seats.iter().enumerate() {
                            if let SeatAssignment::Human { user_id, .. } = assignment {
                                if dead.contains(user_id)
                                    && matches!(
                                        &room.seats[i],
                                        Occupant::Human { user_id: seated, .. }
                                            if seated == user_id
                                    )
                                {
                                    room.seats[i] = Occupant::Empty;
                                }
                            }
                        }
                        if !room.seeded {
                            for occupant in room.seats.iter_mut() {
                                if matches!(occupant, Occupant::Bot(_)) {
                                    *occupant = Occupant::Empty;
                                }
                            }
                        }
                        let host_seated = room.seats.iter().any(|o| {
                            matches!(o, Occupant::Human { user_id, .. } if *user_id == room.host)
                        });
                        if !host_seated {
                            match room.seats.iter().find_map(|o| match o {
                                Occupant::Human { user_id, .. } => Some(*user_id),
                                _ => None,
                            }) {
                                Some(new_host) => room.host = new_host,
                                None => remove_room = Some(room.code.clone()),
                            }
                        }
                    }
                }
                _ => {
                    // Room vanished / already started elsewhere:
                    // treat every human as not started, refund.
                    dead = humans.clone();
                }
            }
            if started {
                // entry_paid tracks شاهی payers only (prize sizing
                // / removal); ticket payers spent their ticket at
                // this point and get the same prize if they win.
                // If everyone paid by ticket the list is empty and
                // payout sizing falls back to the room rules.
                reg.entry_paid
                    .insert(room_id, (debited.clone(), stake_entry));
                let table_tx = spawn_table(spawn);
                if let Some(room) = reg.rooms.get_mut(&room_id) {
                    room.table_tx = Some(table_tx);
                }
            }
            for user_id in &dead {
                if reg
                    .user_seat
                    .get(user_id)
                    .map_or(false, |(rid, _)| *rid == room_id)
                {
                    reg.user_seat.remove(user_id);
                }
            }
            if let Some(code) = remove_room {
                if let Some(code) = code {
                    reg.code_to_room.remove(&code);
                }
                reg.rooms.remove(&room_id);
            }
            dead
        };
        if !dead.is_empty() {
            // Same abort rule as debit_failed: tickets restored,
            // شاهی refunded — entry is only spent once the match
            // actually starts (entry_paid insert above).
            for user_id in &ticket_paid {
                let reference = format!("match_entry:{room_id}:{attempt}");
                let _ = self.wallets.release_entry_ticket(*user_id, &reference).await;
            }
            for user_id in &debited {
                let reference =
                    format!("match_entry_refund:{room_id}:{attempt}");
                let _ = self
                    .wallets
                    .credit(*user_id, stake_entry, "match_entry_refund", Some(&reference))
                    .await;
                self.spawn_sync_wallet(*user_id);
            }
            for user_id in humans.iter().filter(|u| !dead.contains(u)) {
                let tx = {
                    let reg = self.registry.lock().expect("registry lock");
                    reg.online.get(user_id).map(|(_, tx)| tx.clone())
                };
                if let Some(tx) = tx {
                    let _ = tx.try_send(ServerMsg::Error {
                        code: "player_disconnected".to_string(),
                        message_fa: "بازی آغاز نشد؛ یکی از بازیکن‌ها قطع شد و ورودی‌ت برگشت"
                            .to_string(),
                    }.to_wire());
                }
            }
            self.broadcast_room_state(room_id);
            return;
        }
        // Entry debited: push each human their new balance.
        for user_id in &debited {
            self.spawn_sync_wallet(*user_id);
        }
        self.broadcast_room_state(room_id);
    }

    fn broadcast_room_state(&self, room_id: Uuid) {
        let frames: Vec<(mpsc::Sender<String>, String)> = {
            let reg = self.registry.lock().expect("registry lock");
            let Some(room) = reg.rooms.get(&room_id) else {
                return;
            };
            let player_count = room.rules.player_count();
            let seats: Vec<SeatInfo> = room.seats[..player_count as usize]
                .iter()
                .enumerate()
                .map(|(i, occupant)| match occupant {
                    Occupant::Empty => SeatInfo::empty(i as u8),
                    Occupant::Bot(idx) => SeatInfo::bot(i as u8, *idx),
                    Occupant::Human {
                        user_id,
                        display_name,
                        level,
                        tx,
                        away_since,
                    } => SeatInfo::human(
                        i as u8,
                        *user_id,
                        display_name,
                        tx.is_some() && away_since.is_none(),
                        away_since.is_some(),
                        *level,
                    ),
                })
                .collect();
            let status = match room.status {
                RoomStatus::Waiting => "waiting",
                RoomStatus::Playing => "playing",
                RoomStatus::Finished => "finished",
            };
            room.seats
                .iter()
                .enumerate()
                .filter_map(|(i, occupant)| match occupant {
                    Occupant::Human { tx: Some(tx), .. } => {
                        let msg = ServerMsg::RoomState {
                            room_id,
                            code: room.code.clone(),
                            game: room.rules.game(),
                            status: status.to_string(),
                            your_seat: Some(i as u8),
                            player_count,
                            table_theme: room.table_theme.clone(),
                            stake_entry: room.rules.stake_entry(),
                            stake_prize: room.rules.stake_prize(),
                            seats: seats.clone(),
                        };
                        Some((tx.clone(), msg.to_wire()))
                    }
                    _ => None,
                })
                .collect()
        };
        for (tx, frame) in frames {
            let _ = tx.try_send(frame);
        }
    }
}

/// Invite codes: 6 chars from an unambiguous alphabet (no 0/O/1/I/L).
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

/// Normalizes a code typed by a player to the generated form, the same
/// way the LAN client does: Persian/Arabic digits → ASCII, uppercase,
/// keep only alphabet chars. A code typed in Persian digits (e.g. with
/// ۳/۹) used to miss every room with `room_not_found`.
fn normalize_room_code(raw: &str) -> String {
    raw.chars()
        .filter_map(|c| match c {
            '۰'..='۹' => Some((b'0' + (c as u32 - '۰' as u32) as u8) as char),
            '٠'..='٩' => Some((b'0' + (c as u32 - '٠' as u32) as u8) as char),
            c => Some(c.to_ascii_uppercase()),
        })
        .filter(|c| CODE_ALPHABET.contains(&(*c as u8)))
        .collect()
}

fn generate_room_code(reg: &Registry) -> String {
    let mut rng = rand::thread_rng();
    loop {
        let code: String = (0..6)
            .map(|_| CODE_ALPHABET[rng.gen_range(0..CODE_ALPHABET.len())] as char)
            .collect();
        if !reg.code_to_room.contains_key(&code) {
            return code;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_codes_are_unambiguous_and_unique() {
        let mut reg = Registry::default();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let code = generate_room_code(&reg);
            assert_eq!(code.len(), 6);
            assert!(code.bytes().all(|b| CODE_ALPHABET.contains(&b)));
            reg.code_to_room.insert(code.clone(), Uuid::new_v4());
            assert!(seen.insert(code), "duplicate code generated");
        }
    }

    #[tokio::test]
    async fn google_email_link_to_device_account_no_duplicate() {
        // One account: device guest claims a username and earns
        // شاهی/rating; Google then email login must land on the
        // same user, not create duplicates.
        let repo = Arc::new(InMemoryRepo::new());
        let state = AppState::with_account_repos(
            ServerConfig::default(),
            repo.clone(), repo.clone(), repo.clone(),
            Arc::new(crate::repo::InMemoryPresence::new()),
            repo.clone(), repo.clone(),
        );
        let device = state.users
            .get_or_create_device_user("device-12345678", "mehran99").await.unwrap();
        let device = state.users.set_username(device.id, "mehran99", 1).await.unwrap();
        state.wallets.credit(device.id, 200, "starter", Some("starter")).await.unwrap();
        state.wallets.credit(device.id, 30, "match_win", Some("m1")).await.unwrap();

        let linked = resolve_linked_account(
            &state, None, None, Some(device.clone()),
            Some("google-sub-1"), Some("mehran@example.com"),
            Some("device-12345678"), "Mehran",
        ).await.unwrap();
        assert_eq!(linked.id, device.id);
        assert_eq!(linked.username.as_deref(), Some("mehran99"));
        assert_eq!(linked.google_sub.as_deref(), Some("google-sub-1"));
        assert_eq!(linked.email.as_deref(), Some("mehran@example.com"));
        assert_eq!(state.wallets.balance(linked.id).await.unwrap(), 230);

        // Email login afterwards resolves to the same account.
        let identity = state.users.find_email_user("mehran@example.com").await.unwrap();
        let again = resolve_linked_account(
            &state, identity, None, None,
            None, Some("mehran@example.com"), Some("device-12345678"), "mehran99",
        ).await.unwrap();
        assert_eq!(again.id, device.id);
        assert_eq!(again.username.as_deref(), Some("mehran99"));
    }

#[tokio::test]
    async fn referral_pays_inviter_500_once() {
        let repo = Arc::new(InMemoryRepo::new());
        let state = AppState::with_account_repos(
            ServerConfig::default(),
            repo.clone(), repo.clone(), repo.clone(),
            Arc::new(crate::repo::InMemoryPresence::new()),
            repo.clone(), repo.clone(),
        );
        let inviter = state.users
            .get_or_create_device_user("device-inviter-1", "inviter1").await.unwrap();
        let inviter = state.users.set_username(inviter.id, "inviter1", 1).await.unwrap();
        let friend = state.users
            .get_or_create_device_user("device-friend-1", "friend1").await.unwrap();
        let friend = state.users.set_username(friend.id, "friend1", 1).await.unwrap();
        let headers_for = |user: &crate::repo::UserRecord| {
            let token = issue_token(
                &state.config.jwt_secret, user, state.config.jwt_ttl,
            ).unwrap();
            let mut headers = HeaderMap::new();
            headers.insert(
                "authorization",
                format!("Bearer {token}").parse().unwrap(),
            );
            headers
        };
        // Self-referral is refused and pays nothing.
        let resp = referral_claim(
            State(state.clone()), headers_for(&inviter),
            Json(ReferralClaimRequest { code: "inviter1".into() }),
        ).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(state.wallets.balance(inviter.id).await.unwrap(), 0);
        // New friend registers with the code: inviter +500.
        let resp = referral_claim(
            State(state.clone()), headers_for(&friend),
            Json(ReferralClaimRequest { code: "Inviter1".into() }),
        ).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(state.wallets.balance(inviter.id).await.unwrap(), 500);
        // Replay / second code from the same friend pays nothing.
        let resp = referral_claim(
            State(state.clone()), headers_for(&friend),
            Json(ReferralClaimRequest { code: "inviter1".into() }),
        ).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(state.wallets.balance(inviter.id).await.unwrap(), 500);
        assert_eq!(REFERRAL_REWARD_SHAHI, 500);
    }

    #[test]
    fn system_win_prize_is_fixed_regardless_of_human_count() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();
        // One human winner + bot partner (bot seat = null):
        // exactly 100 from the system, not a share of entries.
        let players = serde_json::json!([a.to_string(), c.to_string(), null, null]);
        assert_eq!(system_win_payouts(&players, 0, 100), vec![(a, 100)]);
        // Two human winners: each still exactly 100.
        let players = serde_json::json!([
            a.to_string(), c.to_string(), b.to_string(), Uuid::new_v4().to_string()
        ]);
        assert_eq!(
            system_win_payouts(&players, 0, 100),
            vec![(a, 100), (b, 100)]
        );
        // Two-player match, single winner: still exactly 100.
        let players = serde_json::json!([a.to_string(), c.to_string()]);
        assert_eq!(system_win_payouts(&players, 1, 100), vec![(c, 100)]);
        // Removed player (90s away / third light): their seat
        // is recorded as "bot", so even when that team wins
        // they get no prize — only the human partner does
        // (same as voluntary leaving, owner 2026-12-27).
        let players = serde_json::json!(["bot", c.to_string(), b.to_string(), "bot"]);
        assert_eq!(system_win_payouts(&players, 0, 100), vec![(b, 100)]);
    }

    #[test]
    fn stake_tiers_entry_and_fixed_system_prize() {
        // Every tier: entry 50/200/500, prize exactly 2x per
        // human winner, independent of human/bot count.
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        for (entry, prize) in [(50, 100), (200, 400), (500, 1000)] {
            for game in [GameKind::Hokm, GameKind::Shelem, GameKind::Haft] {
                for player_count in [2, 4] {
                    let mut value = RoomRules::parse(game, None).unwrap().to_json();
                    value["player_count"] = serde_json::json!(player_count);
                    value["stake_entry"] = serde_json::json!(entry);
                    let rules = RoomRules::parse(game, Some(value)).unwrap();
                    assert_eq!(rules.stake_entry(), entry);
                    assert_eq!(rules.stake_prize(), prize);
                    assert_eq!(rules.to_json()["stake_entry"], entry);
                }
            }
            // One human winner (bot partner): full tier prize.
            let players =
                serde_json::json!([a.to_string(), b.to_string(), null, null]);
            assert_eq!(
                system_win_payouts(&players, 0, prize),
                vec![(a, prize)]
            );
        }
        // Default tier is 50/100; invalid tiers are rejected.
        let rules = RoomRules::parse(GameKind::Hokm, None).unwrap();
        assert_eq!(rules.stake_entry(), 50);
        assert_eq!(rules.stake_prize(), 100);
        for bad in [0, 49, 100, 300, 1000, -50] {
            let mut value = RoomRules::parse(GameKind::Hokm, None).unwrap().to_json();
            value["stake_entry"] = serde_json::json!(bad);
            assert!(
                RoomRules::parse(GameKind::Hokm, Some(value)).is_err(),
                "stake_entry {bad} must be rejected"
            );
        }
        assert_eq!(fa_digits(500), "۵۰۰");
    }

    /// Owner 2026-12-18: inviting from the public lobby failed
    /// with «زمین بازی معتبر نیست» — the app sends the wooden
    /// table (the only table since 2026-12-17) and the server
    /// whitelist still held only the deleted table themes.
    #[test]
    fn invite_accepts_the_wooden_table() {
        assert_eq!(
            valid_invite_table_theme(Some("wooden".into())).unwrap(),
            Some("wooden".to_string())
        );
        assert_eq!(valid_invite_table_theme(None).unwrap(), None);
        // Older builds may still send a deleted theme id, and a
        // cosmetic theme must never reject the invite: every
        // value normalizes to the wooden table.
        for sent in ["kilim", "green", "bogus", ""] {
            assert_eq!(
                valid_invite_table_theme(Some(sent.into())).unwrap(),
                Some("wooden".to_string()),
                "table_theme {sent:?} must not reject the invite"
            );
        }
    }

    #[test]
    fn daily_reward_day_uses_tehran_calendar() {
        // 2026-12-14T20:29:59Z is 23:59:59 in Tehran;
        // one second later the Tehran day rolls over.
        assert_eq!(tehran_day_key(1_797_280_199), "2026-12-14");
        assert_eq!(tehran_day_key(1_797_280_200), "2026-12-15");
        assert_eq!(DAILY_REWARD_SHAHI, 50);
    }

    #[test]
    fn room_code_normalization_matches_lan_client() {
        assert_eq!(normalize_room_code(" ab3k9q "), "AB3K9Q");
        assert_eq!(normalize_room_code("AB۳K۹Q"), "AB3K9Q");
        assert_eq!(normalize_room_code("ab٣k٩q"), "AB3K9Q");
        assert_eq!(normalize_room_code("AB3K9"), "AB3K9");
        // Ambiguous chars (0/O/1/I/L) are dropped, never mapped.
        assert_eq!(normalize_room_code("AB0K9Q"), "ABK9Q");
    }


    #[tokio::test]
    async fn admin_shop_requires_token_and_locks_without_env() {
        let repo = Arc::new(InMemoryRepo::new());
        let mut config = ServerConfig::default();
        config.admin_token = Some("secret123".to_string());
        let state = AppState::new(config, repo.clone(), repo.clone(), repo.clone(),
            Arc::new(crate::repo::InMemoryPresence::new()));
        state.enable_admin(repo.clone());
        // No token header -> 401 on every admin shop endpoint guard.
        let err = match admin_authorized(&state, &HeaderMap::new()) { Ok(_) => panic!("must reject"), Err(e) => e };
        assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
        let mut headers = HeaderMap::new();
        headers.insert("x-admin-token", "secret123".parse().unwrap());
        assert!(admin_authorized(&state, &headers).is_ok());
        // ADMIN_TOKEN unset (e.g. Iran env not configured) -> locked 404.
        let locked = AppState::new(ServerConfig::default(),
            repo.clone(), repo.clone(), repo.clone(),
            Arc::new(crate::repo::InMemoryPresence::new()));
        locked.enable_admin(repo);
        let err = match admin_authorized(&locked, &headers) { Ok(_) => panic!("must lock"), Err(e) => e };
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn admin_token_normalization_forgives_phone_typing() {
        assert_eq!(normalize_admin_token("  abc123 \n"), "abc123");
        assert_eq!(normalize_admin_token("abc۱۲۳"), "abc123");
        assert_eq!(normalize_admin_token("abc١٢٣"), "abc123");
        assert_eq!(normalize_admin_token("ab\u{200c}c"), "abc");
        // Panel page percent-encodes so Persian tokens fit a header.
        assert_eq!(percent_decode("%D8%B1%D9%85%D8%B2"), "رمز");
        assert_eq!(percent_decode("plain-token_1"), "plain-token_1");
    }

    /// Joining by code after another (finished) game: the code
    /// opens a fresh waiting room instead of room_full, and a
    /// stale seat / departed entry from the old game does not
    /// block the joiner.
    #[tokio::test]
    async fn join_code_after_finished_game_opens_fresh_room() {
        let repo = Arc::new(InMemoryRepo::new());
        let state = AppState::new(
            ServerConfig::default(),
            repo.clone(),
            repo.clone(),
            repo.clone(),
            Arc::new(crate::repo::InMemoryPresence::new()),
        );
        let joiner = Uuid::new_v4();
        let old_room_id = Uuid::new_v4();
        let code = "ABC234".to_string();
        {
            let mut reg = state.registry.lock().expect("registry lock");
            reg.code_to_room.insert(code.clone(), old_room_id);
            reg.user_seat.insert(joiner, (old_room_id, 2));
            reg.rooms.insert(
                old_room_id,
                Room {
                    code: Some(code.clone()),
                    rules: RoomRules::online_default(GameKind::Hokm),
                    table_theme: None,
                    settings: RoomSettings {
                        bot_fill: true,
                        bot_fill_timeout_ms: 8_000,
                        turn_timeout_ms: 15_000,
                    },
                    host: Uuid::new_v4(),
                    seeded: false,
                    level_hint: 3,
                    status: RoomStatus::Finished,
                    seats: [
                        Occupant::Bot(1),
                        Occupant::Bot(2),
                        Occupant::Human {
                            user_id: joiner,
                            display_name: "مهران".into(),
                            level: 3,
                            tx: None,
                            away_since: None,
                        },
                        Occupant::Bot(3),
                    ],
                    table_tx: None,
                    departed: vec![joiner],
                },
            );
        }
        let (tx, mut rx) = mpsc::channel::<String>(16);
        state
            .join_room(joiner, "مهران", &tx, &code)
            .await
            .expect("join by code after finished game");
        let frame = rx.recv().await.expect("room_state frame");
        let value: serde_json::Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(value["type"], "room_state");
        assert_eq!(value["status"], "waiting");
        assert_eq!(value["your_seat"], 0);
        let reg = state.registry.lock().expect("registry lock");
        let new_room_id = reg.code_to_room[&code];
        assert_ne!(new_room_id, old_room_id, "code now points at the fresh room");
        assert_eq!(reg.user_seat[&joiner], (new_room_id, 0));
    }

    /// Disconnect at the start moment: begin_match must not
    /// seat the dead human (no dead seat / burned lights);
    /// the entry is refunded and the room returns to waiting
    /// with the dead seat freed.
    #[tokio::test]
    async fn begin_match_with_offline_human_refunds_and_waits() {
        let repo = Arc::new(InMemoryRepo::new());
        let state = AppState::new(
            ServerConfig::default(),
            repo.clone(),
            repo.clone(),
            repo.clone(),
            Arc::new(crate::repo::InMemoryPresence::new()),
        );
        let host = Uuid::new_v4();
        let room_id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel::<String>(16);
        {
            let mut reg = state.registry.lock().expect("registry lock");
            // Host seated with a socket, but NOT online: they
            // dropped during the start-moment wallet phase.
            reg.user_seat.insert(host, (room_id, 0));
            reg.rooms.insert(
                room_id,
                Room {
                    code: Some("ABC234".into()),
                    rules: RoomRules::online_default(GameKind::Hokm),
                    table_theme: None,
                    settings: RoomSettings {
                        bot_fill: true,
                        bot_fill_timeout_ms: 8_000,
                        turn_timeout_ms: 15_000,
                    },
                    host,
                    seeded: false,
                    level_hint: 3,
                    status: RoomStatus::Waiting,
                    seats: [
                        Occupant::Human {
                            user_id: host,
                            display_name: "مهران".into(),
                            level: 3,
                            tx: Some(tx),
                            away_since: None,
                        },
                        Occupant::Empty,
                        Occupant::Empty,
                        Occupant::Empty,
                    ],
                    table_tx: None,
                    departed: Vec::new(),
                },
            );
        }
        state.begin_match(room_id).await;
        {
            let reg = state.registry.lock().expect("registry lock");
            // No humans left: room closed, seat freed, no table.
            assert!(!reg.rooms.contains_key(&room_id));
            assert!(!reg.user_seat.contains_key(&host));
            assert!(!reg.entry_paid.contains_key(&room_id));
        }
        // Starter 200 - entry 50 + refund 50 = 200: شاهی intact.
        assert_eq!(state.wallets.balance(host).await.unwrap(), 200);
    }

    /// Wheel entry ticket: pays the online entry instead of
    /// شاهی (even at zero balance), consumed exactly once when
    /// the match starts; an aborted start restores it.
    #[tokio::test]
    async fn entry_ticket_pays_entry_once_and_abort_restores_it() {
        async fn setup(online: bool) -> (Arc<AppState>, Uuid, Uuid) {
            let repo = Arc::new(InMemoryRepo::new());
            let state = AppState::new(
                ServerConfig::default(),
                repo.clone(),
                repo.clone(),
                repo.clone(),
                Arc::new(crate::repo::InMemoryPresence::new()),
            );
            let host = Uuid::new_v4();
            let room_id = Uuid::new_v4();
            // Zero balance (starter already spent) + one ticket.
            state.wallets.credit(host, 200, "starter", Some("starter")).await.unwrap();
            state.wallets.debit(host, 200, "shop_purchase", Some("drain")).await.unwrap();
            state.wallets.grant_entry_ticket(host, "wheel:d:req-1").await.unwrap();
            let (tx, _rx) = mpsc::channel::<String>(64);
            // Keep the receiver alive via a leaked clone holder:
            // the seat tx must stay sendable during begin_match.
            std::mem::forget(_rx);
            let mut reg = state.registry.lock().expect("registry lock");
            reg.user_seat.insert(host, (room_id, 0));
            if online {
                reg.online.insert(host, ("مهران".into(), tx.clone()));
            }
            reg.rooms.insert(
                room_id,
                Room {
                    code: Some("ABC234".into()),
                    rules: RoomRules::online_default(GameKind::Hokm),
                    table_theme: None,
                    settings: RoomSettings {
                        bot_fill: true,
                        bot_fill_timeout_ms: 8_000,
                        turn_timeout_ms: 15_000,
                    },
                    host,
                    seeded: false,
                    level_hint: 3,
                    status: RoomStatus::Waiting,
                    seats: [
                        Occupant::Human {
                            user_id: host,
                            display_name: "مهران".into(),
                            level: 3,
                            tx: Some(tx),
                            away_since: None,
                        },
                        Occupant::Empty,
                        Occupant::Empty,
                        Occupant::Empty,
                    ],
                    table_tx: None,
                    departed: Vec::new(),
                },
            );
            drop(reg);
            (state, host, room_id)
        }

        // Abort (host dropped before start): ticket restored,
        // balance untouched — no double charge on the retry.
        let (state, host, room_id) = setup(false).await;
        state.begin_match(room_id).await;
        assert_eq!(state.wallets.entry_ticket_count(host).await.unwrap(), 1);
        assert_eq!(state.wallets.balance(host).await.unwrap(), 0);

        // Start: ticket consumed once, zero شاهی debited.
        let (state, host, room_id) = setup(true).await;
        state.begin_match(room_id).await;
        assert_eq!(state.wallets.entry_ticket_count(host).await.unwrap(), 0);
        assert_eq!(state.wallets.balance(host).await.unwrap(), 0);
        {
            let reg = state.registry.lock().expect("registry lock");
            let room = reg.rooms.get(&room_id).expect("room survives start");
            assert!(room.table_tx.is_some(), "match started on ticket entry");
        }
    }
}
