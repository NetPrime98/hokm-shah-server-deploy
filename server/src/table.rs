//! Table actor: one task per table owning the authoritative engine state.
//!
//! Intents are processed serially from an mpsc channel and validated
//! through the engine reducer. After every transition each human seat
//! receives only its own projection (`project` / `project_shelem` /
//! `project_haft_va_chahar`) plus public events. Hidden cards and the
//! seed never leave this module except into the server-side match
//! record at match end.

use crate::config::ServerConfig;
use crate::protocol::{
    GameKind, Intent, ProtocolError, RoomRules, RoomRulesKind, RoomSettings, SeatInfo, ServerMsg,
};
use crate::repo::{now_unix, MatchRecord};
use hokm_engine::adaptive::BotProfile;
use hokm_engine::bot::{
    casual_haft_va_chahar_actions, casual_hokm_cards, casual_shelem_cards,
    choose_action_adaptive, choose_haft_va_chahar_action_adaptive,
    choose_shelem_action_adaptive,
};
use hokm_engine::haft_va_chahar::{self, Action as HaftAction, State as HaftState};
use hokm_engine::hokm::{self, Action as HokmAction, State as HokmState};
use hokm_engine::projection::{project, project_haft_va_chahar, project_shelem, ViewPhase};
use hokm_engine::shelem::{self, Action as ShelemAction, State as ShelemState};
use hokm_engine::{Seat, Suit};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use uuid::Uuid;

/// Who sits in a seat when the match starts.
#[derive(Debug, Clone)]
pub enum SeatAssignment {
    Human { user_id: Uuid, display_name: String, level: i64 },
    /// Fixed online persona (index into personas::PERSONAS).
    Bot(usize),
}

/// Commands sent to a table actor.
#[derive(Debug)]
pub enum TableCmd {
    /// A client intent with its per-seat sequence number.
    /// `tx` identifies the sending socket: an intent queued on
    /// a socket that has since dropped / been replaced by a
    /// reconnect is stale and must be rejected, never applied
    /// to the healthy new seat.
    Intent {
        seat: u8,
        seq: u64,
        intent: Intent,
        tx: mpsc::Sender<String>,
    },
    /// (Re)attach a socket to a seat; actor replies with full resync.
    /// `away_since` is the registry's app-background stamp: a
    /// socket that reconnects while the app is still in
    /// another app must NOT clear the absence or restart the
    /// 90s clock (audit 2026-12-27).
    Connect {
        seat: u8,
        tx: mpsc::Sender<String>,
        away_since: Option<Instant>,
    },
    /// Socket dropped; the match pauses for the 90s return
    /// window, then the player is removed from the room and a
    /// bot takes the seat. Only honoured
    /// when `tx` is still the seat's current socket — a late
    /// disconnect from an old socket must not cut the healthy
    /// seat a reconnect already reattached.
    Disconnect { seat: u8, tx: mpsc::Sender<String> },
    /// App backgrounded/foregrounded. Away pauses the match.
    Presence {
        seat: u8,
        away: bool,
        tx: mpsc::Sender<String>,
    },
    /// Voluntary exit mid-match (owner 2026-12-18): bot takes
    /// the seat permanently, user cannot re-enter this match
    /// and gets no reward; play continues for everyone else.
    /// `persona_idx` is the persona the registry seated in
    /// their place; the actor seat becomes that persona so a
    /// later seeded-room joiner replaces a real bot seat.
    Leave {
        seat: u8,
        persona_idx: usize,
        tx: mpsc::Sender<String>,
    },
    /// Ask for a fresh full state for one seat.
    Resync { seat: u8, tx: mpsc::Sender<String> },
    /// Relay table chat from a seat (already sanitized/filtered).
    Chat {
        seat: u8,
        kind: String,
        text: String,
        phrase_id: Option<String>,
        tx: mpsc::Sender<String>,
    },
    /// A real human takes over a persona seat mid-game
    /// (owner 2026-12-16): same hand, same score, play goes on.
    ReplaceBot {
        seat: u8,
        user_id: Uuid,
        display_name: String,
        level: i64,
        tx: mpsc::Sender<String>,
        /// Joiner backgrounded the app while their entry debit
        /// was in flight: the seat starts absent/paused, it
        /// must not burn lights as a dead seat.
        away_since: Option<Instant>,
    },
    /// Mute/unmute `muted_seat`'s chat for `seat`.
    Mute {
        seat: u8,
        muted_seat: u8,
        muted: bool,
        tx: mpsc::Sender<String>,
    },
}

/// Messages from table actors back to the supervisor (registry + repo).
#[derive(Debug)]
pub enum ActorEvent {
    MatchFinished {
        room_id: Uuid,
        record: Box<MatchRecord>,
    },
    /// A human was removed from the room completely: away /
    /// disconnected past the 90s window, or third 15s light
    /// expired (owner 2026-12-27). The actor seat is already
    /// the persona; the registry must mark the user departed,
    /// free their seat mapping, seat the same persona, and
    /// drop them from entry-paid tracking (no refund, no
    /// prize/rating — same as voluntary leaving).
    PlayerRemoved {
        room_id: Uuid,
        seat: u8,
        user_id: Uuid,
        persona_idx: usize,
    },
}

enum GameState {
    Hokm(HokmState),
    Shelem(ShelemState),
    Haft(HaftState),
}

impl GameState {
    fn turn_seat(&self) -> Option<Seat> {
        match self {
            GameState::Hokm(state) => {
                let view = project(state, Seat(0));
                match view.phase {
                    ViewPhase::TrumpSelection => Some(view.hakem),
                    ViewPhase::Playing { turn, .. } => Some(turn),
                    ViewPhase::MatchEnd { .. } => None,
                }
            }
            GameState::Shelem(state) => {
                use hokm_engine::projection::ShelemViewPhase;
                let view = project_shelem(state, Seat(0));
                match view.phase {
                    ShelemViewPhase::Bidding { turn, .. } => Some(turn),
                    ShelemViewPhase::Discard { declarer, .. } => Some(declarer),
                    ShelemViewPhase::Playing { turn, .. } => Some(turn),
                    ShelemViewPhase::MatchEnd { .. } => None,
                }
            }
            GameState::Haft(state) => project_haft_va_chahar(state, Seat(0)).turn,
        }
    }

    fn is_over(&self) -> bool {
        match self {
            GameState::Hokm(s) => s.is_match_over(),
            GameState::Shelem(s) => s.is_match_over(),
            GameState::Haft(s) => s.is_match_over(),
        }
    }

    fn winner_team(&self) -> Option<i16> {
        let winner = match self {
            GameState::Hokm(s) => s.winner(),
            GameState::Shelem(s) => s.winner(),
            GameState::Haft(s) => s.winner(),
        };
        winner.map(|t| t.index() as i16)
    }

    fn scores_json(&self) -> serde_json::Value {
        match self {
            GameState::Hokm(s) => serde_json::json!(s.scores()),
            GameState::Shelem(s) => serde_json::json!(s.scores()),
            GameState::Haft(s) => serde_json::json!(s.scores()),
        }
    }

    /// The ONLY client-bound representation of the game for `seat`.
    fn view_json(&self, seat: Seat) -> serde_json::Value {
        match self {
            GameState::Hokm(s) => serde_json::to_value(project(s, seat)).unwrap_or_default(),
            GameState::Shelem(s) => {
                serde_json::to_value(project_shelem(s, seat)).unwrap_or_default()
            }
            GameState::Haft(s) => {
                serde_json::to_value(project_haft_va_chahar(s, seat)).unwrap_or_default()
            }
        }
    }

    /// Applies a human intent. Returns public events as JSON and the
    /// engine action as JSON (for the server-side action log).
    fn apply_intent(
        &mut self,
        seat: Seat,
        intent: &Intent,
    ) -> Result<(serde_json::Value, serde_json::Value), ProtocolError> {
        match (self, intent) {
            (GameState::Hokm(state), Intent::ChooseTrump { suit }) => {
                let action = HokmAction::ChooseTrump { seat, suit: *suit };
                let (next, events) =
                    hokm::apply_with_events(state, action).map_err(|_| illegal())?;
                *state = next;
                Ok((
                    serde_json::to_value(events).unwrap_or_default(),
                    serde_json::to_value(action).unwrap_or_default(),
                ))
            }
            (GameState::Hokm(state), Intent::PlayCard { card, capture }) if capture.is_empty() => {
                let action = HokmAction::PlayCard { seat, card: *card };
                let (next, events) =
                    hokm::apply_with_events(state, action).map_err(|_| illegal())?;
                *state = next;
                Ok((
                    serde_json::to_value(events).unwrap_or_default(),
                    serde_json::to_value(action).unwrap_or_default(),
                ))
            }
            (GameState::Shelem(state), Intent::Bid { amount }) => {
                let action = ShelemAction::Bid {
                    seat,
                    amount: *amount,
                };
                let (next, events) =
                    shelem::apply_with_events(state, action.clone()).map_err(|_| illegal())?;
                *state = next;
                Ok((
                    serde_json::to_value(events).unwrap_or_default(),
                    serde_json::to_value(action).unwrap_or_default(),
                ))
            }
            (GameState::Shelem(state), Intent::Pass) => {
                let action = ShelemAction::Pass { seat };
                let (next, events) =
                    shelem::apply_with_events(state, action.clone()).map_err(|_| illegal())?;
                *state = next;
                Ok((
                    serde_json::to_value(events).unwrap_or_default(),
                    serde_json::to_value(action).unwrap_or_default(),
                ))
            }
            (GameState::Shelem(state), Intent::Discard { cards }) => {
                let action = ShelemAction::Discard {
                    seat,
                    cards: cards.clone(),
                };
                let (next, events) =
                    shelem::apply_with_events(state, action.clone()).map_err(|_| illegal())?;
                *state = next;
                Ok((
                    serde_json::to_value(events).unwrap_or_default(),
                    serde_json::to_value(action).unwrap_or_default(),
                ))
            }
            (GameState::Shelem(state), Intent::PlayCard { card, capture })
                if capture.is_empty() =>
            {
                let action = ShelemAction::PlayCard { seat, card: *card };
                let (next, events) =
                    shelem::apply_with_events(state, action.clone()).map_err(|_| illegal())?;
                *state = next;
                Ok((
                    serde_json::to_value(events).unwrap_or_default(),
                    serde_json::to_value(action).unwrap_or_default(),
                ))
            }
            (GameState::Haft(state), Intent::PlayCard { card, capture })
            | (GameState::Haft(state), Intent::PlayCardCapture { card, capture }) => {
                let action = HaftAction::PlayCard {
                    seat,
                    card: *card,
                    capture: capture.clone(),
                };
                let (next, events) = haft_va_chahar::apply_with_events(state, action.clone())
                    .map_err(|_| illegal())?;
                *state = next;
                Ok((
                    serde_json::to_value(events).unwrap_or_default(),
                    serde_json::to_value(action).unwrap_or_default(),
                ))
            }
            _ => Err(ProtocolError::new(
                "wrong_game_action",
                "این حرکت برای این بازی نیست",
            )),
        }
    }

    /// Lets the engine bot move for `seat` (bot seat, AFK, disconnect,
    /// or turn-timeout auto-play). The bot sees only that seat's view.
    ///
    /// Stall recovery (owner 2026-12-17: «یکی از ربات ها وسط بازی
    /// دیگه ورق ننداخت»): the smart move runs panic-guarded, and if
    /// it yields no move, an illegal move, or panics, the first legal
    /// move is played instead — the turn ALWAYS advances, the match
    /// can never sit waiting on a bot that will not move.
    fn apply_bot(
        &mut self,
        seat: Seat,
        persona: Option<usize>,
        move_no: u64,
        profile: &BotProfile,
    ) -> Option<(serde_json::Value, serde_json::Value)> {
        let smart = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.apply_bot_smart(seat, persona, move_no, profile)
        }));
        match smart {
            Ok(Some(result)) => Some(result),
            Ok(None) => {
                tracing::error!(
                    seat = seat.0,
                    "bot produced no legal move; playing fallback legal move"
                );
                self.apply_fallback(seat)
            }
            Err(_) => {
                tracing::error!(
                    seat = seat.0,
                    "bot panicked; playing fallback legal move"
                );
                self.apply_fallback(seat)
            }
        }
    }

    /// First legal move for `seat`, tried against the real engine
    /// state. Only reached when the smart bot failed; correctness
    /// (a legal move, turn advances) beats strength here.
    fn apply_fallback(
        &mut self,
        seat: Seat,
    ) -> Option<(serde_json::Value, serde_json::Value)> {
        match self {
            GameState::Hokm(state) => {
                let hand = project(state, seat).own_hand;
                let mut actions: Vec<HokmAction> = Suit::ALL
                    .iter()
                    .map(|suit| HokmAction::ChooseTrump { seat, suit: *suit })
                    .collect();
                actions.extend(
                    hand.iter()
                        .map(|card| HokmAction::PlayCard { seat, card: *card }),
                );
                for action in actions {
                    if let Ok((next, events)) = hokm::apply_with_events(state, action) {
                        *state = next;
                        return Some((
                            serde_json::to_value(events).unwrap_or_default(),
                            serde_json::to_value(action).unwrap_or_default(),
                        ));
                    }
                }
                None
            }
            GameState::Shelem(state) => {
                let view = project_shelem(state, seat);
                // Pass first — except when this pass would leave
                // no bidder at all: passing forever redeals the
                // hand endlessly when every seat falls back, so
                // the last seat bids the minimum instead.
                let last_chance = matches!(
                    &view.phase,
                    hokm_engine::projection::ShelemViewPhase::Bidding {
                        current_bid: None,
                        passed,
                        ..
                    } if passed.iter().filter(|&&p| p).count()
                        >= view.rules.player_count as usize - 1
                );
                let mut bids: Vec<ShelemAction> = Vec::new();
                let mut amount = view.rules.min_bid;
                while amount <= view.rules.max_allowed_bid() {
                    bids.push(ShelemAction::Bid { seat, amount });
                    amount += view.rules.bid_step.max(1);
                }
                let mut actions: Vec<ShelemAction> = if last_chance {
                    let mut a = bids;
                    a.push(ShelemAction::Pass { seat });
                    a
                } else {
                    let mut a = vec![ShelemAction::Pass { seat }];
                    a.extend(bids);
                    a
                };
                // Discard: every 4-card combination of the hand
                // (16 choose 4 worst case, only on bot failure).
                let hand = &view.own_hand;
                for a in 0..hand.len() {
                    for b in a + 1..hand.len() {
                        for c in b + 1..hand.len() {
                            for d in c + 1..hand.len() {
                                actions.push(ShelemAction::Discard {
                                    seat,
                                    cards: vec![hand[a], hand[b], hand[c], hand[d]],
                                });
                            }
                        }
                    }
                }
                actions.extend(
                    hand.iter()
                        .map(|card| ShelemAction::PlayCard { seat, card: *card }),
                );
                for action in actions {
                    if let Ok((next, events)) =
                        shelem::apply_with_events(state, action.clone())
                    {
                        *state = next;
                        return Some((
                            serde_json::to_value(events).unwrap_or_default(),
                            serde_json::to_value(action).unwrap_or_default(),
                        ));
                    }
                }
                None
            }
            GameState::Haft(state) => {
                let view = project_haft_va_chahar(state, seat);
                for card in &view.own_hand {
                    let mut captures = haft_va_chahar::legal_captures(&view.table, *card);
                    captures.push(Vec::new());
                    for capture in captures {
                        let action = HaftAction::PlayCard {
                            seat,
                            card: *card,
                            capture,
                        };
                        if let Ok((next, events)) =
                            haft_va_chahar::apply_with_events(state, action.clone())
                        {
                            *state = next;
                            return Some((
                                serde_json::to_value(events).unwrap_or_default(),
                                serde_json::to_value(action).unwrap_or_default(),
                            ));
                        }
                    }
                }
                None
            }
        }
    }

    fn apply_bot_smart(
        &mut self,
        seat: Seat,
        persona: Option<usize>,
        move_no: u64,
        profile: &BotProfile,
    ) -> Option<(serde_json::Value, serde_json::Value)> {
        // Human mistake (owner 2026-12-16, tightened 2026-12-18):
        // occasionally a persona plays a legal but not-best card
        // from its OWN hand (projection only — hidden cards never
        // seen), at half the old rate, and ONLY from the engine's
        // sane set: never shed آس/شاه/بی‌بی, never pass up a
        // winnable trick, never trump یار. AFK/timeout seats
        // (persona None) always play the engine's move.
        let mistake = persona.is_some_and(|idx| {
            crate::personas::roll_permille(idx, move_no, 0xB07)
                < profile.mistake_permille(
                    crate::personas::persona(idx).mistake_permille,
                ) / 2
        });
        // AFK/timeout bot plays FOR the user: full strength, no
        // countering the user's own habits.
        let neutral = BotProfile::new();
        let profile = if persona.is_some() { profile } else { &neutral };
        match self {
            GameState::Hokm(state) => {
                let view = project(state, seat);
                let best = choose_action_adaptive(&view, profile)?;
                let action = if mistake {
                    if let HokmAction::PlayCard { card: best_card, .. } = best {
                        let trump = match &view.phase {
                            hokm_engine::ViewPhase::Playing { trump, .. } => *trump,
                            _ => hokm_engine::Suit::Spades,
                        };
                        let alternatives: Vec<_> = casual_hokm_cards(&view, trump)
                            .into_iter()
                            .filter(|c| *c != best_card)
                            .map(|card| HokmAction::PlayCard { seat, card })
                            .filter(|a| hokm::apply_with_events(&state.clone(), *a).is_ok())
                            .collect();
                        if alternatives.is_empty() {
                            best
                        } else {
                            alternatives[(move_no as usize) % alternatives.len()]
                        }
                    } else {
                        best
                    }
                } else {
                    best
                };
                let (next, events) = hokm::apply_with_events(state, action).ok()?;
                *state = next;
                Some((
                    serde_json::to_value(events).unwrap_or_default(),
                    serde_json::to_value(action).unwrap_or_default(),
                ))
            }
            GameState::Shelem(state) => {
                let view = project_shelem(state, seat);
                let best = choose_shelem_action_adaptive(&view, profile)?;
                let action = if mistake {
                    if let ShelemAction::PlayCard { card: best_card, .. } = best {
                        let trump = match &view.phase {
                            hokm_engine::ShelemViewPhase::Playing {
                                trump: Some(t), ..
                            } => *t,
                            _ => hokm_engine::Suit::Spades,
                        };
                        let alternatives: Vec<_> = casual_shelem_cards(&view, trump)
                            .into_iter()
                            .filter(|c| *c != best_card)
                            .map(|card| ShelemAction::PlayCard { seat, card })
                            .filter(|a| {
                                shelem::apply_with_events(&state.clone(), a.clone()).is_ok()
                            })
                            .collect();
                        if alternatives.is_empty() {
                            best
                        } else {
                            alternatives[(move_no as usize) % alternatives.len()].clone()
                        }
                    } else {
                        best
                    }
                } else {
                    best
                };
                let (next, events) = shelem::apply_with_events(state, action.clone()).ok()?;
                *state = next;
                Some((
                    serde_json::to_value(events).unwrap_or_default(),
                    serde_json::to_value(action).unwrap_or_default(),
                ))
            }
            GameState::Haft(state) => {
                let view = project_haft_va_chahar(state, seat);
                let best = choose_haft_va_chahar_action_adaptive(&view, profile)?;
                let action = if mistake {
                    if let HaftAction::PlayCard { card: best_card, .. } = &best {
                        let alternatives: Vec<_> = casual_haft_va_chahar_actions(&view)
                            .into_iter()
                            .filter(|a| {
                                !matches!(a, HaftAction::PlayCard { card, .. } if card == best_card)
                            })
                            .filter(|a| {
                                haft_va_chahar::apply_with_events(&state.clone(), a.clone())
                                    .is_ok()
                            })
                            .collect();
                        if alternatives.is_empty() {
                            best
                        } else {
                            alternatives[(move_no as usize) % alternatives.len()].clone()
                        }
                    } else {
                        best
                    }
                } else {
                    best
                };
                let (next, events) =
                    haft_va_chahar::apply_with_events(state, action.clone()).ok()?;
                *state = next;
                Some((
                    serde_json::to_value(events).unwrap_or_default(),
                    serde_json::to_value(action).unwrap_or_default(),
                ))
            }
        }
    }
}

fn illegal() -> ProtocolError {
    ProtocolError::new("illegal_action", "این حرکت مجاز نیست")
}

struct ActorSeat {
    assignment: SeatAssignment,
    tx: Option<mpsc::Sender<String>>,
    connected: bool,
    afk: bool,
    /// Turn timer expired: a bot owns this seat for the rest of
    /// the match and the human is a spectator (owner 2026-12-18).
    spectator: bool,
    consecutive_timeouts: u32,
    disconnected_at: Option<Instant>,
    /// App in background since (socket may still be alive via
    /// the foreground service).
    away_since: Option<Instant>,
    last_seq: u64,
    /// Seats whose chat this seat has muted.
    muted: std::collections::HashSet<u8>,
}

impl ActorSeat {
    /// Is `tx` this seat's current socket? Commands arriving
    /// on any other (dropped/replaced) socket are stale.
    fn is_current(&self, tx: &mpsc::Sender<String>) -> bool {
        self.tx.as_ref().is_some_and(|t| t.same_channel(tx))
    }
    fn persona(&self) -> Option<usize> {
        match self.assignment {
            SeatAssignment::Bot(idx) => Some(idx),
            _ => None,
        }
    }
    fn is_bot(&self) -> bool {
        matches!(self.assignment, SeatAssignment::Bot(_))
    }
    /// Bot plays this seat right now (bot seat or AFK by turn
    /// timeouts). A disconnected/away human is NEVER bot-played
    /// while absent: the match pauses, and only after the 90s
    /// window is the seat converted to a bot (owner 2026-12-27).
    fn bot_controlled(&self) -> bool {
        self.is_bot() || self.afk || self.spectator
    }
    /// When this human went absent (disconnect or background),
    /// whichever came first.
    fn absent_since(&self) -> Option<Instant> {
        // A spectator leaving never pauses the match: the bot
        // owns the seat and play continues for everyone else.
        if self.is_bot() || self.spectator {
            return None;
        }
        match (self.disconnected_at, self.away_since) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
    fn info(&self, seat: u8) -> SeatInfo {
        match &self.assignment {
            SeatAssignment::Bot(persona) => SeatInfo::bot(seat, *persona),
            SeatAssignment::Human { user_id, display_name, level } => {
                SeatInfo::human_warnings(
                    seat,
                    *user_id,
                    display_name,
                    self.connected && self.away_since.is_none(),
                    self.afk || self.spectator || self.absent_since().is_some(),
                    self.consecutive_timeouts.min(3) as u8,
                    *level,
                )
            }
        }
    }
}

/// Everything needed to spawn a table actor.
pub struct TableSpawn {
    pub room_id: Uuid,
    pub room_code: Option<String>,
    pub rules: RoomRules,
    pub settings: RoomSettings,
    /// One entry per seat at the table (`rules.player_count()`, 2 or 4;
    /// contiguous seats `0..n`).
    pub seats: Vec<SeatAssignment>,
    /// Initial sockets for human seats (may be reattached later).
    pub initial_tx: Vec<Option<mpsc::Sender<String>>>,
    /// Human seats whose app was already backgrounded when the
    /// match started (waiting room / quick queue / start
    /// moment): they start absent, the match pauses, and the
    /// 90s return window runs from the start. Presence sent
    /// before the table existed must not be lost, or bots
    /// would play and lights would burn while the player is
    /// in another app (audit 2026-12-27).
    pub initial_away: Vec<bool>,
    pub config: ServerConfig,
    pub supervisor_tx: mpsc::Sender<ActorEvent>,
    /// یادگیری ربات‌ها: average learned profile of the humans
    /// at this table (new users = normal). Persona bots adapt
    /// strength + counter habits to it.
    pub bot_profile: BotProfile,
}

/// Spawn metadata kept for the actor's lifetime (seats/sockets are
/// consumed into actor state).
struct SpawnMeta {
    room_id: Uuid,
    room_code: Option<String>,
    rules: RoomRules,
    settings: RoomSettings,
    config: ServerConfig,
    supervisor_tx: mpsc::Sender<ActorEvent>,
    bot_profile: BotProfile,
}

/// Spawns the actor task; returns its command channel.
pub fn spawn_table(spawn: TableSpawn) -> mpsc::Sender<TableCmd> {
    let (tx, rx) = mpsc::channel(256);
    tokio::spawn(async move {
        if let Err(err) = run_table(spawn, rx).await {
            tracing::error!(%err, "table actor failed");
        }
    });
    tx
}

async fn run_table(spawn: TableSpawn, mut rx: mpsc::Receiver<TableCmd>) -> Result<(), String> {
    let seat_assignments = spawn.seats;
    let initial_tx = spawn.initial_tx;
    let initial_away = spawn.initial_away;
    let spawn = SpawnMeta {
        room_id: spawn.room_id,
        room_code: spawn.room_code.clone(),
        rules: spawn.rules.clone(),
        settings: spawn.settings,
        config: spawn.config.clone(),
        supervisor_tx: spawn.supervisor_tx.clone(),
        bot_profile: spawn.bot_profile.clone(),
    };
    let seed = spawn.config.fixed_seed.unwrap_or_else(|| {
        let mut seed = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut seed);
        seed
    });
    let (mut state, initial_events) = match spawn.rules.kind() {
        RoomRulesKind::Hokm(rules) => {
            let (state, events) = hokm::new_match(rules.clone(), seed)
                .map_err(|e| format!("invalid hokm rules: {e}"))?;
            (
                GameState::Hokm(state),
                serde_json::to_value(events).unwrap_or_default(),
            )
        }
        RoomRulesKind::Shelem(rules) => {
            let (state, events) = shelem::new_match(rules.clone(), seed)
                .map_err(|e| format!("invalid shelem rules: {e}"))?;
            (
                GameState::Shelem(state),
                serde_json::to_value(events).unwrap_or_default(),
            )
        }
        RoomRulesKind::Haft(rules) => {
            let (state, events) = haft_va_chahar::new_match(rules.clone(), seed)
                .map_err(|e| format!("invalid haft rules: {e}"))?;
            (
                GameState::Haft(state),
                serde_json::to_value(events).unwrap_or_default(),
            )
        }
    };
    let game = spawn.rules.game();
    let started_at = now_unix();
    let mut seats: Vec<ActorSeat> = seat_assignments
        .into_iter()
        .zip(initial_tx)
        .zip(initial_away)
        .map(|((assignment, tx), away)| {
            let is_bot = matches!(assignment, SeatAssignment::Bot(_));
            let connected = is_bot || tx.is_some();
            ActorSeat {
                assignment,
                tx,
                connected,
                afk: false,
                spectator: false,
                consecutive_timeouts: 0,
                // A human seat spawned without a live socket
                // (dropped in the queue / at the start moment)
                // is absent from birth: the match pauses and
                // the reconnect window runs — it must never sit
                // "connected" burning turn lights as a dead seat.
                disconnected_at: if connected {
                    None
                } else {
                    Some(Instant::now())
                },
                away_since: if away && !is_bot {
                    Some(Instant::now())
                } else {
                    None
                },
                last_seq: 0,
                muted: std::collections::HashSet::new(),
            }
        })
        .collect();
    let mut action_log: Vec<serde_json::Value> = Vec::new();
    let turn_timeout = Duration::from_millis(spawn.settings.turn_timeout_ms);
    // When the current turn began (for the human clock / bot delay).
    // Start grace covers the WHOLE opening ceremony/deal: the
    // engine has already drawn the first hakem/dealer before the
    // client animates the ace-draw, so a shorter grace both ate
    // the hakem's 15s trump-choice clock and leaked who the
    // hakem was via the ticking timer (owner 2026-12-24:
    // «در حال آس‌کشی ثانیه من در حال کم شدنه، مگه از قبل
    // مشخصه کی حاکم میشه؟»). Bots likewise must not move
    // underneath the ceremony.
    let opening_grace = spawn.config.opening_grace_override.unwrap_or_else(|| {
        opening_ceremony_grace(game, spawn.rules.player_count())
    });
    let mut turn_since = Instant::now() + opening_grace;
    let mut current_turn = state.turn_seat();
    let mut move_no: u64 = 0;
    // Remaining turn-clock time frozen while any human is
    // absent. Reconnect/presence resume from the frozen
    // remainder — never a fresh full clock — so repeated
    // disconnect/reconnect cannot stretch the turn forever.
    let mut paused_remaining: Option<Duration> = None;
    freeze_clock(
        &mut paused_remaining,
        &state,
        &seats,
        turn_since,
        turn_timeout,
        &spawn.config,
        move_no,
    );

    broadcast(&spawn, game, &state, &seats, initial_events, None, turn_deadline_ms(&state, &seats, turn_since, turn_timeout));

    loop {
        if state.is_over() {
            break;
        }
        let turn = state.turn_seat();
        if turn != current_turn {
            current_turn = turn;
            turn_since = Instant::now();
        }
        // Owner 2026-12-15/27: leaving the app must not let
        // bots keep playing the match in the background. While
        // ANY human is away/disconnected the whole match pauses
        // (no bot moves, no turn clock); return within 90s and
        // the seat is theirs again, still absent at 90s and
        // they are thrown out of the room completely — a bot
        // takes the seat and the match continues for the rest.
        let absent_deadline = seats
            .iter()
            .filter_map(|s| s.absent_since())
            .min()
            .map(|t| t + spawn.config.reconnect_window);
        let wake = match absent_deadline {
            Some(deadline) => Some(deadline),
            None => turn_wake_duration(&state, &seats, turn_timeout, &spawn.config, move_no)
                .map(|dur| turn_since + dur),
        };
        let cmd = match wake {
            Some(deadline) => {
                // Biased: an expired timer wins over a queued
                // presence/connect/intent. Without this,
                // returning after 90s could clear away_since
                // before the timer branch ran and the player
                // stayed in the room (owner 2026-12-27); the
                // same race let a move queued after the 15s
                // light expired land instead of burning it.
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(deadline.into()) => None,
                    cmd = rx.recv() => cmd,
                }
            }
            None => rx.recv().await,
        };
        match cmd {
            Some(TableCmd::Intent {
                seat,
                seq,
                intent,
                tx,
            }) => {
                // Acting on the current socket means present
                // again (resume from the frozen remainder). A
                // stale-socket intent is rejected in
                // handle_intent and must not clear away/pause.
                if let Some(s) = seats.get_mut(seat as usize) {
                    if s.is_current(&tx) {
                        s.away_since = None;
                    }
                }
                resume_clock(
                    &mut paused_remaining,
                    &state,
                    &seats,
                    &mut turn_since,
                    turn_timeout,
                    &spawn.config,
                    move_no,
                );
                let log_len = action_log.len();
                let transition_grace = handle_intent(
                    &spawn,
                    game,
                    &mut state,
                    &mut seats,
                    &mut action_log,
                    seat,
                    seq,
                    intent,
                    &tx,
                );
                if action_log.len() != log_len {
                    // Fresh clock for the next decision even when
                    // the same seat keeps the turn (hakem leads
                    // after choosing trump; trick winner leads
                    // again) — audit 2026-12-19. A move that ended
                    // a hand also carries the result-announcement
                    // + dealing grace, so the next hand's first
                    // decision cannot run underneath them.
                    turn_since = Instant::now() + transition_grace;
                    current_turn = state.turn_seat();
                }
            }
            Some(TableCmd::Connect {
                seat,
                tx,
                away_since,
            }) => {
                // Removed seat (90s away / third light): it is a
                // persona bot now. A late reconnect must not
                // reattach to it or receive its hand.
                if seats.get(seat as usize).map_or(true, |s| s.is_bot()) {
                    continue;
                }
                if let Some(s) = seats.get_mut(seat as usize) {
                    s.tx = Some(tx);
                    s.connected = true;
                    s.disconnected_at = None;
                    // A reconnect while the app is still
                    // backgrounded keeps the original absence
                    // stamp: the 90s deadline does not restart
                    // and the match stays paused until a real
                    // foreground return.
                    // Socket attach alone never clears an
                    // app-away absence: only a foreground
                    // presence=false / action / chat does.
                    s.away_since = away_since.or(s.away_since);
                    // Back inside the window (past it the match
                    // already closed): seat/turn theirs again.
                    // A spectator stays a spectator: reconnecting
                    // never takes the seat back from the bot.
                    if !s.spectator {
                        s.afk = false;
                    }
                }
                // Resume only when the LAST absent human is back,
                // and from the frozen remainder: a duplicate
                // connect or a reconnect loop must not keep
                // pushing the deadline back (clock stretching).
                resume_clock(
                    &mut paused_remaining,
                    &state,
                    &seats,
                    &mut turn_since,
                    turn_timeout,
                    &spawn.config,
                    move_no,
                );
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None, turn_deadline_ms(&state, &seats, turn_since, turn_timeout));
            }
            Some(TableCmd::Disconnect { seat, tx }) => {
                // Stale socket: a reconnect already reattached a
                // healthy socket to this seat. The old socket
                // finally dropping must not cut it.
                let current = seats
                    .get(seat as usize)
                    .map_or(false, |s| s.is_current(&tx));
                if !current {
                    continue;
                }
                if let Some(s) = seats.get_mut(seat as usize) {
                    s.tx = None;
                    s.connected = false;
                    if s.disconnected_at.is_none() {
                        s.disconnected_at = Some(Instant::now());
                    }
                }
                freeze_clock(
                    &mut paused_remaining,
                    &state,
                    &seats,
                    turn_since,
                    turn_timeout,
                    &spawn.config,
                    move_no,
                );
                // Match pauses (see wake-up above).
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None, turn_deadline_ms(&state, &seats, turn_since, turn_timeout));
            }
            Some(TableCmd::Presence { seat, away, tx }) => {
                let current = seats
                    .get(seat as usize)
                    .map_or(false, |s| s.is_current(&tx));
                if !current {
                    continue;
                }
                if let Some(s) = seats.get_mut(seat as usize) {
                    if away {
                        if s.away_since.is_none() {
                            s.away_since = Some(Instant::now());
                        }
                    } else {
                        s.away_since = None;
                    }
                }
                if away {
                    freeze_clock(
                        &mut paused_remaining,
                        &state,
                        &seats,
                        turn_since,
                        turn_timeout,
                        &spawn.config,
                        move_no,
                    );
                } else {
                    // Resume from the frozen remainder only on a
                    // real away→present transition with nobody
                    // else absent (the client heartbeat re-sends
                    // presence; that must not delay the bot's
                    // move or stretch the clock, owner 2026-12-17).
                    resume_clock(
                        &mut paused_remaining,
                        &state,
                        &seats,
                        &mut turn_since,
                        turn_timeout,
                        &spawn.config,
                        move_no,
                    );
                }
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None, turn_deadline_ms(&state, &seats, turn_since, turn_timeout));
            }
            Some(TableCmd::Leave {
                seat,
                persona_idx,
                tx,
            }) => {
                let current = seats
                    .get(seat as usize)
                    .map_or(false, |s| s.is_current(&tx));
                if !current {
                    continue;
                }
                if let Some(s) = seats.get_mut(seat as usize) {
                    if !s.is_bot() {
                        // The seat becomes the persona the
                        // registry seated (audit 2026-12-24):
                        // leaving it a human spectator made a
                        // later seeded-room joiner pay entry
                        // for a seat ReplaceBot would not hand
                        // over. As a bot seat it plays on, is
                        // recorded as "bot" (no prize/rating for
                        // the leaver), and a joiner replaces it
                        // for real.
                        s.assignment = SeatAssignment::Bot(persona_idx);
                        s.spectator = false;
                        s.afk = false;
                        s.consecutive_timeouts = 0;
                        s.tx = None;
                        s.connected = true;
                        s.disconnected_at = None;
                        s.away_since = None;
                        s.muted.clear();
                    }
                }
                // The leaver no longer pauses the match; if they
                // were the last absent human, resume frozen time.
                resume_clock(
                    &mut paused_remaining,
                    &state,
                    &seats,
                    &mut turn_since,
                    turn_timeout,
                    &spawn.config,
                    move_no,
                );
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None, turn_deadline_ms(&state, &seats, turn_since, turn_timeout));
            }
            Some(TableCmd::Resync { seat, tx }) => {
                let current = seats
                    .get(seat as usize)
                    .map_or(false, |s| s.is_current(&tx));
                if !current {
                    continue;
                }
                // Resync must NOT clear the away flag: the client
                // watchdog kept resyncing while backgrounded, which
                // unpaused the match and let the turn clock play
                // for the absent user (owner 2026-12-18: «رفتم یه
                // اپ دیگه، برگشتم دیدم بازی خودش داره بازی
                // می‌کنه»). Only an explicit presence/connect
                // (real foreground return) resumes the match.
                send_state(
                    &spawn,
                    game,
                    &state,
                    &seats,
                    seat,
                    serde_json::json!([]),
                    None,
                    turn_deadline_ms(&state, &seats, turn_since, turn_timeout),
                );
            }
            Some(TableCmd::Chat {
                seat,
                kind,
                text,
                phrase_id,
                tx,
            }) => {
                // Spectator: watch or leave only — no kri, no chat
                // (owner 2026-12-18). Stale socket: dropped.
                if seats
                    .get(seat as usize)
                    .map_or(true, |s| s.spectator || !s.is_current(&tx))
                {
                    continue;
                }
                // Chatting means present (same stuck-away guard),
                // resuming from the frozen remainder.
                if let Some(s) = seats.get_mut(seat as usize) {
                    s.away_since = None;
                }
                resume_clock(
                    &mut paused_remaining,
                    &state,
                    &seats,
                    &mut turn_since,
                    turn_timeout,
                    &spawn.config,
                    move_no,
                );
                relay_chat(&seats, seat, &kind, &text, phrase_id);
            }
            Some(TableCmd::ReplaceBot {
                seat,
                user_id,
                display_name,
                level,
                tx,
                away_since,
            }) => {
                if let Some(s) = seats.get_mut(seat as usize) {
                    // A departed seat (spectator with no socket:
                    // voluntary leave before the persona
                    // conversion, or a race) is replaceable too;
                    // a watching 3-light spectator keeps their
                    // socket and is never handed over.
                    let departed = s.spectator && s.tx.is_none();
                    if s.is_bot() || departed {
                        s.assignment = SeatAssignment::Human {
                            user_id,
                            display_name,
                            level,
                        };
                        s.connected = !tx.is_closed();
                        s.disconnected_at = if s.connected {
                            None
                        } else {
                            Some(Instant::now())
                        };
                        s.tx = Some(tx);
                        s.afk = false;
                        s.spectator = false;
                        s.consecutive_timeouts = 0;
                        s.away_since = away_since;
                        s.last_seq = 0;
                        s.muted.clear();
                    }
                }
                // Fresh clock only if the new human is on turn
                // (they need time to see their hand); replacing
                // a bot on someone else's turn must not stretch
                // that player's clock. While paused, the frozen
                // remainder becomes a full clock for them.
                if state.turn_seat().map(|t| t.index()) == Some(seat as usize) {
                    if paused_remaining.is_some() {
                        paused_remaining = Some(turn_timeout);
                    } else {
                        turn_since = Instant::now();
                    }
                }
                freeze_clock(
                    &mut paused_remaining,
                    &state,
                    &seats,
                    turn_since,
                    turn_timeout,
                    &spawn.config,
                    move_no,
                );
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None, turn_deadline_ms(&state, &seats, turn_since, turn_timeout));
            }
            Some(TableCmd::Mute {
                seat,
                muted_seat,
                muted,
                tx,
            }) => {
                if let Some(s) = seats.get_mut(seat as usize) {
                    if !s.is_current(&tx) {
                        continue;
                    }
                    if muted {
                        s.muted.insert(muted_seat);
                    } else {
                        s.muted.remove(&muted_seat);
                    }
                }
            }
            None => {
                // Timer fired while a human is absent: their
                // 90s window expired. Remove every expired
                // absent player from the room completely (bot
                // takes the seat, no re-entry, no refund); a
                // later-absent player keeps their own deadline
                // and the match stays paused for them.
                if seats.iter().any(|s| s.absent_since().is_some()) {
                    let now = Instant::now();
                    let expired: Vec<u8> = seats
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| {
                            s.absent_since().is_some_and(|t| {
                                t + spawn.config.reconnect_window <= now
                            })
                        })
                        .map(|(i, _)| i as u8)
                        .collect();
                    for seat in expired {
                        remove_player_from_room(
                            &spawn,
                            &mut seats,
                            seat,
                            "۹۰ ثانیه برنگشتی؛ از این اتاق خارج شدی",
                        )
                        .await;
                    }
                    // If the turn seat was just converted to a
                    // bot, do not make everyone wait out the
                    // frozen human remainder: cap it at the
                    // bot's normal think time.
                    if let (Some(remaining), Some(turn)) =
                        (paused_remaining, state.turn_seat())
                    {
                        if seats
                            .get(turn.index())
                            .map_or(false, |s| s.bot_controlled())
                        {
                            if let Some(dur) = turn_wake_duration(
                                &state,
                                &seats,
                                turn_timeout,
                                &spawn.config,
                                move_no,
                            ) {
                                paused_remaining = Some(remaining.min(dur));
                            }
                        }
                    }
                    resume_clock(
                        &mut paused_remaining,
                        &state,
                        &seats,
                        &mut turn_since,
                        turn_timeout,
                        &spawn.config,
                        move_no,
                    );
                    broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None, turn_deadline_ms(&state, &seats, turn_since, turn_timeout));
                    continue;
                }
                let Some(seat) = state.turn_seat() else {
                    continue;
                };
                let bot_controlled = seats.get(seat.index()).map_or(true, |s| s.bot_controlled());
                if !bot_controlled {
                    // Human 15s turn timer expired (owner
                    // 2026-12-27: each light is 15s). Expiry 1
                    // and 2 darken one light and a bot plays
                    // that one move so the game never stalls;
                    // expiry 3 throws the player out of the
                    // room completely — no spectator seat, a
                    // persona bot owns the seat, no prize.
                    seats[seat.index()].consecutive_timeouts += 1;
                    let timeouts = seats[seat.index()].consecutive_timeouts;
                    if timeouts >= 3 {
                        remove_player_from_room(
                            &spawn,
                            &mut seats,
                            seat.0,
                            "هر سه چراغت خاموش شد؛ از این اتاق خارج شدی",
                        )
                        .await;
                    } else if let Some(tx) = &seats[seat.index()].tx {
                        let text = if timeouts == 1 {
                            "اخطار اول: وقتت تموم شد و یه چراغت خاموش شد؛ ربات این حرکت رو جات زد"
                        } else {
                            "اخطار دوم: یه چراغ دیگه خاموش شد؛ دفعه بعد از اتاق خارج می‌شی"
                        };
                        let _ = tx
                            .try_send(ServerMsg::error("turn_warning", text).to_wire());
                    }
                }
                let source = if bot_controlled { "bot" } else { "timeout" };
                let persona_idx = seats.get(seat.index()).and_then(|s| s.persona());
                move_no += 1;
                if let Some((events, action_json)) =
                    state.apply_bot(seat, persona_idx, move_no, &spawn.bot_profile)
                {
                    action_log.push(serde_json::json!({
                        "seat": seat.0, "source": source, "action": action_json,
                    }));
                    // A bot move that ended a hand starts the next
                    // hand under the client's result announcement
                    // and dealing animation: neither the next bot
                    // nor a human 15s light may run underneath
                    // them (owner 2026-12-27: second Shelem hand,
                    // no bidding panel ever came up to choose).
                    let transition_grace = hand_transition_grace(
                        game,
                        spawn.rules.player_count(),
                        &events,
                    );
                    broadcast(&spawn, game, &state, &seats, events, None, turn_deadline_ms(&state, &seats, Instant::now() + transition_grace, turn_timeout));
                    // Fresh clock even if the same seat leads again
                    // (timeout cascade guard, audit 2026-12-19).
                    turn_since = Instant::now() + transition_grace;
                    current_turn = state.turn_seat();
                    // کری‌خوانی: occasionally, only after its
                    // own move (never before the game starts).
                    if let Some(idx) = persona_idx {
                        if crate::personas::roll_permille(idx, move_no, 0xCA1)
                            < crate::personas::persona(idx).kri_permille
                        {
                            const KRI: &[(&str, &str)] = &[
                                ("mine", "این دست مال منه! 🔥"),
                                ("watch_this", "حالا اینو ببین! 🔥"),
                                ("no_chance", "شانس نداری رفیق! 🃏"),
                                ("easy", "همین بود؟ خیلی آسون بود! 😌"),
                                ("next_hand", "دست بعدی جبران می‌کنم! 💪"),
                                ("cut_me", "حکم رو ببر ببینم! 😏"),
                                ("kot_you", "کوتت می‌کنم، صبر کن! 😎"),
                                ("ace_kept", "آس رو نگه داشتی؟ معلومه! 👀"),
                                ("partner_where", "یارت هم نجاتت نمی‌ده! 😤"),
                                ("shelem_you", "شلمت می‌کنم! 🎉"),
                                ("trump_gone", "حکمات تموم شد؟ 😏"),
                                ("nice_try", "تلاش خوبی بود، ولی نه! 😎"),
                                ("big_talk", "حرف بزرگ می‌زنی، کارت کو؟ 🤔"),
                                ("partner_save", "دو نفری هم حریفم نمی‌شید! 😎"),
                                ("rematch", "یه دست دیگه می‌زنیم؟ 🔁"),
                                ("emoji_cool", "😎"),
                                ("emoji_fire", "🔥"),
                                ("emoji_laugh", "🤣"),
                            ];
                            let (phrase_id, text) =
                                KRI[((move_no as usize) + idx * 5) % KRI.len()];
                            relay_chat(
                                &seats,
                                seat.0,
                                "quick",
                                text,
                                Some(phrase_id.to_string()),
                            );
                        }
                    }
                } else {
                    // Even the fallback found no legal move (match
                    // effectively over / inconsistent state). Log
                    // loudly and retry soon instead of sitting on
                    // a full think delay forever.
                    tracing::error!(
                        seat = seat.0,
                        "bot fallback found no legal move; retrying"
                    );
                    // Wake again in ~1s: turn_since is far past, so
                    // the next deadline is already due; sleep a
                    // beat here to avoid a busy loop.
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    turn_since = Instant::now() - Duration::from_secs(3600);
                }
            }
        }
        // Channel closed (server shutting down / room abandoned).
        if rx.is_closed() && rx.is_empty() && !state.is_over() {
            // Keep playing bot-vs-bot to completion is wasteful; stop.
            // Only reachable if every command sender was dropped.
            break;
        }
    }

    if state.is_over() {
        let players: Vec<serde_json::Value> = seats
            .iter()
            .map(|s| match &s.assignment {
                SeatAssignment::Bot(_) => serde_json::json!("bot"),
                SeatAssignment::Human { user_id, .. } if !s.spectator => {
                    serde_json::json!(user_id)
                }
                // Spectator: recorded as a bot seat so no prize
                // and no rating reward can reach them (owner
                // 2026-12-18: «اگه ربات برد، کاربر پاداش نگیره»).
                SeatAssignment::Human { .. } => serde_json::json!("bot"),
            })
            .collect();
        let record = MatchRecord {
            id: Uuid::new_v4(),
            game: game.as_str().to_string(),
            room_code: spawn.room_code.clone(),
            rules: spawn.rules.to_json(),
            seed_hex: seed.iter().map(|b| format!("{b:02x}")).collect(),
            action_log: serde_json::json!(action_log),
            winner_team: state.winner_team(),
            scores: state.scores_json(),
            players: serde_json::json!(players),
            started_at,
            finished_at: now_unix(),
        };
        let _ = spawn
            .supervisor_tx
            .send(ActorEvent::MatchFinished {
                room_id: spawn.room_id,
                record: Box::new(record),
            })
            .await;
    }
    Ok(())
}


/// Persona not already seated at this table, so a converted
/// seat never duplicates another persona (same rule as
/// voluntary leaving in the registry).
fn unused_persona(seats: &[ActorSeat]) -> usize {
    let seated: Vec<usize> = seats.iter().filter_map(|s| s.persona()).collect();
    (0..crate::personas::PERSONAS.len())
        .find(|idx| !seated.contains(idx))
        .unwrap_or(0)
}

/// Throws a human out of the room completely (owner
/// 2026-12-27): short message to their socket, seat becomes an
/// unused persona bot, and the supervisor is told so the
/// registry marks them departed (no re-entry, no refund, no
/// prize/rating). Play continues for everyone else.
async fn remove_player_from_room(
    spawn: &SpawnMeta,
    seats: &mut [ActorSeat],
    seat: u8,
    message_fa: &str,
) {
    let Some(s) = seats.get_mut(seat as usize) else {
        return;
    };
    let SeatAssignment::Human { user_id, .. } = s.assignment else {
        return;
    };
    if let Some(tx) = &s.tx {
        let _ = tx
            .try_send(ServerMsg::error("removed_from_room", message_fa).to_wire());
    }
    let persona_idx = unused_persona(seats);
    let s = &mut seats[seat as usize];
    s.assignment = SeatAssignment::Bot(persona_idx);
    s.spectator = false;
    s.afk = false;
    s.consecutive_timeouts = 0;
    s.tx = None;
    s.connected = true;
    s.disconnected_at = None;
    s.away_since = None;
    s.muted.clear();
    let _ = spawn
        .supervisor_tx
        .send(ActorEvent::PlayerRemoved {
            room_id: spawn.room_id,
            seat,
            user_id,
            persona_idx,
        })
        .await;
}

#[allow(clippy::too_many_arguments)]
fn handle_intent(
    spawn: &SpawnMeta,
    game: GameKind,
    state: &mut GameState,
    seats: &mut [ActorSeat],
    action_log: &mut Vec<serde_json::Value>,
    seat: u8,
    seq: u64,
    intent: Intent,
    tx: &mpsc::Sender<String>,
) -> Duration {
    let (is_bot, is_current, any_absent) = match seats.get(seat as usize) {
        Some(s) => (
            s.is_bot(),
            s.is_current(tx),
            seats.iter().any(|x| x.absent_since().is_some()),
        ),
        None => return Duration::ZERO,
    };
    if is_bot {
        return Duration::ZERO;
    }
    if !is_current {
        // Stale action: queued on a socket that dropped (or was
        // replaced by a reconnect) before it reached the table.
        // Reject it — seq is NOT consumed, so the same move can
        // be made deliberately on the live socket — and never
        // apply it to the healthy seat.
        let _ = tx.try_send(
            ProtocolError::new(
                "stale_connection",
                "اتصال قبلی قطع شده؛ حرکتت اعمال نشد، دوباره بزن",
            )
            .to_server_msg()
            .to_wire(),
        );
        return Duration::ZERO;
    }
    if any_absent {
        // The match is paused while a human is absent: no move
        // may land (it would be stale by resume time and would
        // move the clock under the absent player). Seq is not
        // consumed; resync so the client reverts any optimistic
        // card and can retry after the match resumes.
        send_to(
            seats,
            seat,
            &ProtocolError::new(
                "match_paused",
                "بازی موقتاً متوقفه چون یکی از بازیکن‌ها قطع شده",
            )
            .to_server_msg(),
        );
        send_state(
            spawn,
            game,
            state,
            seats,
            seat,
            serde_json::json!([]),
            None,
            None,
        );
        return Duration::ZERO;
    }
    let Some(actor_seat) = seats.get_mut(seat as usize) else {
        return Duration::ZERO;
    };
    if actor_seat.spectator {
        // Spectator: no moves, ever (owner 2026-12-18).
        send_to(
            seats,
            seat,
            &ProtocolError::new(
                "spectator",
                "وقتت تموم شده و تماشاچی هستی؛ دیگه نمی‌تونی ورق بزنی",
            )
            .to_server_msg(),
        );
        return Duration::ZERO;
    }
    if seq <= actor_seat.last_seq {
        // Idempotent retry: re-ack, do not re-apply.
        send_to(
            seats,
            seat,
            &ServerMsg::Ack {
                seq,
                duplicate: true,
            },
        );
        return Duration::ZERO;
    }
    if let Some(intent_game) = intent.game() {
        if intent_game != game {
            send_to(
                seats,
                seat,
                &ProtocolError::new("wrong_game_action", "این حرکت برای این بازی نیست")
                    .to_server_msg(),
            );
            return Duration::ZERO;
        }
    }
    match state.apply_intent(Seat(seat), &intent) {
        Ok((events, action_json)) => {
            let s = &mut seats[seat as usize];
            s.last_seq = seq;
            // Warnings/lights are cumulative for the match: a
            // later on-time move does not relight a dark light.
            if !s.spectator {
                s.afk = false;
            }
            action_log.push(serde_json::json!({
                "seat": seat, "source": "human", "action": action_json,
            }));
            send_to(
                seats,
                seat,
                &ServerMsg::Ack {
                    seq,
                    duplicate: false,
                },
            );
            let transition_grace =
                hand_transition_grace(game, spawn.rules.player_count(), &events);
            broadcast(spawn, game, state, seats, events, Some((seat, seq)), turn_deadline_ms(state, seats, Instant::now() + transition_grace, Duration::from_millis(spawn.settings.turn_timeout_ms)));
            transition_grace
        }
        Err(err) => {
            // seq is not consumed: the client may retry with a legal move.
            send_to(seats, seat, &err.to_server_msg());
            Duration::ZERO
        }
    }
}

/// Relays chat to every human seat that has not muted the sender.
/// Chat carries no game state.
fn relay_chat(
    seats: &[ActorSeat],
    from_seat: u8,
    kind: &str,
    text: &str,
    phrase_id: Option<String>,
) {
    let display_name = match seats.get(from_seat as usize).map(|s| &s.assignment) {
        Some(SeatAssignment::Human { display_name, .. }) => display_name.clone(),
        Some(SeatAssignment::Bot(idx)) => {
            crate::personas::persona(*idx).username.to_string()
        }
        _ => return,
    };
    let msg = ServerMsg::Chat {
        seat: from_seat,
        display_name,
        kind: kind.to_string(),
        text: text.to_string(),
        phrase_id,
    };
    for (i, s) in seats.iter().enumerate() {
        if s.is_bot() || s.muted.contains(&from_seat) {
            continue;
        }
        send_to(seats, i as u8, &msg);
    }
}

fn seat_infos(seats: &[ActorSeat]) -> Vec<SeatInfo> {
    seats
        .iter()
        .enumerate()
        .map(|(i, s)| s.info(i as u8))
        .collect()
}

fn send_to(seats: &[ActorSeat], seat: u8, msg: &ServerMsg) {
    if let Some(s) = seats.get(seat as usize) {
        if let Some(tx) = &s.tx {
            let _ = tx.try_send(msg.to_wire());
        }
    }
}

/// Opening ceremony/deal duration on the client, plus a small
/// buffer, before the first turn clock may start. Mirrors the
/// Android animations: Hokm ace-draw = 1.4s explanation +
/// (2 flips/player × 0.8s) + 2s ace/crown pause, then the
/// 1.5s riffle shuffle before dealing (owner 2026-12-27);
/// Shelem/Haft = 0.9s start text + 1.5s riffle shuffle +
/// packet deal (4 packets/player × 125/110ms).
fn opening_ceremony_grace(game: GameKind, player_count: u8) -> Duration {
    let players = u64::from(player_count.max(1));
    let ms = match game {
        GameKind::Hokm => 1_400 + players * 2 * 800 + 2_000 + 1_500 + 500,
        GameKind::Shelem => 900 + 1_500 + players * 4 * 125 + 400,
        GameKind::Haft => 900 + 1_500 + players * 4 * 110 + 400,
    };
    Duration::from_millis(ms)
}

/// Grace before the first decision of a LATER hand/round.
/// Opening grace only covered hand 1: from hand 2 on, the
/// client first shows the finished hand's result announcement
/// (4.5s) and then the dealing banner/packets, with the
/// Shelem bidding panel hidden until dealing ends — but the
/// server started bot bids and the human 15s light at once,
/// so bidding could run (or burn a light) underneath the
/// announcement and no panel ever came up to choose from
/// (owner 2026-12-27, second Shelem hand). A redeal after
/// all-pass has no result announcement, only dealing.
fn hand_transition_grace(
    game: GameKind,
    player_count: u8,
    events: &serde_json::Value,
) -> Duration {
    let Some(events) = events.as_array() else {
        return Duration::ZERO;
    };
    let mut grace = Duration::ZERO;
    for event in events {
        let Some((kind, fields)) = event
            .as_object()
            .and_then(|o| o.iter().next())
        else {
            continue;
        };
        let number = fields
            .get("hand")
            .or_else(|| fields.get("round"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let candidate = match kind.as_str() {
            "HandStarted" | "RoundStarted" if number > 1 => {
                // Result announcement, then dealing. Hokm has
                // no ace-draw after round 1 (trump panel /
                // preview packets only), so its opening grace
                // would overshoot; Shelem/Haft reuse theirs.
                let dealing = match game {
                    // Riffle shuffle + preview packets.
                    GameKind::Hokm => Duration::from_millis(3_900),
                    GameKind::Shelem | GameKind::Haft => {
                        opening_ceremony_grace(game, player_count)
                    }
                };
                Duration::from_millis(4_500) + dealing
            }
            "HandRedealt" => opening_ceremony_grace(game, player_count),
            _ => Duration::ZERO,
        };
        grace = grace.max(candidate);
    }
    grace
}

/// How long the current turn may run before the actor wakes:
/// persona think time for a bot-controlled seat, the human
/// turn clock otherwise. `None` when the match is over.
fn turn_wake_duration(
    state: &GameState,
    seats: &[ActorSeat],
    turn_timeout: Duration,
    config: &ServerConfig,
    move_no: u64,
) -> Option<Duration> {
    let seat = state.turn_seat()?;
    match seats.get(seat.index()) {
        Some(s) if s.bot_controlled() => Some(match s.persona() {
            // Persona think time: each recurring player has
            // their own speed, jittered per move (2026-12-16).
            Some(idx) => {
                Duration::from_millis(crate::personas::think_delay_ms(idx, move_no))
            }
            None => config.bot_delay,
        }),
        _ => Some(turn_timeout),
    }
}

/// Freezes the remaining turn time when the first human goes
/// absent. Later absences do not re-freeze (the remainder is
/// already held), so the clock can never gain time.
fn freeze_clock(
    paused_remaining: &mut Option<Duration>,
    state: &GameState,
    seats: &[ActorSeat],
    turn_since: Instant,
    turn_timeout: Duration,
    config: &ServerConfig,
    move_no: u64,
) {
    if paused_remaining.is_some() || !seats.iter().any(|s| s.absent_since().is_some()) {
        return;
    }
    if let Some(dur) = turn_wake_duration(state, seats, turn_timeout, config, move_no) {
        *paused_remaining = Some(
            (turn_since + dur).saturating_duration_since(Instant::now()),
        );
    }
}

/// Resumes a frozen turn clock once nobody is absent, from
/// exactly the frozen remainder. Repeated disconnect /
/// reconnect / presence heartbeats therefore cannot stretch
/// the turn: paused wall-time is excluded, nothing is added.
fn resume_clock(
    paused_remaining: &mut Option<Duration>,
    state: &GameState,
    seats: &[ActorSeat],
    turn_since: &mut Instant,
    turn_timeout: Duration,
    config: &ServerConfig,
    move_no: u64,
) {
    if seats.iter().any(|s| s.absent_since().is_some()) {
        return;
    }
    if let Some(remaining) = paused_remaining.take() {
        let dur = turn_wake_duration(state, seats, turn_timeout, config, move_no)
            .unwrap_or(turn_timeout);
        *turn_since = (Instant::now() + remaining)
            .checked_sub(dur)
            .unwrap_or_else(Instant::now);
    }
}

/// Absolute turn-timer deadline (unix ms) for the client countdown.
/// Computed from when the turn actually began — never "now + 15s" on
/// every broadcast, which reset the visible ring on each presence /
/// resync heartbeat so the countdown never ran down (owner
/// 2026-12-18: «چرا تایمر نذاشتی که چراغا بسوزه»). None only
/// while the match is paused (a human absent): a bot turn
/// carries the same deadline as a human turn, or its absence
/// would leak which seats are bots (audit 2026-12-24).
fn turn_deadline_ms(
    state: &GameState,
    seats: &[ActorSeat],
    turn_since: Instant,
    turn_timeout: Duration,
) -> Option<i64> {
    if seats.iter().any(|s| s.absent_since().is_some()) {
        return None;
    }
    let _turn = state.turn_seat()?;
    let remaining = (turn_since + turn_timeout).saturating_duration_since(Instant::now());
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Some(now_ms + remaining.as_millis() as i64)
}

/// Removes hidden-card fields from a spectator's view JSON
/// (all games): `own_hand` (incl. trump-selection preview) and
/// Shelem `own_discards`. Public fields (table, tricks, counts,
/// scores) stay, so the spectator still watches the match.
fn strip_spectator_view(mut view: serde_json::Value) -> serde_json::Value {
    if let Some(obj) = view.as_object_mut() {
        obj.insert("own_hand".to_string(), serde_json::json!([]));
        if obj.contains_key("own_discards") {
            obj.insert("own_discards".to_string(), serde_json::json!([]));
        }
    }
    view
}

fn send_state(
    spawn: &SpawnMeta,
    game: GameKind,
    state: &GameState,
    seats: &[ActorSeat],
    seat: u8,
    events: serde_json::Value,
    ack_seq: Option<u64>,
    turn_deadline_ms: Option<i64>,
) {
    let Some(s) = seats.get(seat as usize) else {
        return;
    };
    let Some(tx) = &s.tx else { return };
    let msg = ServerMsg::State {
        room_id: spawn.room_id,
        game,
        your_seat: seat,
        ack_seq,
        // A spectator watches the public table only: their
        // seat's hand (incl. the hakem preview) and buried
        // discards are stripped, or the bot playing their seat
        // would show them cards they may not see / relay
        // (audit 2026-12-24).
        view: if s.spectator {
            strip_spectator_view(state.view_json(Seat(seat)))
        } else {
            state.view_json(Seat(seat))
        },
        events,
        seats: seat_infos(seats),
        // A spectator never gets a turn deadline: the bot owns
        // their seat, so no countdown may imply «نوبت توئه».
        turn_deadline_ms: if s.spectator { None } else { turn_deadline_ms },
        your_turn: !s.spectator
            && state.turn_seat().map(|t| t.index()) == Some(seat as usize),
        spectator: s.spectator,
    };
    if let Err(err) = tx.try_send(msg.to_wire()) {
        // Never silent: a dropped state leaves the client stale
        // until its watchdog resyncs (owner 2026-12-17).
        tracing::error!(seat, %err, "state message dropped (seat channel full/closed)");
    }
}

/// Sends every human seat its own projection. `ack` marks whose action
/// this transition acknowledges.
fn broadcast(
    spawn: &SpawnMeta,
    game: GameKind,
    state: &GameState,
    seats: &[ActorSeat],
    events: serde_json::Value,
    ack: Option<(u8, u64)>,
    turn_deadline_ms: Option<i64>,
) {
    for seat in 0..seats.len() as u8 {
        if seats[seat as usize].is_bot() {
            continue;
        }
        let ack_seq = match ack {
            Some((s, seq)) if s == seat => Some(seq),
            _ => None,
        };
        send_state(spawn, game, state, seats, seat, events.clone(), ack_seq, turn_deadline_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hokm_engine::ruleset::{HaftVaChaharRuleSet, HokmRuleSet, ShelemRuleSet};

    fn seed(n: u8) -> [u8; 32] {
        let mut s = [0u8; 32];
        for (i, b) in s.iter_mut().enumerate() {
            *b = n.wrapping_add(i as u8).wrapping_mul(37);
        }
        s
    }

    /// Owner 2026-12-17: an online bot stopped playing mid-match.
    /// Every bot turn in every game must produce a move (smart or
    /// fallback) until the match ends — never a stall.
    #[test]
    fn bot_always_moves_until_match_end_all_games() {
        for n in 0..4u8 {
            let mut games = vec![
                GameState::Hokm(hokm::new_match(HokmRuleSet::default(), seed(n)).unwrap().0),
                GameState::Shelem(
                    shelem::new_match(ShelemRuleSet::default(), seed(n + 40)).unwrap().0,
                ),
                GameState::Haft(
                    haft_va_chahar::new_match(HaftVaChaharRuleSet::default(), seed(n + 80))
                        .unwrap()
                        .0,
                ),
            ];
            for state in &mut games {
                let mut move_no = 0u64;
                while !state.is_over() {
                    let seat = state.turn_seat().expect("turn seat while match runs");
                    move_no += 1;
                    assert!(move_no < 5000, "match did not progress");
                    assert!(
                        state.apply_bot(seat, Some((move_no as usize) % 50), move_no, &BotProfile::new()).is_some(),
                        "bot produced no move at move {move_no}"
                    );
                }
            }
        }
    }

    /// Spectator view carries no hidden cards (audit
    /// 2026-12-24): own hand/preview and buried discards are
    /// stripped, public fields stay.
    #[test]
    fn spectator_view_strips_hidden_cards() {
        let view = serde_json::json!({
            "own_hand": [{"suit": "Spades", "rank": "Ace"}],
            "own_discards": [{"suit": "Hearts", "rank": "King"}],
            "hand_counts": [12, 12, 12, 12],
            "scores": [0, 0],
        });
        let stripped = strip_spectator_view(view);
        assert_eq!(stripped["own_hand"], serde_json::json!([]));
        assert_eq!(stripped["own_discards"], serde_json::json!([]));
        assert_eq!(stripped["hand_counts"], serde_json::json!([12, 12, 12, 12]));
        // Haft view has no own_discards key: none is invented.
        let haft = strip_spectator_view(serde_json::json!({
            "own_hand": [{"suit": "Clubs", "rank": "Seven"}],
            "table": [],
        }));
        assert_eq!(haft["own_hand"], serde_json::json!([]));
        assert!(haft.get("own_discards").is_none());
    }

    /// The opening grace must cover the full client ceremony so
    /// the first turn clock (and a bot hakem) cannot start —
    /// or leak the hakem — during the ace-draw (owner
    /// 2026-12-24).
    #[test]
    fn opening_grace_covers_ceremony_all_games() {
        // Hokm 4p ceremony is 9.8s; 2p is 6.6s.
        assert!(opening_ceremony_grace(GameKind::Hokm, 4) >= Duration::from_millis(11_300));
        assert!(opening_ceremony_grace(GameKind::Hokm, 2) >= Duration::from_millis(8_100));
        // Shelem banner+deal 3.6s (4p) / 2.6s (2p).
        assert!(opening_ceremony_grace(GameKind::Shelem, 4) >= Duration::from_millis(4_400));
        assert!(opening_ceremony_grace(GameKind::Shelem, 2) >= Duration::from_millis(3_400));
        // Haft banner+deal ~3.36s (4p) / ~2.48s (2p).
        assert!(opening_ceremony_grace(GameKind::Haft, 4) >= Duration::from_millis(4_160));
        assert!(opening_ceremony_grace(GameKind::Haft, 2) >= Duration::from_millis(3_280));
    }

    /// Owner 2026-12-27: second Shelem hand, no bidding panel
    /// came up. Every later hand/round (all three games) must
    /// wait out the result announcement + dealing before bots
    /// bid/play or a human light burns; hand 1 keeps only its
    /// opening grace, and an all-pass redeal waits for dealing.
    #[test]
    fn later_hand_transition_waits_for_announcement_and_dealing() {
        let shelem2 = serde_json::json!([
            {"HandScored": {"hand": 1}},
            {"HandStarted": {"hand": 2, "dealer": 1}},
        ]);
        assert!(
            hand_transition_grace(GameKind::Shelem, 4, &shelem2)
                >= Duration::from_millis(4_500 + 3_600)
        );
        assert!(
            hand_transition_grace(GameKind::Shelem, 2, &shelem2)
                >= Duration::from_millis(4_500 + 2_600)
        );
        let hokm2 = serde_json::json!([{"RoundStarted": {"round": 2, "hakem": 0}}]);
        assert!(
            hand_transition_grace(GameKind::Hokm, 4, &hokm2)
                >= Duration::from_millis(4_500 + 2_400)
        );
        let haft2 = serde_json::json!([{"HandStarted": {"hand": 2, "dealer": 0}}]);
        assert!(
            hand_transition_grace(GameKind::Haft, 4, &haft2)
                >= Duration::from_millis(4_500 + 3_360)
        );
        // Hand 1 / ordinary moves: no extra grace.
        let first = serde_json::json!([{"HandStarted": {"hand": 1, "dealer": 0}}]);
        assert_eq!(
            hand_transition_grace(GameKind::Shelem, 4, &first),
            Duration::ZERO
        );
        let plain = serde_json::json!([{"CardPlayed": {"seat": 0}}]);
        assert_eq!(
            hand_transition_grace(GameKind::Shelem, 4, &plain),
            Duration::ZERO
        );
        // All-pass redeal: dealing only, no announcement.
        let redealt = serde_json::json!([{"HandRedealt": {"hand": 1, "dealer": 1}}]);
        assert_eq!(
            hand_transition_grace(GameKind::Shelem, 4, &redealt),
            opening_ceremony_grace(GameKind::Shelem, 4)
        );
    }

    /// The fallback alone (smart bot bypassed) must also be able to
    /// finish every game: it is the guarantee behind the recovery.
    #[test]
    fn fallback_alone_finishes_all_games() {
        for n in 0..3u8 {
            let mut games = vec![
                GameState::Hokm(hokm::new_match(HokmRuleSet::default(), seed(n + 7)).unwrap().0),
                GameState::Shelem(
                    shelem::new_match(ShelemRuleSet::default(), seed(n + 47)).unwrap().0,
                ),
                GameState::Haft(
                    haft_va_chahar::new_match(HaftVaChaharRuleSet::default(), seed(n + 87))
                        .unwrap()
                        .0,
                ),
            ];
            for state in &mut games {
                let mut moves = 0u64;
                while !state.is_over() {
                    let seat = state.turn_seat().expect("turn seat while match runs");
                    moves += 1;
                    assert!(moves < 5000, "fallback match did not progress");
                    assert!(
                        state.apply_fallback(seat).is_some(),
                        "fallback found no legal move at move {moves}"
                    );
                }
            }
        }
    }

    /// Owner 2026-12-27: each online light is 15s (50ms here).
    /// A silent human collects warning 1, then 2 (a bot plays
    /// each expired move), then the third expiry throws them
    /// out of the room completely — no spectator seat. The
    /// broadcast deadline must also be absolute (not reset to
    /// now+timeout per broadcast).
    #[tokio::test]
    async fn turn_timer_burns_three_lights_then_removed_all_games() {
        for game in [GameKind::Hokm, GameKind::Shelem, GameKind::Haft] {
            let (tx, mut rx) = mpsc::channel::<String>(1024);
            let (sup_tx, mut sup_rx) = mpsc::channel::<ActorEvent>(16);
            let mut config = ServerConfig::default();
            config.bot_delay = Duration::from_millis(5);
            config.opening_grace_override = Some(Duration::ZERO);
            config.fixed_seed = Some(seed(9));
            let _cmd = spawn_table(TableSpawn {
                room_id: Uuid::new_v4(),
                room_code: None,
                rules: RoomRules::online_default(game),
                settings: RoomSettings {
                    bot_fill: true,
                    bot_fill_timeout_ms: 0,
                    turn_timeout_ms: 50,
                },
                seats: vec![
                    SeatAssignment::Human {
                        user_id: Uuid::new_v4(),
                        display_name: "مهران".into(),
                        level: 3,
                    },
                    SeatAssignment::Bot(1),
                    SeatAssignment::Bot(2),
                    SeatAssignment::Bot(3),
                ],
                initial_tx: vec![Some(tx), None, None, None],
                initial_away: vec![false, false, false, false],
                config,
                supervisor_tx: sup_tx,
            bot_profile: BotProfile::new(),
            });
            let mut seen_warnings: Vec<u64> = Vec::new();
            let mut removed = false;
            let mut first_deadline: Option<i64> = None;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while tokio::time::Instant::now() < deadline && !removed {
                let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .expect("table keeps sending state")
                    .expect("channel open");
                let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
                if v["type"] == "state" {
                    if let Some(d) = v["turn_deadline_ms"].as_i64() {
                        // Absolute deadline: never more than the
                        // 50ms clock ahead of now (grace overridden to zero here).
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_millis() as i64;
                        assert!(d - now_ms <= 100, "{game:?} deadline reset: {d} vs {now_ms}");
                        first_deadline.get_or_insert(d);
                    }
                    if let Some(w) = v["seats"][0]["warnings"].as_u64() {
                        if w > 0 && seen_warnings.last() != Some(&w) {
                            seen_warnings.push(w);
                        }
                    }
                    assert_eq!(
                        v["spectator"].as_bool().unwrap_or(false),
                        false,
                        "{game:?} no spectator seat under the new rule"
                    );
                } else if v["type"] == "error" && v["code"] == "removed_from_room" {
                    removed = true;
                }
            }
            assert_eq!(seen_warnings, vec![1, 2], "{game:?} first two lights burn in order");
            assert!(removed, "{game:?} third expiry removes from room");
            let event = tokio::time::timeout(Duration::from_secs(5), sup_rx.recv())
                .await
                .expect("supervisor event")
                .expect("channel open");
            assert!(
                matches!(event, ActorEvent::PlayerRemoved { seat: 0, .. }),
                "{game:?} supervisor told of removal, got {event:?}"
            );
        }
    }

    fn spawn_human_table(
        turn_timeout_ms: u64,
        reconnect_window: Duration,
        initial_tx: Vec<Option<mpsc::Sender<String>>>,
        initial_away: Vec<bool>,
    ) -> (mpsc::Sender<TableCmd>, mpsc::Receiver<ActorEvent>) {
        let (sup_tx, sup_rx) = mpsc::channel::<ActorEvent>(16);
        let mut config = ServerConfig::default();
        config.bot_delay = Duration::from_millis(5);
        config.opening_grace_override = Some(Duration::ZERO);
        config.reconnect_window = reconnect_window;
        config.fixed_seed = Some(seed(9));
        let cmd = spawn_table(TableSpawn {
            room_id: Uuid::new_v4(),
            room_code: None,
            rules: RoomRules::online_default(GameKind::Hokm),
            settings: RoomSettings {
                bot_fill: true,
                bot_fill_timeout_ms: 0,
                turn_timeout_ms,
            },
            seats: vec![
                SeatAssignment::Human {
                    user_id: Uuid::new_v4(),
                    display_name: "مهران".into(),
                    level: 3,
                },
                SeatAssignment::Bot(1),
                SeatAssignment::Bot(2),
                SeatAssignment::Bot(3),
            ],
            initial_tx,
            initial_away,
            config,
            supervisor_tx: sup_tx,
            bot_profile: BotProfile::new(),
        });
        (cmd, sup_rx)
    }

    async fn recv_state_with_deadline(
        rx: &mut mpsc::Receiver<String>,
    ) -> (serde_json::Value, i64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while tokio::time::Instant::now() < deadline {
            let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("table keeps sending")
                .expect("channel open");
            let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
            if v["type"] == "state" {
                if let Some(d) = v["turn_deadline_ms"].as_i64() {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as i64;
                    return (v, d - now_ms);
                }
            }
        }
        panic!("no state with a turn deadline");
    }

    /// Repeated disconnect/reconnect must not stretch the turn
    /// clock: resume uses the frozen remainder, and a stale
    /// socket's disconnect/intent cannot touch the new seat.
    #[tokio::test]
    async fn reconnect_does_not_stretch_clock_and_stale_socket_is_ignored() {
        let (tx, mut rx) = mpsc::channel::<String>(1024);
        let (cmd, _sup_rx) =
            spawn_human_table(600, Duration::from_secs(60), vec![Some(tx.clone()), None, None, None], vec![false, false, false, false]);
        let (_state, remaining0) = recv_state_with_deadline(&mut rx).await;
        assert!(remaining0 <= 600, "human clock bounded: {remaining0}");
        tokio::time::sleep(Duration::from_millis(250)).await;
        cmd.send(TableCmd::Disconnect {
            seat: 0,
            tx: tx.clone(),
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (tx2, mut rx2) = mpsc::channel::<String>(1024);
        cmd.send(TableCmd::Connect {
            seat: 0,
            tx: tx2.clone(),
            away_since: None,
        })
        .await
        .unwrap();
        let (_state, remaining1) = recv_state_with_deadline(&mut rx2).await;
        assert!(
            remaining1 <= remaining0 - 150,
            "reconnect must resume frozen remainder, not a full clock: {remaining0} -> {remaining1}"
        );
        // Second immediate reconnect loop: still no gain.
        cmd.send(TableCmd::Disconnect {
            seat: 0,
            tx: tx2.clone(),
        })
        .await
        .unwrap();
        let (tx3, mut rx3) = mpsc::channel::<String>(1024);
        cmd.send(TableCmd::Connect {
            seat: 0,
            tx: tx3.clone(),
            away_since: None,
        })
        .await
        .unwrap();
        let (state, remaining2) = recv_state_with_deadline(&mut rx3).await;
        assert!(
            remaining2 <= remaining1 + 50,
            "reconnect loop stretched the clock: {remaining1} -> {remaining2}"
        );
        assert_eq!(state["seats"][0]["connected"], true);
        // Stale socket disconnect + stale queued intent: ignored
        // / rejected, healthy seat stays connected.
        cmd.send(TableCmd::Disconnect {
            seat: 0,
            tx: tx.clone(),
        })
        .await
        .unwrap();
        cmd.send(TableCmd::Intent {
            seat: 0,
            seq: 999,
            intent: Intent::ChooseTrump {
                suit: Suit::Spades,
            },
            tx: tx.clone(),
        })
        .await
        .unwrap();
        let mut stale_error = false;
        while let Ok(Some(msg)) =
            tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
        {
            let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
            if v["type"] == "error" && v["code"] == "stale_connection" {
                stale_error = true;
                break;
            }
        }
        assert!(stale_error, "stale intent rejected with stale_connection");
        cmd.send(TableCmd::Resync {
            seat: 0,
            tx: tx3.clone(),
        })
        .await
        .unwrap();
        let (state, _remaining) = recv_state_with_deadline(&mut rx3).await;
        assert_eq!(
            state["seats"][0]["connected"], true,
            "old socket disconnect must not cut the healthy seat"
        );
        assert_eq!(state["seats"][0]["warnings"], 0);
    }

    /// A human seat spawned without a live socket (dropped in
    /// the queue / at the start moment) pauses the match, then
    /// is removed from the room after the return window (90s
    /// in production) — it never burns turn lights as a dead
    /// seat, and the match continues for everyone else.
    #[tokio::test]
    async fn dead_seat_at_spawn_pauses_then_removed_without_burning_lights() {
        let (tx, mut rx) = mpsc::channel::<String>(1024);
        let (sup_tx, mut sup_rx) = mpsc::channel::<ActorEvent>(16);
        let mut config = ServerConfig::default();
        config.bot_delay = Duration::from_millis(5);
        config.opening_grace_override = Some(Duration::ZERO);
        config.reconnect_window = Duration::from_millis(400);
        config.fixed_seed = Some(seed(9));
        let _cmd = spawn_table(TableSpawn {
            room_id: Uuid::new_v4(),
            room_code: None,
            rules: RoomRules::online_default(GameKind::Hokm),
            settings: RoomSettings {
                bot_fill: true,
                bot_fill_timeout_ms: 0,
                turn_timeout_ms: 50,
            },
            seats: vec![
                SeatAssignment::Human {
                    user_id: Uuid::new_v4(),
                    display_name: "قطع‌شده".into(),
                    level: 3,
                },
                SeatAssignment::Human {
                    user_id: Uuid::new_v4(),
                    display_name: "مهران".into(),
                    level: 3,
                },
                SeatAssignment::Bot(2),
                SeatAssignment::Bot(3),
            ],
            initial_tx: vec![None, Some(tx), None, None],
            initial_away: vec![false, false, false, false],
            config,
            supervisor_tx: sup_tx,
            bot_profile: BotProfile::new(),
        });
        // Observer sees the dead seat disconnected, no warnings.
        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("state sent")
            .expect("channel open");
        let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(v["type"], "state");
        assert_eq!(v["seats"][0]["connected"], false);
        assert_eq!(v["seats"][0]["warnings"], 0);
        // Past several 50ms turn clocks: removal, not spectator
        // and not a whole-match abort.
        let event = tokio::time::timeout(Duration::from_secs(5), sup_rx.recv())
            .await
            .expect("supervisor event")
            .expect("channel open");
        assert!(
            matches!(event, ActorEvent::PlayerRemoved { seat: 0, .. }),
            "dead seat removed after return window, got {event:?}"
        );
        // Observer's match continues with a persona in seat 0.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut continued = false;
        while tokio::time::Instant::now() < deadline && !continued {
            let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("match continues")
                .expect("channel open");
            let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
            if v["type"] == "state"
                && v["seats"][0]["connected"] == true
                && v["seats"][0]["display_name"] != "قطع‌شده"
            {
                assert_eq!(v["seats"][0]["warnings"], 0);
                continued = true;
            }
        }
        assert!(continued, "match continues after removal");
    }

    /// Owner 2026-12-27 defaults: 90s to return from another
    /// app, 15s per turn light.
    #[test]
    fn online_away_and_light_defaults() {
        let config = ServerConfig::default();
        assert_eq!(config.reconnect_window, Duration::from_secs(90));
        assert_eq!(config.default_turn_timeout, Duration::from_secs(15));
    }

    /// Backgrounded (presence away) past the window: removed
    /// from the room. Back inside the window: seat kept.
    #[tokio::test]
    async fn away_past_window_removed_back_inside_keeps_seat() {
        // Still away at expiry -> removed.
        let (tx, mut rx) = mpsc::channel::<String>(1024);
        let (cmd, mut sup_rx) =
            spawn_human_table(50, Duration::from_millis(400), vec![Some(tx.clone()), None, None, None], vec![false, false, false, false]);
        cmd.send(TableCmd::Presence { seat: 0, away: true, tx: tx.clone() })
            .await
            .unwrap();
        let mut removed = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline && !removed {
            let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("table keeps sending")
                .expect("channel open");
            let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
            removed = v["type"] == "error" && v["code"] == "removed_from_room";
        }
        assert!(removed, "away past window is removed");
        let event = tokio::time::timeout(Duration::from_secs(5), sup_rx.recv())
            .await
            .expect("supervisor event")
            .expect("channel open");
        assert!(matches!(event, ActorEvent::PlayerRemoved { seat: 0, .. }));

        // Back inside the window -> no removal.
        let (tx, mut rx) = mpsc::channel::<String>(1024);
        let (cmd, mut sup_rx) =
            spawn_human_table(600, Duration::from_millis(400), vec![Some(tx.clone()), None, None, None], vec![false, false, false, false]);
        cmd.send(TableCmd::Presence { seat: 0, away: true, tx: tx.clone() })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        cmd.send(TableCmd::Presence { seat: 0, away: false, tx: tx.clone() })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            sup_rx.try_recv().is_err(),
            "return inside the window must not remove the player"
        );
        cmd.send(TableCmd::Resync { seat: 0, tx: tx.clone() })
            .await
            .unwrap();
        let (state, _remaining) = recv_state_with_deadline(&mut rx).await;
        assert_eq!(state["seats"][0]["connected"], true);
        assert_eq!(state["seats"][0]["display_name"], "مهران");

        // Back AFTER the window: the late presence=false must
        // not resurrect the seat (owner 2026-12-27: returned
        // after 90s and could still play).
        let (tx, mut rx) = mpsc::channel::<String>(1024);
        let (cmd, mut sup_rx) =
            spawn_human_table(50, Duration::from_millis(300), vec![Some(tx.clone()), None, None, None], vec![false, false, false, false]);
        cmd.send(TableCmd::Presence { seat: 0, away: true, tx: tx.clone() })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(450)).await;
        cmd.send(TableCmd::Presence { seat: 0, away: false, tx: tx.clone() })
            .await
            .unwrap();
        let mut removed = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline && !removed {
            let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("table keeps sending")
                .expect("channel open");
            let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
            removed = v["type"] == "error" && v["code"] == "removed_from_room";
        }
        assert!(removed, "return after the window is still removed");
        let event = tokio::time::timeout(Duration::from_secs(5), sup_rx.recv())
            .await
            .expect("supervisor event")
            .expect("channel open");
        assert!(matches!(event, ActorEvent::PlayerRemoved { seat: 0, .. }));
    }

    /// Audit 2026-12-27: presence away sent in the waiting
    /// room / quick queue (before the table existed) starts
    /// the match paused. Still away at the window: removed,
    /// no lights burned. Back inside it: seat kept.
    #[tokio::test]
    async fn initial_away_starts_paused_then_removed_or_returns() {
        // Still away -> removed without burning lights.
        let (tx, mut rx) = mpsc::channel::<String>(1024);
        let (cmd, mut sup_rx) = spawn_human_table(
            50,
            Duration::from_millis(400),
            vec![Some(tx.clone()), None, None, None],
            vec![true, false, false, false],
        );
        let _ = cmd;
        let mut removed = false;
        let mut first_state = true;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline && !removed {
            let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("table keeps sending")
                .expect("channel open");
            let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
            if v["type"] == "state" {
                assert_eq!(v["seats"][0]["warnings"], 0, "no light burns while away");
                assert!(v["turn_deadline_ms"].is_null(), "paused: no turn deadline");
                // First state carries the deal/ace-draw events;
                // after that no move may land while away.
                if !first_state {
                    assert!(
                        v["events"].as_array().map_or(true, |e| e.is_empty()),
                        "no bot move while away"
                    );
                }
                first_state = false;
            }
            removed = v["type"] == "error" && v["code"] == "removed_from_room";
        }
        assert!(removed, "initial-away player removed after window");
        let event = tokio::time::timeout(Duration::from_secs(5), sup_rx.recv())
            .await
            .expect("supervisor event")
            .expect("channel open");
        assert!(matches!(event, ActorEvent::PlayerRemoved { seat: 0, .. }));

        // Back inside the window -> seat kept, clock resumes.
        let (tx, mut rx) = mpsc::channel::<String>(1024);
        let (cmd, mut sup_rx) = spawn_human_table(
            600,
            Duration::from_millis(400),
            vec![Some(tx.clone()), None, None, None],
            vec![true, false, false, false],
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        cmd.send(TableCmd::Presence {
            seat: 0,
            away: false,
            tx: tx.clone(),
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(sup_rx.try_recv().is_err(), "return inside window keeps seat");
        cmd.send(TableCmd::Resync {
            seat: 0,
            tx: tx.clone(),
        })
        .await
        .unwrap();
        let (state, _remaining) = recv_state_with_deadline(&mut rx).await;
        assert_eq!(state["seats"][0]["connected"], true);
        assert_eq!(state["seats"][0]["display_name"], "مهران");
    }

    /// Audit 2026-12-27: a joiner who backgrounded the app
    /// while replacing a bot seat (entry debit in flight)
    /// starts absent: match pauses, then removal at the
    /// window — never lights burned as a dead seat.
    #[tokio::test]
    async fn replace_bot_while_away_pauses_then_removed() {
        let (tx, mut rx) = mpsc::channel::<String>(1024);
        let (cmd, mut sup_rx) = spawn_human_table(
            50,
            Duration::from_millis(400),
            vec![Some(tx.clone()), None, None, None],
            vec![false, false, false, false],
        );
        let (tx2, mut rx2) = mpsc::channel::<String>(1024);
        cmd.send(TableCmd::ReplaceBot {
            seat: 1,
            user_id: Uuid::new_v4(),
            display_name: "سارا".into(),
            level: 3,
            tx: tx2,
            away_since: Some(Instant::now()),
        })
        .await
        .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), sup_rx.recv())
            .await
            .expect("supervisor event")
            .expect("channel open");
        assert!(
            matches!(event, ActorEvent::PlayerRemoved { seat: 1, .. }),
            "away joiner removed after window, got {event:?}"
        );
        // Observer never saw a light burn on either human seat.
        while let Ok(Some(msg)) =
            tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
        {
            let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
            if v["type"] == "state" {
                assert_eq!(v["seats"][0]["warnings"], 0);
                assert_eq!(v["seats"][1]["warnings"], 0);
            }
        }
        let mut removed = false;
        while let Ok(Some(msg)) =
            tokio::time::timeout(Duration::from_millis(500), rx2.recv()).await
        {
            let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
            removed |= v["type"] == "error" && v["code"] == "removed_from_room";
        }
        assert!(removed, "away joiner told they were removed");
    }

    /// Audit 2026-12-27: socket reconnect while the app is
    /// still backgrounded must not clear the absence or
    /// restart the 90s clock, and must not burn lights.
    #[tokio::test]
    async fn reconnect_while_away_keeps_original_deadline() {
        let (tx, _rx) = mpsc::channel::<String>(1024);
        let (cmd, mut sup_rx) = spawn_human_table(
            50,
            Duration::from_millis(500),
            vec![Some(tx.clone()), None, None, None],
            vec![false, false, false, false],
        );
        let away_since = Instant::now();
        cmd.send(TableCmd::Presence {
            seat: 0,
            away: true,
            tx: tx.clone(),
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        cmd.send(TableCmd::Disconnect {
            seat: 0,
            tx: tx.clone(),
        })
        .await
        .unwrap();
        let (tx2, mut rx2) = mpsc::channel::<String>(1024);
        cmd.send(TableCmd::Connect {
            seat: 0,
            tx: tx2.clone(),
            away_since: Some(away_since),
        })
        .await
        .unwrap();
        // Removal lands at the original deadline (~250ms
        // after reconnect), with no turn warnings first.
        let started = tokio::time::Instant::now();
        let mut removed = false;
        while started.elapsed() < Duration::from_secs(5) && !removed {
            let msg = tokio::time::timeout(Duration::from_secs(5), rx2.recv())
                .await
                .expect("table keeps sending")
                .expect("channel open");
            let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
            assert_ne!(
                v["code"], "turn_warning",
                "no light may burn while away: {v}"
            );
            if v["type"] == "state" {
                assert_eq!(v["seats"][0]["warnings"], 0);
            }
            removed = v["type"] == "error" && v["code"] == "removed_from_room";
        }
        assert!(removed, "removed at original away deadline");
        assert!(
            started.elapsed() < Duration::from_millis(450),
            "deadline must not restart on reconnect: {:?}",
            started.elapsed()
        );
        let event = tokio::time::timeout(Duration::from_secs(5), sup_rx.recv())
            .await
            .expect("supervisor event")
            .expect("channel open");
        assert!(matches!(event, ActorEvent::PlayerRemoved { seat: 0, .. }));
    }
}
