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
use hokm_engine::bot::{choose_action, choose_haft_va_chahar_action, choose_shelem_action};
use hokm_engine::haft_va_chahar::{self, Action as HaftAction, State as HaftState};
use hokm_engine::hokm::{self, Action as HokmAction, State as HokmState};
use hokm_engine::projection::{project, project_haft_va_chahar, project_shelem, ViewPhase};
use hokm_engine::shelem::{self, Action as ShelemAction, State as ShelemState};
use hokm_engine::Seat;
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
    fn apply_bot(
        &mut self,
        seat: Seat,
        persona: Option<usize>,
        move_no: u64,
    ) -> Option<(serde_json::Value, serde_json::Value)> {
        // Human mistake (owner 2026-12-16): occasionally a
        // persona plays a legal but not-best card from its OWN
        // hand (projection only — hidden cards never seen).
        // Rate depends on persona level; AFK/timeout seats
        // (persona None) always play the engine's move.
        let mistake = persona.is_some_and(|idx| {
            crate::personas::roll_permille(idx, move_no, 0xB07) < crate::personas::persona(idx).mistake_permille
        });
        match self {
            GameState::Hokm(state) => {
                let view = project(state, seat);
                let best = choose_action(&view)?;
                let action = if mistake {
                    if let HokmAction::PlayCard { card: best_card, .. } = best {
                        let alternatives: Vec<_> = view
                            .own_hand
                            .iter()
                            .copied()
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
                        let alternatives: Vec<_> = view
                            .own_hand
                            .iter()
                            .copied()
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
                        let alternatives: Vec<_> = view
                            .own_hand
                            .iter()
                            .copied()
                            .filter(|c| c != best_card)
                            .map(|card| HaftAction::PlayCard {
                                seat,
                                card,
                                capture: Vec::new(),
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
        self.is_bot() || self.afk
    }
    /// When this human went absent (disconnect or background),
    /// whichever came first.
    fn absent_since(&self) -> Option<Instant> {
        if self.is_bot() {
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
            SeatAssignment::Human { display_name, .. } => SeatInfo::human(
                seat,
                display_name,
                self.connected && self.away_since.is_none(),
                self.afk || self.absent_since().is_some(),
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
    let mut turn_since = Instant::now();
    let mut current_turn = state.turn_seat();
    let mut aborted = false;
    let mut move_no: u64 = 0;

    broadcast(&spawn, game, &state, &seats, initial_events, None);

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
            }
            Some(TableCmd::Connect { seat, tx }) => {
                if let Some(s) = seats.get_mut(seat as usize) {
                    s.tx = Some(tx);
                    s.connected = true;
                    s.disconnected_at = None;
                    s.away_since = None;
                    // Back inside the window (past it the match
                    // already closed): seat/turn theirs, full clock.
                    s.afk = false;
                    turn_since = Instant::now();
                }
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None);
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
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None);
            }
            Some(TableCmd::Presence { seat, away }) => {
                if let Some(s) = seats.get_mut(seat as usize) {
                    if away {
                        if s.away_since.is_none() {
                            s.away_since = Some(Instant::now());
                        }
                    } else {
                        s.away_since = None;
                        // Resume with a full turn clock.
                        turn_since = Instant::now();
                    }
                }
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None);
            }
            Some(TableCmd::Resync { seat }) => {
                send_state(
                    &spawn,
                    game,
                    &state,
                    &seats,
                    seat,
                    serde_json::json!([]),
                    None,
                );
            }
            Some(TableCmd::Chat {
                seat,
                kind,
                text,
                phrase_id,
            }) => {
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
                        s.disconnected_at = None;
                        s.away_since = None;
                        s.last_seq = 0;
                        turn_since = Instant::now();
                    }
                }
                broadcast(&spawn, game, &state, &seats, serde_json::json!([]), None);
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
                    // Human turn clock expired: auto-play + timeout count.
                    let s = &mut seats[seat.index()];
                    s.consecutive_timeouts += 1;
                    if s.consecutive_timeouts >= spawn.config.max_consecutive_timeouts {
                        s.afk = true;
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
                    broadcast(&spawn, game, &state, &seats, events, None);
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
                    // Bot could not move (should not happen); avoid a
                    // busy loop by nudging the turn clock.
                    turn_since = Instant::now();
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
                SeatAssignment::Human { user_id, .. } => serde_json::json!(user_id),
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
                SeatAssignment::Human { user_id, .. } => serde_json::json!(user_id),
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
            s.consecutive_timeouts = 0;
            s.afk = false;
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
            broadcast(spawn, game, state, seats, events, Some((seat, seq)));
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

fn send_state(
    spawn: &SpawnMeta,
    game: GameKind,
    state: &GameState,
    seats: &[ActorSeat],
    seat: u8,
    events: serde_json::Value,
    ack_seq: Option<u64>,
) {
    let Some(s) = seats.get(seat as usize) else {
        return;
    };
    let Some(tx) = &s.tx else { return };
    let turn_deadline_ms = state.turn_seat().and_then(|turn| {
        if seats.get(turn.index()).map_or(true, |s| s.bot_controlled()) {
            None
        } else {
            Some(now_unix() * 1000 + spawn.settings.turn_timeout_ms as i64)
        }
    });
    let msg = ServerMsg::State {
        room_id: spawn.room_id,
        game,
        your_seat: seat,
        ack_seq,
        view: state.view_json(Seat(seat)),
        events,
        seats: seat_infos(seats),
        turn_deadline_ms,
    };
    let _ = tx.try_send(msg.to_wire());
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
) {
    for seat in 0..seats.len() as u8 {
        if seats[seat as usize].is_bot() {
            continue;
        }
        let ack_seq = match ack {
            Some((s, seq)) if s == seat => Some(seq),
            _ => None,
        };
        send_state(spawn, game, state, seats, seat, events.clone(), ack_seq);
    }
}
