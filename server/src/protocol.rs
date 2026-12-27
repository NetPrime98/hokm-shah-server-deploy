//! Wire protocol types. See `docs/protocol.md`.
//!
//! Every message is JSON with `"v": 1` and a `"type"` tag. Client intents
//! never carry a seat — the server derives it from the connection.
//! Server `state` messages carry only the receiving seat's engine
//! projection; hidden cards and the seed are never serialized.

use hokm_engine::{Card, HaftVaChaharRuleSet, HokmRuleSet, ShelemRuleSet, Suit};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const PROTOCOL_VERSION: u64 = 1;
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;

/// Which game a room plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GameKind {
    Hokm,
    Shelem,
    /// هفت و چهار (Haft va Chahar / Pasur), wire name `"haft"`.
    Haft,
}

impl GameKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            GameKind::Hokm => "hokm",
            GameKind::Shelem => "shelem",
            GameKind::Haft => "haft",
        }
    }
}

/// The engine rule set for a room, by game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoomRulesKind {
    Hokm(HokmRuleSet),
    Shelem(ShelemRuleSet),
    Haft(HaftVaChaharRuleSet),
}

/// A validated room rule set (user-configurable, engine-validated).
///
/// `player_count` (2 or 4, default 4) rides inside the rules JSON for
/// every game. It is extracted here as well as living in the engine
/// rule set, so room seating/queues can size the table before the
/// engine state exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomRules {
    kind: RoomRulesKind,
    player_count: u8,
    /// Stake tier entry (شاهی): 50 | 200 | 500 (owner 2026-12-15).
    /// Rides inside the rules JSON like `player_count`; the fixed
    /// system win prize is exactly twice the entry.
    stake_entry: i64,
}

/// The only valid online stake tiers (entry شاهی). Prize per
/// human winner is fixed at 2x entry, paid by the system.
pub const STAKE_TIERS: [i64; 3] = [50, 200, 500];

impl RoomRules {
    pub fn game(&self) -> GameKind {
        match self.kind {
            RoomRulesKind::Hokm(_) => GameKind::Hokm,
            RoomRulesKind::Shelem(_) => GameKind::Shelem,
            RoomRulesKind::Haft(_) => GameKind::Haft,
        }
    }

    pub fn kind(&self) -> &RoomRulesKind {
        &self.kind
    }

    /// Seats at this room's table: 2 or 4 (contiguous seats `0..n`).
    pub fn player_count(&self) -> u8 {
        self.player_count
    }

    /// Stake tier entry fee (شاهی) for this room.
    pub fn stake_entry(&self) -> i64 {
        self.stake_entry
    }

    /// Fixed system-funded prize per human winner (شاهی).
    pub fn stake_prize(&self) -> i64 {
        self.stake_entry * 2
    }

    /// Match target chosen for the room (امتیاز پایان بازی).
    pub fn target_points(&self) -> u32 {
        match &self.kind {
            RoomRulesKind::Hokm(r) => r.match_target_points,
            RoomRulesKind::Shelem(r) => r.match_target_points,
            RoomRulesKind::Haft(r) => r.match_target_points,
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        let mut value = match &self.kind {
            RoomRulesKind::Hokm(r) => serde_json::to_value(r).unwrap_or_default(),
            RoomRulesKind::Shelem(r) => serde_json::to_value(r).unwrap_or_default(),
            RoomRulesKind::Haft(r) => serde_json::to_value(r).unwrap_or_default(),
        };
        if let Some(obj) = value.as_object_mut() {
            obj.insert("player_count".into(), serde_json::json!(self.player_count));
            obj.insert("stake_entry".into(), serde_json::json!(self.stake_entry));
        }
        value
    }

    /// The only match targets an online room may use (owner
    /// 2026-12-16/18): online games finish fast in all three
    /// games — quick match, private rooms and public-lobby
    /// invites alike. Long targets (Hokm 7/10/15, Shelem 1165,
    /// Haft 104) stay offline/nearby only and are rejected here.
    pub fn online_targets(game: GameKind) -> &'static [u32] {
        match game {
            GameKind::Hokm => &[3, 5],
            GameKind::Shelem => &[330, 615],
            GameKind::Haft => &[62],
        }
    }

    /// Short online defaults (owner 2026-12-16/18): online games
    /// finish fast — Hokm 3, Shelem 330, Haft 62. Seeded persona
    /// rooms and any server-created table use these, never the
    /// long offline defaults (7 / 1165).
    pub fn online_default(game: GameKind) -> Self {
        let target = Self::online_targets(game)[0];
        let mut value = Self::parse(game, None)
            .expect("default rules parse")
            .to_json();
        value["match_target_points"] = serde_json::json!(target);
        Self::parse(game, Some(value)).expect("short online rules parse")
    }

    /// Parses + validates client-supplied online rules for
    /// `game`. `None` means the short online defaults (4 players,
    /// Hokm 3 / Shelem 330 / Haft 62).
    pub fn parse(game: GameKind, value: Option<serde_json::Value>) -> Result<Self, ProtocolError> {
        let invalid = || ProtocolError::new("invalid_rules", "قوانین بازی معتبر نیست");
        // player_count: 2|4, default 4. Read it before handing the JSON
        // to the engine rule set (which also carries/validates it).
        let player_count = match value.as_ref().and_then(|v| v.get("player_count")) {
            None => 4,
            Some(v) => match v.as_u64() {
                Some(2) => 2,
                Some(4) => 4,
                _ => return Err(invalid()),
            },
        };
        // stake_entry: one of STAKE_TIERS, default 50. Anything
        // else is rejected server-side, never silently repriced.
        let stake_entry = match value.as_ref().and_then(|v| v.get("stake_entry")) {
            None => 50,
            Some(v) => match v.as_i64() {
                Some(e) if STAKE_TIERS.contains(&e) => e,
                _ => return Err(invalid()),
            },
        };
        // Online target: only the short targets, in every online
        // path (quick match, private room, lobby invite). A
        // missing target means the short default, never the long
        // offline default; a long target is rejected, not
        // silently shortened.
        let value = {
            // No rules at all: engine defaults, but with the
            // short online target replacing the long offline one
            // baked into those defaults (7 / 1165).
            let (mut value, from_default) = match value {
                Some(v) => (v, false),
                None => (
                    match game {
                        GameKind::Hokm => serde_json::to_value(HokmRuleSet::default()),
                        GameKind::Shelem => serde_json::to_value(ShelemRuleSet::default()),
                        GameKind::Haft => serde_json::to_value(HaftVaChaharRuleSet::default()),
                    }
                    .map_err(|_| invalid())?,
                    true,
                ),
            };
            let obj = value.as_object_mut().ok_or_else(invalid)?;
            match obj.get("match_target_points") {
                None => {
                    obj.insert(
                        "match_target_points".into(),
                        serde_json::json!(Self::online_targets(game)[0]),
                    );
                }
                Some(_) if from_default => {
                    obj.insert(
                        "match_target_points".into(),
                        serde_json::json!(Self::online_targets(game)[0]),
                    );
                }
                Some(t) => {
                    let ok = t
                        .as_u64()
                        .filter(|t| *t <= u32::MAX as u64)
                        .map(|t| Self::online_targets(game).contains(&(t as u32)))
                        .unwrap_or(false);
                    if !ok {
                        return Err(invalid());
                    }
                }
            }
            Some(value)
        };
        // Online rules are always the standard preset for the
        // seat count (audit 2026-12-19): only player_count, the
        // short target and stake_entry come from the client. A
        // modified client must not impose non-standard scoring or
        // bidding on quick-match strangers, and 2-player Shelem
        // must use its preset (اعلام 65, شلم 240), not the
        // 4-player defaults with player_count flipped.
        let target = value
            .as_ref()
            .and_then(|v| v.get("match_target_points"))
            .and_then(|t| t.as_u64())
            .map(|t| t as u32)
            .unwrap_or(Self::online_targets(game)[0]);
        let kind = match game {
            GameKind::Hokm => RoomRulesKind::Hokm(HokmRuleSet {
                match_target_points: target,
                player_count,
                ..HokmRuleSet::default()
            }),
            GameKind::Shelem => RoomRulesKind::Shelem(ShelemRuleSet {
                match_target_points: target,
                ..if player_count == 2 {
                    ShelemRuleSet::two_player()
                } else {
                    ShelemRuleSet::default()
                }
            }),
            GameKind::Haft => RoomRulesKind::Haft(HaftVaChaharRuleSet {
                match_target_points: target,
                player_count,
                ..HaftVaChaharRuleSet::default()
            }),
        };
        Ok(RoomRules { kind, player_count, stake_entry })
    }
}

/// Room settings supplied at creation / queue time, bounds-checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoomSettings {
    /// Fill empty seats with bots (host start / quick-match timeout).
    pub bot_fill: bool,
    /// Quick-match: wait this long for humans before bot-filling.
    pub bot_fill_timeout_ms: u64,
    /// Per-turn clock for human seats.
    pub turn_timeout_ms: u64,
}

impl RoomSettings {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if !(50..=300_000).contains(&self.turn_timeout_ms) {
            return Err(ProtocolError::new(
                "invalid_settings",
                "زمان هر نوبت معتبر نیست",
            ));
        }
        if self.bot_fill_timeout_ms > 600_000 {
            return Err(ProtocolError::new(
                "invalid_settings",
                "زمان انتظار معتبر نیست",
            ));
        }
        Ok(())
    }
}

/// A player intent. No seat: the server knows who sent it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Intent {
    /// Hokm: حاکم chooses حکم (trump).
    ChooseTrump { suit: Suit },
    /// Play a card. Hokm/Shelem: into the current دست (trick),
    /// `capture` must be empty. Haft va Chahar: `capture` is the exact
    /// set of زمین (table) cards taken with it (empty = trail, legal
    /// only when no capture exists under standard rules).
    PlayCard {
        card: Card,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        capture: Vec<Card>,
    },
    /// Haft va Chahar alias for `play_card` with a capture set.
    PlayCardCapture { card: Card, capture: Vec<Card> },
    /// Shelem: اعلام (bid).
    Bid { amount: u32 },
    /// Shelem: پاس (pass, final).
    Pass,
    /// Shelem: declarer discards face down.
    Discard { cards: Vec<Card> },
}

impl Intent {
    pub fn game(&self) -> Option<GameKind> {
        match self {
            Intent::ChooseTrump { .. } => Some(GameKind::Hokm),
            Intent::Bid { .. } | Intent::Pass | Intent::Discard { .. } => Some(GameKind::Shelem),
            Intent::PlayCardCapture { .. } => Some(GameKind::Haft),
            Intent::PlayCard { .. } => None, // all games (capture: haft only)
        }
    }
}

/// Client → server messages.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    CreateRoom {
        game: GameKind,
        #[serde(default)]
        rules: Option<serde_json::Value>,
        #[serde(default)]
        bot_fill: Option<bool>,
        #[serde(default)]
        bot_fill_timeout_ms: Option<u64>,
        #[serde(default)]
        turn_timeout_ms: Option<u64>,
    },
    JoinRoom {
        code: String,
    },
    QuickMatch {
        game: GameKind,
        #[serde(default)]
        rules: Option<serde_json::Value>,
        #[serde(default)]
        bot_fill_timeout_ms: Option<u64>,
        #[serde(default)]
        turn_timeout_ms: Option<u64>,
    },
    LeaveQueue,
    StartRoom,
    LeaveRoom,
    /// App went to background (away=true) / came back. While a
    /// human is away the match pauses; bots must not play it
    /// without them (owner 2026-12-15).
    Presence {
        away: bool,
    },
    Action {
        seq: u64,
        action: Intent,
    },
    Resync,
    Ping,
    /// Free-text table chat (max 200 chars, profanity-filtered).
    Chat {
        text: String,
    },
    /// Preset quick phrase / emoji by id (see `chat::QUICK_PHRASES`).
    QuickChat {
        phrase_id: String,
    },
    /// Mute/unmute a seat's chat for this user.
    Mute {
        seat: u8,
        muted: bool,
    },
    /// Report a seat (stored via the moderation repository).
    Report {
        seat: u8,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Join the public lobby chat (چت عمومی).
    LobbyJoin,
    LobbyLeave,
    LobbyChat {
        text: String,
    },
    /// Create a waiting room and invite everyone in the public
    /// lobby to join it with one tap.
    LobbyInvite {
        game: GameKind,
        /// Room rules chosen by the inviter (player_count 2|4,
        /// match_target_points, …); None = standard defaults.
        #[serde(default)]
        rules: Option<serde_json::Value>,
        /// Table theme id chosen by the inviter (زمین بازی).
        #[serde(default)]
        table_theme: Option<String>,
    },
    LobbyMute {
        user_id: Uuid,
        muted: bool,
    },
    LobbyReport {
        user_id: Uuid,
        #[serde(default)]
        reason: Option<String>,
    },
    FriendRequest {
        user_id: Uuid,
    },
    FriendAccept {
        user_id: Uuid,
    },
    FriendDecline {
        user_id: Uuid,
    },
    FriendList,
    /// Invite a friend to your waiting room (uses its code).
    GameInvite {
        user_id: Uuid,
    },
}

/// Public user presence for lobby/friends (no private data).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicUser {
    pub user_id: Uuid,
    pub display_name: String,
    pub online: bool,
}

/// Parses one client text frame, enforcing size + protocol version.
pub fn parse_client_msg(text: &str) -> Result<ClientMsg, ProtocolError> {
    if text.len() > MAX_MESSAGE_BYTES {
        return Err(ProtocolError::malformed());
    }
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|_| ProtocolError::malformed())?;
    match value.get("v").and_then(|v| v.as_u64()) {
        Some(PROTOCOL_VERSION) => {}
        Some(_) => {
            return Err(ProtocolError::new(
                "unsupported_version",
                "نسخه برنامه پشتیبانی نمی‌شود",
            ))
        }
        None => return Err(ProtocolError::malformed()),
    }
    serde_json::from_value(value).map_err(|_| ProtocolError::malformed())
}

/// Public seat presence, safe for every client.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeatInfo {
    pub seat: u8,
    /// "human" | "empty". Persona seats also report
    /// "human": the kind must never leak which seats
    /// are bots (audit 2026-12-24, owner rule: online
    /// bots carry no bot label anywhere).
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Account id for the add-friend button (owner 2026-12-21).
    /// Personas carry their stable pseudo id, indistinguishable
    /// from a human id; never displayed by the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<uuid::Uuid>,
    /// Avatar / level / rating shown beside the name (personas
    /// carry their fixed values; humans when known).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rating: Option<i64>,
    pub connected: bool,
    pub afk: bool,
    /// Turn-timer warnings used (0..=3): the client shows three
    /// lights above the avatar and one goes dark per expired
    /// 15s turn timer (owner 2026-12-27); at 3 the player is
    /// removed from the room and a bot takes the seat. Bots
    /// carry the same lights and keep them lit by playing in time.
    #[serde(default)]
    pub warnings: u8,
}

impl SeatInfo {
    pub fn empty(seat: u8) -> Self {
        Self {
            seat,
            kind: "empty".into(),
            display_name: None,
            user_id: None,
            avatar_id: None,
            level: None,
            rating: None,
            connected: false,
            afk: false,
            warnings: 0,
        }
    }
    /// A fixed online persona (owner 2026-12-16): stable
    /// username/avatar/level/rating, same person every match.
    pub fn bot(seat: u8, persona_index: usize) -> Self {
        let persona = crate::personas::persona(persona_index);
        // Same wire shape as a human seat (audit 2026-12-24):
        // kind "human", a profile-chain avatar id, level
        // present, rating absent (humans send no seat rating).
        Self {
            seat,
            kind: "human".into(),
            display_name: Some(persona.username.to_string()),
            user_id: Some(crate::personas::persona_user_id(persona_index)),
            avatar_id: Some(crate::personas::profile_avatar_id(persona_index)),
            level: Some(persona.level),
            rating: None,
            connected: true,
            afk: false,
            warnings: 0,
        }
    }
    pub fn human(
        seat: u8,
        user_id: uuid::Uuid,
        display_name: &str,
        connected: bool,
        afk: bool,
        level: i64,
    ) -> Self {
        Self::human_warnings(seat, user_id, display_name, connected, afk, 0, level)
    }
    pub fn human_warnings(
        seat: u8,
        user_id: uuid::Uuid,
        display_name: &str,
        connected: bool,
        afk: bool,
        warnings: u8,
        level: i64,
    ) -> Self {
        Self {
            seat,
            kind: "human".into(),
            display_name: Some(display_name.to_string()),
            user_id: Some(user_id),
            // Present like a persona seat (0 = default Simorgh;
            // the account's chosen profile is not plumbed to
            // seats yet, so this preserves today's rendering).
            avatar_id: Some(0),
            // Humans carry their level too (owner screenshot
            // 2026-12-21: personas had ⭐, the human had none).
            level: Some(level.max(1)),
            rating: None,
            connected,
            afk,
            warnings,
        }
    }
}

/// Server → client messages. Serialized with `"v":1` injected.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Welcome {
        user_id: Uuid,
    },
    RoomState {
        room_id: Uuid,
        code: Option<String>,
        game: GameKind,
        /// "waiting" | "playing" | "finished"
        status: String,
        your_seat: Option<u8>,
        /// Seats at the table (2 or 4); `seats` has this many entries.
        player_count: u8,
        /// Host-chosen table theme id, when the room has one.
        #[serde(skip_serializing_if = "Option::is_none")]
        table_theme: Option<String>,
        /// Stake tier: entry fee (شاهی) for this room.
        stake_entry: i64,
        /// Fixed system prize per human winner (شاهی).
        stake_prize: i64,
        seats: Vec<SeatInfo>,
    },
    QueueState {
        game: GameKind,
        waiting: usize,
        player_count: u8,
    },
    /// Full per-seat state. `view` is the engine projection for the
    /// receiving seat only; `events` are public engine events.
    State {
        room_id: Uuid,
        game: GameKind,
        your_seat: u8,
        #[serde(skip_serializing_if = "Option::is_none")]
        ack_seq: Option<u64>,
        view: serde_json::Value,
        events: serde_json::Value,
        seats: Vec<SeatInfo>,
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_deadline_ms: Option<i64>,
        /// Server-authoritative "is it really your turn": false
        /// for a spectator even when the bot playing their seat
        /// is on turn (the engine view's turn seat still equals
        /// their seat, which made the client show «نوبت توئه»).
        #[serde(default)]
        your_turn: bool,
        /// True when the receiving user's turn timer expired and a
        /// bot took their seat (owner 2026-12-18): spectator only —
        /// watch or leave, no kri, no moves, no reward.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        spectator: bool,
    },
    Ack {
        seq: u64,
        duplicate: bool,
    },
    /// Server-authoritative شاهی balance. Sent on (re)connect,
    /// after the entry debit, and after match-end prize / abort
    /// refund, so the client never has to guess or locally add
    /// a prize the server may not have paid (desync fix). The
    /// client must SET its displayed balance to this value,
    /// never add to it.
    Wallet {
        balance_shahi: i64,
    },
    /// Table chat relay. Carries no game state.
    Chat {
        seat: u8,
        display_name: String,
        /// "text" | "quick"
        kind: String,
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        phrase_id: Option<String>,
    },
    ReportAck,
    LobbyChat {
        /// Monotonic lobby message id: lets clients dedupe the
        /// history replayed on reconnect (returning from another
        /// app must resync, not duplicate).
        id: u64,
        user_id: Uuid,
        display_name: String,
        text: String,
    },
    /// Public-lobby game invite: join `code` with one tap.
    LobbyInvite {
        id: u64,
        from: PublicUser,
        code: String,
        game: GameKind,
        /// Seats at the invited table (2 or 4).
        player_count: u8,
        /// Host-chosen table theme id (زمین بازی), when set.
        #[serde(skip_serializing_if = "Option::is_none")]
        table_theme: Option<String>,
        /// Match target chosen by the inviter.
        target_points: u32,
        /// Stake tier entry (شاهی) chosen by the inviter.
        stake_entry: i64,
        /// Fixed system prize per human winner (شاهی).
        stake_prize: i64,
    },
    LobbyPresence {
        users: Vec<PublicUser>,
        /// Every connected user on the server (not only lobby members).
        online_count: usize,
    },
    FriendList {
        friends: Vec<PublicUser>,
        incoming: Vec<PublicUser>,
        outgoing: Vec<PublicUser>,
    },
    FriendRequestReceived {
        from: PublicUser,
    },
    GameInvite {
        from: PublicUser,
        code: String,
    },
    Error {
        code: String,
        message_fa: String,
    },
    Pong,
}

impl ServerMsg {
    pub fn error(code: &str, message_fa: &str) -> Self {
        ServerMsg::Error {
            code: code.to_string(),
            message_fa: message_fa.to_string(),
        }
    }

    /// Serializes to a wire frame with the protocol version injected.
    pub fn to_wire(&self) -> String {
        let mut value = serde_json::to_value(self).unwrap_or_else(|_| serde_json::json!({}));
        if let Some(obj) = value.as_object_mut() {
            obj.insert("v".into(), serde_json::json!(PROTOCOL_VERSION));
        }
        value.to_string()
    }
}

/// A protocol-level error with a stable code + Persian user message.
#[derive(Debug, Clone)]
pub struct ProtocolError {
    pub code: &'static str,
    pub message_fa: std::borrow::Cow<'static, str>,
}

impl ProtocolError {
    pub fn new(code: &'static str, message_fa: impl Into<std::borrow::Cow<'static, str>>) -> Self {
        Self { code, message_fa: message_fa.into() }
    }
    pub fn malformed() -> Self {
        Self::new("malformed_message", "پیام نامعتبر است")
    }
    pub fn to_server_msg(&self) -> ServerMsg {
        ServerMsg::error(self.code, &self.message_fa)
    }
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message_fa)
    }
}

impl std::error::Error for ProtocolError {}

#[cfg(test)]
mod tests {
    #[test]
    fn persona_seat_shape_matches_human() {
        // Audit 2026-12-24: a persona seat must be
        // indistinguishable from a human seat on the wire —
        // same kind, same field set, avatar in the human
        // profile range, no rating field humans lack.
        let bot = serde_json::to_value(super::SeatInfo::bot(1, 0)).unwrap();
        let human = serde_json::to_value(super::SeatInfo::human(
            0,
            uuid::Uuid::new_v4(),
            "مهران",
            true,
            false,
            5,
        ))
        .unwrap();
        assert_eq!(bot["kind"], "human");
        assert_eq!(human["kind"], "human");
        let bot_keys: std::collections::BTreeSet<&str> =
            bot.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        let human_keys: std::collections::BTreeSet<&str> =
            human.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        assert_eq!(bot_keys, human_keys);
        let avatar = bot["avatar_id"].as_i64().unwrap();
        assert!(
            (101..=158).contains(&avatar) || (201..=258).contains(&avatar),
            "persona avatar must be a profile figure, got {avatar}"
        );
        assert!(bot.get("rating").is_none());
        assert!(human.get("rating").is_none());
    }

    use super::*;

    #[test]
    fn parses_valid_messages() {
        let msg = parse_client_msg(r#"{"v":1,"type":"ping"}"#).unwrap();
        assert!(matches!(msg, ClientMsg::Ping));
        // Lobby invite with chosen options: 2 players, table, target.
        let msg = parse_client_msg(
            r#"{"v":1,"type":"lobby_invite","game":"hokm","rules":{"player_count":2,"match_target_points":3},"table_theme":"kilim"}"#,
        )
        .unwrap();
        assert!(matches!(
            msg,
            ClientMsg::LobbyInvite {
                game: GameKind::Hokm,
                table_theme: Some(ref t),
                ..
            } if t == "kilim"
        ));
        let msg = parse_client_msg(
            r#"{"v":1,"type":"action","seq":3,"action":{"kind":"bid","amount":115}}"#,
        )
        .unwrap();
        match msg {
            ClientMsg::Action { seq, action } => {
                assert_eq!(seq, 3);
                assert_eq!(action, Intent::Bid { amount: 115 });
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn rejects_bad_version_and_garbage() {
        assert_eq!(
            parse_client_msg(r#"{"v":2,"type":"ping"}"#)
                .unwrap_err()
                .code,
            "unsupported_version"
        );
        assert_eq!(
            parse_client_msg("not json").unwrap_err().code,
            "malformed_message"
        );
        assert_eq!(
            parse_client_msg(r#"{"type":"ping"}"#).unwrap_err().code,
            "malformed_message"
        );
        let big = "x".repeat(MAX_MESSAGE_BYTES + 1);
        assert_eq!(
            parse_client_msg(&big).unwrap_err().code,
            "malformed_message"
        );
    }

    #[test]
    fn parses_haft_messages() {
        let msg = parse_client_msg(
            r#"{"v":1,"type":"create_room","game":"haft","rules":{"player_count":2}}"#,
        )
        .unwrap();
        assert!(matches!(
            msg,
            ClientMsg::CreateRoom {
                game: GameKind::Haft,
                ..
            }
        ));
        // Canonical haft intent: play_card + capture set.
        let msg = parse_client_msg(
            r#"{"v":1,"type":"action","seq":1,"action":{"kind":"play_card","card":{"suit":"Hearts","rank":"Seven"},"capture":[{"suit":"Spades","rank":"Four"}]}}"#,
        )
        .unwrap();
        match msg {
            ClientMsg::Action { action, .. } => match action {
                Intent::PlayCard { capture, .. } => assert_eq!(capture.len(), 1),
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        }
        // Alias kind, and capture defaults to empty for hokm/shelem.
        let msg = parse_client_msg(
            r#"{"v":1,"type":"action","seq":2,"action":{"kind":"play_card_capture","card":{"suit":"Hearts","rank":"Seven"},"capture":[]}}"#,
        )
        .unwrap();
        match msg {
            ClientMsg::Action { action, .. } => {
                assert_eq!(action.game(), Some(GameKind::Haft));
            }
            other => panic!("unexpected {other:?}"),
        }
        let msg = parse_client_msg(
            r#"{"v":1,"type":"action","seq":3,"action":{"kind":"play_card","card":{"suit":"Hearts","rank":"Seven"}}}"#,
        )
        .unwrap();
        match msg {
            ClientMsg::Action { action, .. } => match action {
                Intent::PlayCard { capture, .. } => assert!(capture.is_empty()),
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn rules_parse_and_validate() {
        assert!(RoomRules::parse(GameKind::Hokm, None).is_ok());
        assert!(RoomRules::parse(GameKind::Shelem, None).is_ok());
        assert!(RoomRules::parse(GameKind::Haft, None).is_ok());
        assert_eq!(
            RoomRules::parse(GameKind::Haft, None)
                .unwrap()
                .player_count(),
            4
        );
        // player_count 2 accepted for every game and round-trips to JSON.
        for game in [GameKind::Hokm, GameKind::Shelem, GameKind::Haft] {
            let mut value = RoomRules::parse(game, None).unwrap().to_json();
            value["player_count"] = serde_json::json!(2);
            let parsed = RoomRules::parse(game, Some(value)).unwrap();
            assert_eq!(parsed.player_count(), 2);
            assert_eq!(parsed.to_json()["player_count"], 2);
        }
        // player_count other than 2|4 is invalid.
        let mut value = RoomRules::parse(GameKind::Haft, None).unwrap().to_json();
        value["player_count"] = serde_json::json!(3);
        assert_eq!(
            RoomRules::parse(GameKind::Haft, Some(value))
                .unwrap_err()
                .code,
            "invalid_rules"
        );
        // Client rule fields are ignored online (standard preset,
        // audit 2026-12-19): crafted sur exceptions / scoring
        // cannot reach strangers.
        let bad = serde_json::to_value(HaftVaChaharRuleSet {
            cards_per_deal: 5,
            sur_points: 999,
            // Crafted Jack-sur: online a سرباز clear is never سور.
            sur_not_with_jack: false,
            sur_cancels_opponent: true,
            ..Default::default()
        })
        .unwrap();
        let parsed = RoomRules::parse(GameKind::Haft, Some(bad)).unwrap();
        assert_eq!(parsed.to_json()["sur_points"], 5);
        assert_eq!(parsed.to_json()["sur_not_with_jack"], true);
        assert_eq!(parsed.to_json()["sur_cancels_opponent"], false);
        assert_eq!(parsed.to_json()["cards_per_deal"], 4);
        // Custom valid rules.
        let custom = serde_json::to_value(HokmRuleSet {
            match_target_points: 3,
            ..Default::default()
        })
        .unwrap();
        assert!(RoomRules::parse(GameKind::Hokm, Some(custom)).is_ok());
        // Crafted kot values are standardized too.
        let bad = serde_json::to_value(HokmRuleSet {
            kot_points: 0,
            match_target_points: 3,
            ..Default::default()
        })
        .unwrap();
        let parsed = RoomRules::parse(GameKind::Hokm, Some(bad)).unwrap();
        assert_eq!(parsed.to_json()["kot_points"], 2);
        // 2-player Shelem preset: اعلام 65, شلم 240.
        let mut value = RoomRules::parse(GameKind::Shelem, None).unwrap().to_json();
        value["player_count"] = serde_json::json!(2);
        value["match_target_points"] = serde_json::json!(330);
        let parsed = RoomRules::parse(GameKind::Shelem, Some(value)).unwrap();
        assert_eq!(parsed.to_json()["min_bid"], 65);
        assert_eq!(parsed.to_json()["shelem_points"], 240);
        // Wrong game's rules shape.
        let shelem = serde_json::to_value(ShelemRuleSet::default()).unwrap();
        assert!(RoomRules::parse(GameKind::Hokm, Some(shelem)).is_err());
    }

    /// Owner 2026-12-18: the online target the user picks (quick
    /// match or private room) must survive parsing exactly, in
    /// all three games — 3 must never become 7.
    #[test]
    fn chosen_online_target_is_preserved_all_games() {
        for (game, targets) in [
            (GameKind::Hokm, vec![3u32, 5]),
            (GameKind::Shelem, vec![330, 615]),
            (GameKind::Haft, vec![62]),
        ] {
            for target in targets {
                for player_count in [2u64, 4] {
                    let mut value = RoomRules::parse(game, None).unwrap().to_json();
                    value["match_target_points"] = serde_json::json!(target);
                    value["player_count"] = serde_json::json!(player_count);
                    let parsed = RoomRules::parse(game, Some(value)).unwrap();
                    assert_eq!(parsed.target_points(), target);
                    assert_eq!(parsed.to_json()["match_target_points"], target);
                }
            }
        }
        // Server-created online tables default to the short targets.
        assert_eq!(RoomRules::online_default(GameKind::Hokm).target_points(), 3);
        assert_eq!(
            RoomRules::online_default(GameKind::Shelem).target_points(),
            330
        );
        assert_eq!(RoomRules::online_default(GameKind::Haft).target_points(), 62);
    }

    /// Owner 2026-12-18: a public-lobby invite offered the long
    /// offline targets. Online parsing must reject them in all
    /// three games (invite, private room and quick match share
    /// this path) and default a missing target to the short one.
    #[test]
    fn long_online_targets_are_rejected_all_games() {
        for (game, long_targets, short_default) in [
            (GameKind::Hokm, vec![7u32, 10, 15], 3u32),
            (GameKind::Shelem, vec![1165], 330),
            (GameKind::Haft, vec![31, 104], 62),
        ] {
            // No rules at all: short default, never 7 / 1165.
            assert_eq!(
                RoomRules::parse(game, None).unwrap().target_points(),
                short_default
            );
            for target in long_targets {
                for player_count in [2u64, 4] {
                    let mut value =
                        RoomRules::parse(game, None).unwrap().to_json();
                    value["match_target_points"] = serde_json::json!(target);
                    value["player_count"] = serde_json::json!(player_count);
                    assert_eq!(
                        RoomRules::parse(game, Some(value)).unwrap_err().code,
                        "invalid_rules",
                        "{game:?} target {target} must be rejected online"
                    );
                }
            }
        }
    }

    #[test]
    fn server_msg_wire_has_version() {
        let wire = ServerMsg::Pong.to_wire();
        let value: serde_json::Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(value["v"], 1);
        assert_eq!(value["type"], "pong");
    }
}
