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
use hokm_engine::bot::{
    casual_haft_va_chahar_actions, casual_hokm_cards, casual_shelem_cards, choose_action,
    choose_haft_va_chahar_action, choose_shelem_action,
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
    Human { user_id: Uuid, display_name: String },
    /// Fixed online persona (index into personas::PERSONAS).
    Bot(usize),
}

/// Commands sent to a table actor.
#[derive(Debug)]
pub enum TableCmd {
    /// A client intent with its per-seat sequence number.
    Intent { seat: u8, seq: u64, intent: Intent },
    /// (Re)attach a socket to a seat; actor replies with full resync.
    Connect { seat: u8, tx: mpsc::Sender<String> },
    /// Socket dropped; the match pauses for the reconnect
    /// window, then closes (no bot takeover).
    Disconnect { seat: u8 },
    /// App backgrounded/foregrounded. Away pauses the match.
    Presence { seat: u8, away: bool },
    /// Voluntary exit mid-match (owner 2026-12-18): bot takes
    /// the seat permanently, user cannot re-enter this match
    /// and gets no reward; play continues for everyone else.
    Leave { seat: u8 },
    /// Ask for a fresh full state for one seat.
    Resync { seat: u8 },
    /// Relay table chat from a seat (already sanitized/filtered).
    Chat {
        seat: u8,
        kind: String,
        text: String,
        phrase_id: Option<String>,
    },
    /// A real human takes over a persona seat mid-game
    /// (owner 2026-12-16): same hand, same score, play goes on.
    ReplaceBot {
        seat: u8,
        user_id: Uuid,
        display_name: String,
        tx: mpsc::Sender<String>,
    },
    /// Mute/unmute `muted_seat`'s chat for `seat`.
    Mute {
        seat: u8,
        muted_seat: u8,
        muted: bool,
    },
}

/// Messages from table actors back to the supervisor (registry + repo).
#[derive(Debug)]
pub enum ActorEvent {
    MatchFinished {
        room_id: Uuid,
        record: Box<MatchRecord>,
    },
    /// A human stayed away/disconnected past the reconnect
    /// window: match closed without a result, entries refunded.
    MatchAborted {
        room_id: Uuid,
        players: Vec<serde_json::Value>,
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
    ) -> Option<(serde_json::Value, serde_json::Value)> {
        let smart = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.apply_bot_smart(seat, persona, move_no)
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
                < crate::personas::persona(idx).mistake_permille / 2
        });
        match self {
            GameState::Hokm(state) => {
                let view = project(state, seat);
                let best = choose_action(&view)?;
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
                let best = choose_shelem_action(&view)?;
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
                let best = choose_haft_va_chahar_action(&view)?;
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
    /// timeouts). A disconnected/away human is NEVER bot-played:
    /// the match pauses instead (owner 2026-12-15).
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
            SeatAssignment::Human { display_name, .. } => SeatInfo::human_warnings(
                seat,
                display_name,
                self.connected && self.away_since.is_none(),
                self.afk || self.spectator || self.absent_since().is_some(),
                self.consecutive_timeouts.min(3) as u8,
            ),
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
    pub config: ServerConfig,
    pub supervisor_tx: mpsc::Sender<ActorEvent>,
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
    let spawn = SpawnMeta {
        room_id: spawn.room_id,
        room_code: spawn.room_code.clone(),
        rules: spawn.rules.clone(),
        settings: spawn.settings,
        config: spawn.config.clone(),
        supervisor_tx: spawn.supervisor_tx.clone(),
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
        .map(|(assignment, tx)| {
            let connected = matches!(assignment, SeatAssignment::Bot(_)) || tx.is_some();
            ActorSeat {
                assignment,
                tx,
                connected,
                afk: false,
                spectator: false,
                consecutive_timeouts: 0,
                disconnected_at: None,
                away_since: None,
                last_seq: 0,
                muted: std::collections::HashSet::new(),
            }
        })
        .collect();
    let mut action_log: Vec<serde_json::Value> = Vec::new();
    let turn_timeout = Duration::from_millis(spawn.settings.turn_timeout_ms);
    // When the current turn began (for the human clock / bot delay).
    // Start grace: the client shows the start text + dealing
    // animation first; bots must not move underneath it (owner
    // 2026-12-18 Haft screenshot: two moves already done before
    // he saw the table). First turn clock starts 2.5s late.
    let mut turn_since = Instant::now() + Duration::from_millis(2500);
    let mut current_turn = state.turn_seat();
    let mut aborted = false;
    let mut move_no: u64 = 0;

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
        // Owner 2026-12-15: leaving the app must not let bots
        // keep playing the match in the background. While ANY
        // human is away/disconnected the whole match pauses
        // (no bot moves, no turn clock); if they do not return
        // within the reconnect window the match closes and
        // entries are refunded — a bot never takes their seat.
        let absent_deadline = seats
            .iter()
            .filter_map(|s| s.absent_since())
            .min()
            .map(|t| t + spawn.config.reconnect_window);
        let wake = match absent_deadline {
            Some(deadline) => Some(deadline),
            None => turn.map(|seat| {
                match seats.get(seat.index()) {
                    Some(s) if s.bot_controlled() => {
                        // Persona think time: each recurring
                        // player has their own speed, jittered
                        // per move (owner 2026-12-16).
                        let delay = match s.persona() {
                            Some(idx) => Duration::from_millis(
                                crate::personas::think_delay_ms(idx, move_no),
                            ),
                            None => spawn.config.bot_delay,
                        };
                        turn_since + delay
                    }
                    _ => turn_since + turn_timeout,
                }
            }),
        };
        let cmd = match wake {
            Some(deadline) => {
                tokio::select! {
                    cmd = rx.recv() => cmd,
                    _ = tokio::time::sleep_until(deadline.into()) => None,
                }
            }
            None => rx.recv().await,
        };
        match cmd {
            Some(TableCmd::Intent { seat, seq, intent }) => {
                // Acting means present again.
                if let Some(s) = seats.get_mut(seat as usize) {
                    s.away_since = None;
                }
                let log_len = action_log.len();
                handle_intent(
                    &spawn,
                    game,
                    &mut state,
                    &mut seats,
                    &mut action_log,
                    seat,
                    seq,
                    intent,
                );
                if action_log.len() != log_len {
                    // Fresh clock for the next decision even when
                    // the same seat keeps the turn (hakem leads
                    // after choosing trump; trick winner leads
                    // again) — audit 2026-12-19.
                    turn_since = Instant::now();
                    current_turn = state.turn_seat();
                }
            }
            Some(TableCmd::Connect { seat, tx }) => {
                if let Some(s) = seats.get_mut(seat as usize) {
                    // Only a real absent→present transition resets
                    // the turn clock; a duplicate connect/presence
                    // heartbeat must not keep pushing the bot's
                    // move (or the human clock) back forever.
                    let was_absent = s.absent_since().is_some();
                    s.tx = Some(tx);
                    s.connected = true;
                    s.disconnected_at = None;
                    s.away_since = None;
                    // Back inside the window (past it the match
                    // already closed): seat/turn theirs, full clock.
                    // A spectator stays a spectator: reconnecting
                    // never takes the seat back from the bot.
                    if !s.spectator {
                        s.afk = false;
                    }
                    if was_absent {
                        turn_since = Instant::now();
                    }
                }
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None, turn_deadline_ms(&state, &seats, turn_since, turn_timeout));
            }
            Some(TableCmd::Disconnect { seat }) => {
                if let Some(s) = seats.get_mut(seat as usize) {
                    s.tx = None;
                    s.connected = false;
                    if s.disconnected_at.is_none() {
                        s.disconnected_at = Some(Instant::now());
                    }
                }
                // Match pauses (see wake-up above).
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None, turn_deadline_ms(&state, &seats, turn_since, turn_timeout));
            }
            Some(TableCmd::Presence { seat, away }) => {
                if let Some(s) = seats.get_mut(seat as usize) {
                    if away {
                        if s.away_since.is_none() {
                            s.away_since = Some(Instant::now());
                        }
                    } else if s.away_since.take().is_some() {
                        // Resume with a full turn clock — only on a
                        // real away→present transition (the client
                        // heartbeat re-sends presence; that must not
                        // delay the bot's move, owner 2026-12-17).
                        turn_since = Instant::now();
                    }
                }
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None, turn_deadline_ms(&state, &seats, turn_since, turn_timeout));
            }
            Some(TableCmd::Leave { seat }) => {
                if let Some(s) = seats.get_mut(seat as usize) {
                    if !s.is_bot() {
                        s.spectator = true;
                        s.afk = true;
                        s.consecutive_timeouts = 3;
                        s.tx = None;
                        s.connected = false;
                        s.disconnected_at = None;
                        s.away_since = None;
                    }
                }
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None, turn_deadline_ms(&state, &seats, turn_since, turn_timeout));
            }
            Some(TableCmd::Resync { seat }) => {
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
            }) => {
                // Spectator: watch or leave only — no kri, no chat
                // (owner 2026-12-18).
                if seats.get(seat as usize).map_or(false, |s| s.spectator) {
                    continue;
                }
                // Chatting means present (same stuck-away guard).
                if let Some(s) = seats.get_mut(seat as usize) {
                    if s.away_since.take().is_some() {
                        turn_since = Instant::now();
                    }
                }
                relay_chat(&seats, seat, &kind, &text, phrase_id);
            }
            Some(TableCmd::ReplaceBot {
                seat,
                user_id,
                display_name,
                tx,
            }) => {
                if let Some(s) = seats.get_mut(seat as usize) {
                    if s.is_bot() {
                        s.assignment = SeatAssignment::Human {
                            user_id,
                            display_name,
                        };
                        s.tx = Some(tx);
                        s.connected = true;
                        s.afk = false;
                        s.spectator = false;
                        s.disconnected_at = None;
                        s.away_since = None;
                        s.last_seq = 0;
                        turn_since = Instant::now();
                    }
                }
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None, turn_deadline_ms(&state, &seats, turn_since, turn_timeout));
            }
            Some(TableCmd::Mute {
                seat,
                muted_seat,
                muted,
            }) => {
                if let Some(s) = seats.get_mut(seat as usize) {
                    if muted {
                        s.muted.insert(muted_seat);
                    } else {
                        s.muted.remove(&muted_seat);
                    }
                }
            }
            None => {
                // Timer fired. If a human is still absent, the
                // reconnect window expired: close the match
                // (refund via supervisor) instead of letting
                // bots play it out without them.
                if seats.iter().any(|s| s.absent_since().is_some()) {
                    aborted = true;
                    let msg = ServerMsg::error(
                        "match_aborted_away",
                        "بازی متوقف و بسته شد چون یکی از بازیکن‌ها برنگشت؛ ورودی‌ت برگشت",
                    )
                    .to_wire();
                    for s in seats.iter() {
                        if let Some(tx) = &s.tx {
                            let _ = tx.try_send(msg.clone());
                        }
                    }
                    break;
                }
                let Some(seat) = state.turn_seat() else {
                    continue;
                };
                let bot_controlled = seats.get(seat.index()).map_or(true, |s| s.bot_controlled());
                if !bot_controlled {
                    // Human turn timer expired (owner 2026-12-18,
                    // final rule): before expiry the game never
                    // plays for the user; at expiry a bot takes
                    // the seat permanently, the user becomes a
                    // spectator (watch/leave only, no kri, no
                    // moves, no prize even if the bot wins), and
                    // the match continues for everyone else.
                    let s = &mut seats[seat.index()];
                    s.consecutive_timeouts += 1;
                    // 30s turn timer, three lights (owner
                    // 2026-12-18): expiry 1 and 2 are warnings
                    // (one light goes dark, a bot plays that one
                    // move professionally so the game never
                    // stalls); expiry 3 removes the user — bot
                    // owns the seat, spectator only, no reward.
                    if s.consecutive_timeouts >= 3 {
                        s.spectator = true;
                        s.afk = true;
                    }
                    if let Some(tx) = &s.tx {
                        let (code, text) = if s.spectator {
                            (
                                "spectator",
                                "هر سه چراغت خاموش شد؛ ربات جات بازی می‌کنه و تو فقط تماشاچی هستی، پاداشی هم نمی‌گیری",
                            )
                        } else if s.consecutive_timeouts == 1 {
                            (
                                "turn_warning",
                                "اخطار اول: وقتت تموم شد و یه چراغت خاموش شد؛ ربات این حرکت رو جات زد",
                            )
                        } else {
                            (
                                "turn_warning",
                                "اخطار دوم: یه چراغ دیگه خاموش شد؛ دفعه بعد از بازی خارج می‌شی",
                            )
                        };
                        let _ = tx.try_send(ServerMsg::error(code, text).to_wire());
                    }
                }
                let source = if bot_controlled { "bot" } else { "timeout" };
                let persona_idx = seats.get(seat.index()).and_then(|s| s.persona());
                move_no += 1;
                if let Some((events, action_json)) =
                    state.apply_bot(seat, persona_idx, move_no)
                {
                    action_log.push(serde_json::json!({
                        "seat": seat.0, "source": source, "action": action_json,
                    }));
                    broadcast(&spawn, game, &state, &seats, events, None, turn_deadline_ms(&state, &seats, Instant::now(), turn_timeout));
                    // Fresh clock even if the same seat leads again
                    // (timeout cascade guard, audit 2026-12-19).
                    turn_since = Instant::now();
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

    if aborted {
        let players: Vec<serde_json::Value> = seats
            .iter()
            .map(|s| match &s.assignment {
                SeatAssignment::Bot(_) => serde_json::json!("bot"),
                SeatAssignment::Human { user_id, .. } if !s.spectator => {
                    serde_json::json!(user_id)
                }
                // Spectator: recorded as a bot seat so no prize
                // and no rating reward can reach them.
                SeatAssignment::Human { .. } => serde_json::json!("bot"),
            })
            .collect();
        let _ = spawn
            .supervisor_tx
            .send(ActorEvent::MatchAborted {
                room_id: spawn.room_id,
                players,
            })
            .await;
    } else if state.is_over() {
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
) {
    let Some(actor_seat) = seats.get_mut(seat as usize) else {
        return;
    };
    if actor_seat.is_bot() {
        return;
    }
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
        return;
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
        return;
    }
    if let Some(intent_game) = intent.game() {
        if intent_game != game {
            send_to(
                seats,
                seat,
                &ProtocolError::new("wrong_game_action", "این حرکت برای این بازی نیست")
                    .to_server_msg(),
            );
            return;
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
            broadcast(spawn, game, state, seats, events, Some((seat, seq)), turn_deadline_ms(state, seats, Instant::now(), Duration::from_millis(spawn.settings.turn_timeout_ms)));
        }
        Err(err) => {
            // seq is not consumed: the client may retry with a legal move.
            send_to(seats, seat, &err.to_server_msg());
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

/// Absolute turn-timer deadline (unix ms) for the client countdown.
/// Computed from when the turn actually began — never "now + 30s" on
/// every broadcast, which reset the visible ring on each presence /
/// resync heartbeat so the countdown never ran down (owner
/// 2026-12-18: «چرا تایمر نذاشتی که چراغا بسوزه»). None while the
/// match is paused (a human absent) or a bot owns the turn.
fn turn_deadline_ms(
    state: &GameState,
    seats: &[ActorSeat],
    turn_since: Instant,
    turn_timeout: Duration,
) -> Option<i64> {
    if seats.iter().any(|s| s.absent_since().is_some()) {
        return None;
    }
    let turn = state.turn_seat()?;
    if seats.get(turn.index()).map_or(true, |s| s.bot_controlled()) {
        return None;
    }
    let remaining = (turn_since + turn_timeout).saturating_duration_since(Instant::now());
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Some(now_ms + remaining.as_millis() as i64)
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
        view: state.view_json(Seat(seat)),
        events,
        seats: seat_infos(seats),
        turn_deadline_ms,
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
                        state.apply_bot(seat, Some((move_no as usize) % 50), move_no).is_some(),
                        "bot produced no move at move {move_no}"
                    );
                }
            }
        }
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

    /// Owner 2026-12-18: online 30s turn timer + three lights in
    /// every game. With a 50ms clock a silent human must collect
    /// warning 1, then 2 (a bot plays each expired move), then 3 —
    /// spectator, bot owns the seat. The broadcast deadline must
    /// also be absolute (not reset to now+timeout per broadcast).
    #[tokio::test]
    async fn turn_timer_burns_three_lights_then_spectator_all_games() {
        for game in [GameKind::Hokm, GameKind::Shelem, GameKind::Haft] {
            let (tx, mut rx) = mpsc::channel::<String>(1024);
            let (sup_tx, _sup_rx) = mpsc::channel::<ActorEvent>(16);
            let mut config = ServerConfig::default();
            config.bot_delay = Duration::from_millis(5);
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
                    },
                    SeatAssignment::Bot(1),
                    SeatAssignment::Bot(2),
                    SeatAssignment::Bot(3),
                ],
                initial_tx: vec![Some(tx), None, None, None],
                config,
                supervisor_tx: sup_tx,
            });
            let mut seen_warnings: Vec<u64> = Vec::new();
            let mut spectator = false;
            let mut first_deadline: Option<i64> = None;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while tokio::time::Instant::now() < deadline && !spectator {
                let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .expect("table keeps sending state")
                    .expect("channel open");
                let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
                if v["type"] == "state" {
                    if let Some(d) = v["turn_deadline_ms"].as_i64() {
                        // Absolute deadline: never more than the
                        // 50ms clock (+ start grace) ahead of now.
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_millis() as i64;
                        assert!(d - now_ms <= 2_600, "{game:?} deadline reset: {d} vs {now_ms}");
                        first_deadline.get_or_insert(d);
                    }
                    if let Some(w) = v["seats"][0]["warnings"].as_u64() {
                        if w > 0 && seen_warnings.last() != Some(&w) {
                            seen_warnings.push(w);
                        }
                    }
                    spectator = v["spectator"].as_bool().unwrap_or(false);
                }
            }
            assert_eq!(seen_warnings, vec![1, 2, 3], "{game:?} lights burn in order");
            assert!(spectator, "{game:?} third expiry makes spectator");
        }
    }
}
