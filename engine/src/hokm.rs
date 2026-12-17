//! Hokm (حکم) state machine: حاکم (hakem) selection, trump choice after the
//! preview, dealing, trick play, round scoring (کوت / حاکم‌کوت), hakem
//! rotation, and match end. Pure reducer — no I/O, deterministic from seed.
//!
//! The full [`State`] is server-only: it contains every hand and the match
//! seed. Clients must only ever receive a [`crate::projection::PlayerView`].

use crate::card::{shuffled_deck, Card, Rank, Suit};
use crate::ruleset::{HokmRuleSet, RuleSetError};
use crate::seat::{Seat, Team};
use crate::trick::{is_legal, led_suit, trick_winner, PlayedCard};
use rand::RngCore;
use rand::SeedableRng;
use rand_chacha::ChaCha20Rng;
use serde::{Deserialize, Serialize};
use std::fmt;

/// How a round was won.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoundWinKind {
    /// Normal round win.
    Normal,
    /// کوت — won the round with the losers taking 0 tricks.
    Kot,
    /// حاکم‌کوت — the hakem's team lost the round taking 0 tricks.
    HakemKot,
}

/// State while a round's tricks are being played.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayingState {
    /// حکم — trump suit for this round.
    pub trump: Suit,
    /// Every player's remaining cards. Server-only.
    pub hands: [Vec<Card>; 4],
    /// Cards played into the current trick (دست) so far, in play order.
    pub current_trick: Vec<PlayedCard>,
    /// Who led the current trick.
    pub leader: Seat,
    /// Whose turn it is.
    pub turn: Seat,
    /// Tricks won this round, indexed by `Team::index`.
    pub tricks_won: [u8; 2],
    /// Completed tricks this round, in order.
    pub completed_tricks: Vec<Vec<PlayedCard>>,
}

/// The phase of a Hokm match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// Waiting for the hakem to choose trump after seeing the preview.
    /// `preview` and `undealt` are hidden from everyone except that the
    /// hakem sees `preview` (via projection).
    TrumpSelection {
        preview: Vec<Card>,
        undealt: Vec<Card>,
    },
    /// Tricks are being played.
    Playing(Box<PlayingState>),
    /// The match is over.
    MatchEnd { winner: Team },
}

/// Full authoritative match state. Server-only — never send to clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    rules: HokmRuleSet,
    /// Match seed. Hidden: knowing it reveals every hand. Stored server-side
    /// per match for audit/replay; never projected to clients.
    match_seed: [u8; 32],
    round: u32,
    hakem: Seat,
    scores: [u32; 2],
    phase: Phase,
}

impl State {
    pub fn rules(&self) -> &HokmRuleSet {
        &self.rules
    }
    pub fn round(&self) -> u32 {
        self.round
    }
    pub fn hakem(&self) -> Seat {
        self.hakem
    }
    pub fn scores(&self) -> [u32; 2] {
        self.scores
    }
    pub fn phase(&self) -> &Phase {
        &self.phase
    }
    pub fn is_match_over(&self) -> bool {
        matches!(self.phase, Phase::MatchEnd { .. })
    }
    pub fn winner(&self) -> Option<Team> {
        match self.phase {
            Phase::MatchEnd { winner } => Some(winner),
            _ => None,
        }
    }
}

/// A player intent. The server validates it through [`apply`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    /// Hakem chooses trump (حکم).
    ChooseTrump { seat: Seat, suit: Suit },
    /// Play a card into the current trick.
    PlayCard { seat: Seat, card: Card },
}

impl Action {
    pub fn seat(&self) -> Seat {
        match *self {
            Action::ChooseTrump { seat, .. } => seat,
            Action::PlayCard { seat, .. } => seat,
        }
    }
}

/// Typed events emitted by a transition, for broadcast/animation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    /// First hakem chosen by ace-draw.
    HakemSelected { seat: Seat },
    /// A new round begins; hakem must choose trump.
    RoundStarted { round: u32, hakem: Seat },
    /// Hakem chose trump; remaining cards are dealt.
    TrumpChosen { seat: Seat, suit: Suit },
    /// A card was played into the current trick.
    CardPlayed { seat: Seat, card: Card },
    /// A trick was completed and won.
    TrickWon { seat: Seat, tricks_won: [u8; 2] },
    /// A round ended and points were scored.
    RoundWon {
        team: Team,
        kind: RoundWinKind,
        points: u32,
        scores: [u32; 2],
    },
    /// The match ended.
    MatchWon { team: Team, scores: [u32; 2] },
}

/// Why an action was rejected. State is never mutated on error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleError {
    /// Action does not match the current phase.
    WrongPhase,
    /// It is another seat's turn (or another seat is hakem).
    NotYourTurn { expected: Seat, got: Seat },
    /// The card is not in the acting player's hand.
    CardNotInHand { seat: Seat, card: Card },
    /// Player holds the led suit and must follow it.
    MustFollowSuit { seat: Seat, suit: Suit },
}

impl fmt::Display for RuleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RuleError::WrongPhase => write!(f, "action not allowed in current phase"),
            RuleError::NotYourTurn { expected, got } => {
                write!(
                    f,
                    "not seat {}'s turn (expected seat {})",
                    got.0, expected.0
                )
            }
            RuleError::CardNotInHand { seat, card } => {
                write!(f, "seat {} does not hold {:?}", seat.0, card)
            }
            RuleError::MustFollowSuit { seat, suit } => {
                write!(f, "seat {} must follow suit {:?}", seat.0, suit)
            }
        }
    }
}

impl std::error::Error for RuleError {}

const PURPOSE_ACE_DRAW: u8 = 1;
const PURPOSE_DEAL: u8 = 2;

/// Derives a per-round, per-purpose seed from the match seed, so the whole
/// match replays from the single stored match seed.
fn derive_seed(match_seed: &[u8; 32], round: u32, purpose: u8) -> [u8; 32] {
    let mut seed = *match_seed;
    for (i, byte) in round.to_le_bytes().iter().enumerate() {
        seed[i] ^= byte;
    }
    seed[31] ^= purpose;
    let mut rng = ChaCha20Rng::from_seed(seed);
    let mut out = [0u8; 32];
    rng.fill_bytes(&mut out);
    out
}

/// Ace-draw: deal face-up counter-clockwise until the first آس (ace);
/// that player is the first hakem.
fn draw_first_hakem(match_seed: &[u8; 32], player_count: u8) -> Seat {
    let draw_seed = derive_seed(match_seed, 0, PURPOSE_ACE_DRAW);
    let deck = shuffled_deck(&draw_seed);
    // Start the draw at a seed-derived seat: always starting at seat 0
    // biases the first hakem toward seat 0 (~30% in simulation).
    let mut seat = Seat(draw_seed[0] % player_count);
    for card in deck {
        if card.rank == Rank::Ace {
            return seat;
        }
        seat = seat.next_for(player_count);
    }
    unreachable!("a 52-card deck always contains an ace")
}

/// Builds the trump-selection phase for a round: hakem preview + undealt rest.
fn start_round(rules: &HokmRuleSet, match_seed: &[u8; 32], round: u32) -> Phase {
    let deck = shuffled_deck(&derive_seed(match_seed, round, PURPOSE_DEAL));
    let preview_len = rules.hakem_preview_cards as usize;
    let (preview, undealt) = deck.split_at(preview_len);
    Phase::TrumpSelection {
        preview: preview.to_vec(),
        undealt: undealt.to_vec(),
    }
}

/// Starts a new match: validates rules, draws the first hakem, deals the
/// hakem preview for round 1.
pub fn new_match(
    rules: HokmRuleSet,
    match_seed: [u8; 32],
) -> Result<(State, Vec<Event>), RuleSetError> {
    rules.validate()?;
    let hakem = draw_first_hakem(&match_seed, rules.player_count);
    let phase = start_round(&rules, &match_seed, 1);
    let state = State {
        rules,
        match_seed,
        round: 1,
        hakem,
        scores: [0, 0],
        phase,
    };
    let events = vec![
        Event::HakemSelected { seat: hakem },
        Event::RoundStarted { round: 1, hakem },
    ];
    Ok((state, events))
}

/// Pure reducer: `(state, action) -> Result<State, RuleError>`.
/// The input state is never mutated, including on error.
pub fn apply(state: &State, action: Action) -> Result<State, RuleError> {
    apply_with_events(state, action).map(|(next, _events)| next)
}

/// Like [`apply`], but also returns the typed events the transition emitted.
pub fn apply_with_events(state: &State, action: Action) -> Result<(State, Vec<Event>), RuleError> {
    match action {
        Action::ChooseTrump { seat, suit } => choose_trump(state, seat, suit),
        Action::PlayCard { seat, card } => play_card(state, seat, card),
    }
}

fn choose_trump(state: &State, seat: Seat, suit: Suit) -> Result<(State, Vec<Event>), RuleError> {
    let (preview, undealt) = match &state.phase {
        Phase::TrumpSelection { preview, undealt } => (preview, undealt),
        _ => return Err(RuleError::WrongPhase),
    };
    if seat != state.hakem {
        return Err(RuleError::NotYourTurn {
            expected: state.hakem,
            got: seat,
        });
    }

    // Deal: hakem completes to 13, then 13 to each other active seat in
    // turn order. 2-player: the remaining 26 cards stay undealt/unused
    // and seats 2/3 hold nothing.
    let player_count = state.rules.player_count;
    let mut rest = undealt.iter().copied();
    let mut hands: [Vec<Card>; 4] = Default::default();
    let mut hakem_hand = preview.clone();
    hakem_hand.extend(rest.by_ref().take(13 - preview.len()));
    hands[state.hakem.index()] = hakem_hand;
    let mut next = state.hakem.next_for(player_count);
    while next != state.hakem {
        hands[next.index()] = rest.by_ref().take(13).collect();
        next = next.next_for(player_count);
    }
    debug_assert_eq!(rest.count(), 52 - 13 * player_count as usize);
    for hand in &mut hands {
        hand.sort();
    }

    let mut next_state = state.clone();
    next_state.phase = Phase::Playing(Box::new(PlayingState {
        trump: suit,
        hands,
        current_trick: Vec::new(),
        leader: state.hakem,
        turn: state.hakem,
        tricks_won: [0, 0],
        completed_tricks: Vec::new(),
    }));
    Ok((next_state, vec![Event::TrumpChosen { seat, suit }]))
}

fn play_card(state: &State, seat: Seat, card: Card) -> Result<(State, Vec<Event>), RuleError> {
    let playing = match &state.phase {
        Phase::Playing(playing) => playing,
        _ => return Err(RuleError::WrongPhase),
    };
    if seat != playing.turn {
        return Err(RuleError::NotYourTurn {
            expected: playing.turn,
            got: seat,
        });
    }
    let hand = &playing.hands[seat.index()];
    if !hand.contains(&card) {
        return Err(RuleError::CardNotInHand { seat, card });
    }
    if !is_legal(hand, &playing.current_trick, card) {
        let suit = led_suit(&playing.current_trick).expect("illegal only when a suit was led");
        return Err(RuleError::MustFollowSuit { seat, suit });
    }

    let mut next_state = state.clone();
    let mut events = vec![Event::CardPlayed { seat, card }];
    let playing = match &mut next_state.phase {
        Phase::Playing(playing) => playing,
        _ => unreachable!(),
    };
    let pos = playing.hands[seat.index()]
        .iter()
        .position(|c| *c == card)
        .expect("card checked in hand");
    playing.hands[seat.index()].remove(pos);
    playing.current_trick.push(PlayedCard { seat, card });

    if playing.current_trick.len() < state.rules.player_count as usize {
        playing.turn = seat.next_for(state.rules.player_count);
        return Ok((next_state, events));
    }

    // Trick complete.
    let winner_seat =
        trick_winner(&playing.current_trick, playing.trump).expect("trick is complete");
    let trick = std::mem::take(&mut playing.current_trick);
    playing.completed_tricks.push(trick);
    playing.tricks_won[winner_seat.team().index()] += 1;
    playing.leader = winner_seat;
    playing.turn = winner_seat;
    events.push(Event::TrickWon {
        seat: winner_seat,
        tricks_won: playing.tricks_won,
    });

    let tricks_won = playing.tricks_won;
    let hands_empty = playing.hands.iter().all(|h| h.is_empty());
    let target = state.rules.tricks_to_win_round;
    let reached = tricks_won.iter().any(|&t| t >= target);
    if !reached && !hands_empty {
        return Ok((next_state, events));
    }

    // Round over. Winner reached the target, or (custom rules with target
    // above 7) has more tricks when cards run out; 13 tricks cannot tie.
    let round_winner = if tricks_won[0] > tricks_won[1] {
        Team::A
    } else {
        Team::B
    };
    let loser_tricks = tricks_won[round_winner.other().index()];
    let (kind, points) = if loser_tricks == 0 {
        if round_winner != state.hakem.team() {
            (RoundWinKind::HakemKot, state.rules.hakem_kot_points)
        } else {
            (RoundWinKind::Kot, state.rules.kot_points)
        }
    } else {
        (RoundWinKind::Normal, state.rules.normal_win_points)
    };
    next_state.scores[round_winner.index()] += points;
    events.push(Event::RoundWon {
        team: round_winner,
        kind,
        points,
        scores: next_state.scores,
    });

    if next_state.scores[round_winner.index()] >= state.rules.match_target_points {
        next_state.phase = Phase::MatchEnd {
            winner: round_winner,
        };
        events.push(Event::MatchWon {
            team: round_winner,
            scores: next_state.scores,
        });
        return Ok((next_state, events));
    }

    // Hakem stays if their team won; otherwise passes counter-clockwise
    // (2-player: to the opponent).
    if round_winner != state.hakem.team() {
        next_state.hakem = state.hakem.next_for(state.rules.player_count);
    }
    next_state.round += 1;
    next_state.phase = start_round(&next_state.rules, &next_state.match_seed, next_state.round);
    events.push(Event::RoundStarted {
        round: next_state.round,
        hakem: next_state.hakem,
    });
    Ok((next_state, events))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card::Rank;

    fn started() -> State {
        new_match(HokmRuleSet::default(), [42u8; 32]).unwrap().0
    }

    fn playing() -> State {
        let state = started();
        apply(
            &state,
            Action::ChooseTrump {
                seat: state.hakem(),
                suit: Suit::Spades,
            },
        )
        .unwrap()
    }

    #[test]
    fn new_match_draws_hakem_and_preview() {
        let (state, events) = new_match(HokmRuleSet::default(), [42u8; 32]).unwrap();
        assert_eq!(state.round(), 1);
        assert_eq!(state.scores(), [0, 0]);
        match state.phase() {
            Phase::TrumpSelection { preview, undealt } => {
                assert_eq!(preview.len(), 5);
                assert_eq!(undealt.len(), 47);
            }
            other => panic!("expected trump selection, got {other:?}"),
        }
        assert!(matches!(events[0], Event::HakemSelected { .. }));
        // Deterministic: same seed, same hakem and preview.
        let (again, _) = new_match(HokmRuleSet::default(), [42u8; 32]).unwrap();
        assert_eq!(state, again);
    }

    #[test]
    fn invalid_rules_rejected_at_match_start() {
        let rules = HokmRuleSet {
            match_target_points: 0,
            ..HokmRuleSet::default()
        };
        assert!(new_match(rules, [1u8; 32]).is_err());
    }

    #[test]
    fn only_hakem_chooses_trump() {
        let state = started();
        let other = state.hakem().next_ccw();
        let err = apply(
            &state,
            Action::ChooseTrump {
                seat: other,
                suit: Suit::Hearts,
            },
        )
        .unwrap_err();
        assert_eq!(
            err,
            RuleError::NotYourTurn {
                expected: state.hakem(),
                got: other
            }
        );
    }

    #[test]
    fn trump_choice_deals_13_each_and_hakem_leads() {
        let state = playing();
        match state.phase() {
            Phase::Playing(p) => {
                assert_eq!(p.trump, Suit::Spades);
                for hand in &p.hands {
                    assert_eq!(hand.len(), 13);
                }
                assert_eq!(p.turn, state.hakem());
                assert_eq!(p.leader, state.hakem());
                // Hakem's preview cards are in the hakem's hand.
                let preview_state = started();
                if let Phase::TrumpSelection { preview, .. } = preview_state.phase() {
                    for card in preview {
                        assert!(p.hands[state.hakem().index()].contains(card));
                    }
                }
            }
            other => panic!("expected playing, got {other:?}"),
        }
    }

    #[test]
    fn play_card_wrong_phase_and_wrong_turn() {
        let state = started();
        assert_eq!(
            apply(
                &state,
                Action::PlayCard {
                    seat: state.hakem(),
                    card: Card::new(Suit::Spades, Rank::Ace)
                }
            )
            .unwrap_err(),
            RuleError::WrongPhase
        );
        let state = playing();
        let hakem = state.hakem();
        let not_turn = hakem.next_ccw();
        let card = match state.phase() {
            Phase::Playing(p) => p.hands[not_turn.index()][0],
            _ => unreachable!(),
        };
        assert_eq!(
            apply(
                &state,
                Action::PlayCard {
                    seat: not_turn,
                    card
                }
            )
            .unwrap_err(),
            RuleError::NotYourTurn {
                expected: hakem,
                got: not_turn
            }
        );
        // Choosing trump again during play is a wrong-phase error.
        assert_eq!(
            apply(
                &state,
                Action::ChooseTrump {
                    seat: hakem,
                    suit: Suit::Hearts
                }
            )
            .unwrap_err(),
            RuleError::WrongPhase
        );
    }

    #[test]
    fn card_not_in_hand_rejected() {
        let state = playing();
        let hakem = state.hakem();
        let missing = match state.phase() {
            Phase::Playing(p) => crate::card::full_deck()
                .into_iter()
                .find(|c| !p.hands[hakem.index()].contains(c))
                .unwrap(),
            _ => unreachable!(),
        };
        assert_eq!(
            apply(
                &state,
                Action::PlayCard {
                    seat: hakem,
                    card: missing
                }
            )
            .unwrap_err(),
            RuleError::CardNotInHand {
                seat: hakem,
                card: missing
            }
        );
    }
}

#[cfg(test)]
mod scoring_tests {
    use super::*;
    use crate::card::Rank;

    fn card(suit: Suit, rank: Rank) -> Card {
        Card::new(suit, rank)
    }

    /// A playing state where each seat holds exactly one spade and seat
    /// `leader` leads; the ace holder wins the trick (trump is hearts).
    fn one_trick_state(
        hakem: Seat,
        scores: [u32; 2],
        tricks_won: [u8; 2],
        leader: Seat,
        ace_seat: Seat,
    ) -> State {
        let mut hands: [Vec<Card>; 4] = Default::default();
        let low = [Rank::Two, Rank::Three, Rank::Four, Rank::Five];
        for seat in Seat::ALL {
            hands[seat.index()] = vec![card(
                Suit::Spades,
                if seat == ace_seat {
                    Rank::Ace
                } else {
                    low[seat.index()]
                },
            )];
        }
        State {
            rules: HokmRuleSet::default(),
            match_seed: [0u8; 32],
            round: 1,
            hakem,
            scores,
            phase: Phase::Playing(Box::new(PlayingState {
                trump: Suit::Hearts,
                hands,
                current_trick: Vec::new(),
                leader,
                turn: leader,
                tricks_won,
                completed_tricks: Vec::new(),
            })),
        }
    }

    /// Plays the single remaining trick in turn order.
    fn play_out_trick(mut state: State) -> (State, Vec<Event>) {
        let mut all_events = Vec::new();
        for _ in 0..4 {
            let (turn, card) = match state.phase() {
                Phase::Playing(p) => (p.turn, p.hands[p.turn.index()][0]),
                _ => panic!("expected playing"),
            };
            let (next, events) =
                apply_with_events(&state, Action::PlayCard { seat: turn, card }).unwrap();
            state = next;
            all_events.extend(events);
        }
        (state, all_events)
    }

    fn round_won(events: &[Event]) -> (Team, RoundWinKind, u32) {
        events
            .iter()
            .find_map(|e| match e {
                Event::RoundWon {
                    team, kind, points, ..
                } => Some((*team, *kind, *points)),
                _ => None,
            })
            .expect("round won event")
    }

    #[test]
    fn kot_scores_two_and_hakem_stays() {
        // Hakem seat 0 (team A); A leads 6-0 and wins the 7th trick: کوت.
        let state = one_trick_state(Seat(0), [0, 0], [6, 0], Seat(0), Seat(0));
        let (state, events) = play_out_trick(state);
        assert_eq!(round_won(&events), (Team::A, RoundWinKind::Kot, 2));
        assert_eq!(state.scores(), [2, 0]);
        assert_eq!(state.hakem(), Seat(0), "hakem stays after winning");
        assert_eq!(state.round(), 2);
        assert!(matches!(state.phase(), Phase::TrumpSelection { .. }));
    }

    #[test]
    fn hakem_kot_scores_three_and_hakem_passes() {
        // Hakem seat 1 (team B); A wins 7-0: حاکم‌کوت.
        let state = one_trick_state(Seat(1), [0, 0], [6, 0], Seat(0), Seat(2));
        let (state, events) = play_out_trick(state);
        assert_eq!(round_won(&events), (Team::A, RoundWinKind::HakemKot, 3));
        assert_eq!(state.scores(), [3, 0]);
        assert_eq!(state.hakem(), Seat(0), "hakem passes counter-clockwise");
    }

    #[test]
    fn normal_win_scores_one() {
        let state = one_trick_state(Seat(0), [0, 0], [6, 3], Seat(0), Seat(0));
        let (state, events) = play_out_trick(state);
        assert_eq!(round_won(&events), (Team::A, RoundWinKind::Normal, 1));
        assert_eq!(state.scores(), [1, 0]);
        assert_eq!(state.hakem(), Seat(0));
    }

    #[test]
    fn hakem_passes_when_hakem_team_loses_normally() {
        // Hakem seat 0 (A); B reaches 7 tricks.
        let state = one_trick_state(Seat(0), [0, 0], [3, 6], Seat(1), Seat(1));
        let (state, events) = play_out_trick(state);
        assert_eq!(round_won(&events), (Team::B, RoundWinKind::Normal, 1));
        assert_eq!(state.hakem(), Seat(3), "next counter-clockwise from 0");
    }

    #[test]
    fn match_ends_at_target_points() {
        let state = one_trick_state(Seat(0), [6, 0], [6, 3], Seat(0), Seat(0));
        let (state, events) = play_out_trick(state);
        assert_eq!(state.scores(), [7, 0]);
        assert_eq!(state.winner(), Some(Team::A));
        assert!(events.iter().any(|e| matches!(e, Event::MatchWon { .. })));
        // No further actions accepted.
        assert_eq!(
            apply(
                &state,
                Action::ChooseTrump {
                    seat: Seat(0),
                    suit: Suit::Spades
                }
            )
            .unwrap_err(),
            RuleError::WrongPhase
        );
    }

    #[test]
    fn must_follow_suit_enforced() {
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[0] = vec![card(Suit::Hearts, Rank::King)];
        hands[3] = vec![card(Suit::Hearts, Rank::Two), card(Suit::Spades, Rank::Ace)];
        hands[2] = vec![card(Suit::Hearts, Rank::Three)];
        hands[1] = vec![card(Suit::Hearts, Rank::Four)];
        let state = State {
            rules: HokmRuleSet::default(),
            match_seed: [0u8; 32],
            round: 1,
            hakem: Seat(0),
            scores: [0, 0],
            phase: Phase::Playing(Box::new(PlayingState {
                trump: Suit::Clubs,
                hands,
                current_trick: Vec::new(),
                leader: Seat(0),
                turn: Seat(0),
                tricks_won: [0, 0],
                completed_tricks: Vec::new(),
            })),
        };
        let state = apply(
            &state,
            Action::PlayCard {
                seat: Seat(0),
                card: card(Suit::Hearts, Rank::King),
            },
        )
        .unwrap();
        // Seat 3 holds hearts and must follow.
        assert_eq!(
            apply(
                &state,
                Action::PlayCard {
                    seat: Seat(3),
                    card: card(Suit::Spades, Rank::Ace)
                }
            )
            .unwrap_err(),
            RuleError::MustFollowSuit {
                seat: Seat(3),
                suit: Suit::Hearts
            }
        );
    }

    #[test]
    fn trick_winner_leads_next_trick() {
        // Two tricks available; seat 2 wins the first with the ace.
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[0] = vec![card(Suit::Spades, Rank::King), card(Suit::Clubs, Rank::Two)];
        hands[3] = vec![
            card(Suit::Spades, Rank::Three),
            card(Suit::Clubs, Rank::Three),
        ];
        hands[2] = vec![card(Suit::Spades, Rank::Ace), card(Suit::Clubs, Rank::Four)];
        hands[1] = vec![
            card(Suit::Spades, Rank::Four),
            card(Suit::Clubs, Rank::Five),
        ];
        let mut state = State {
            rules: HokmRuleSet::default(),
            match_seed: [0u8; 32],
            round: 1,
            hakem: Seat(0),
            scores: [0, 0],
            phase: Phase::Playing(Box::new(PlayingState {
                trump: Suit::Hearts,
                hands,
                current_trick: Vec::new(),
                leader: Seat(0),
                turn: Seat(0),
                tricks_won: [0, 0],
                completed_tricks: Vec::new(),
            })),
        };
        for seat in [Seat(0), Seat(3), Seat(2), Seat(1)] {
            let card = match state.phase() {
                Phase::Playing(p) => p.hands[seat.index()][0],
                _ => unreachable!(),
            };
            state = apply(&state, Action::PlayCard { seat, card }).unwrap();
        }
        match state.phase() {
            Phase::Playing(p) => {
                assert_eq!(p.leader, Seat(2));
                assert_eq!(p.turn, Seat(2));
                assert_eq!(p.tricks_won, [1, 0]);
                assert!(p.current_trick.is_empty());
                assert_eq!(p.completed_tricks.len(), 1);
            }
            other => panic!("expected playing, got {other:?}"),
        }
    }

    /// Owner report 2026-12-17 (offline): «من بریدم ولی حریف شروع کرد».
    /// Regression: seat 0 cuts (بریدن) as the LAST card of the trick —
    /// seat 0 must win the trick and lead the next one. Play order is
    /// counter-clockwise 3 -> 2 -> 1 -> 0, trump is spades, hearts led.
    #[test]
    fn cut_as_last_card_wins_trick_and_leads_next() {
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[0] = vec![card(Suit::Spades, Rank::Two), card(Suit::Clubs, Rank::Three)];
        hands[1] = vec![card(Suit::Hearts, Rank::Queen), card(Suit::Clubs, Rank::Four)];
        hands[2] = vec![card(Suit::Hearts, Rank::Two), card(Suit::Clubs, Rank::Five)];
        hands[3] = vec![card(Suit::Hearts, Rank::King), card(Suit::Clubs, Rank::Six)];
        let mut state = State {
            rules: HokmRuleSet::default(),
            match_seed: [0u8; 32],
            round: 1,
            hakem: Seat(3),
            scores: [0, 0],
            phase: Phase::Playing(Box::new(PlayingState {
                trump: Suit::Spades,
                hands,
                current_trick: Vec::new(),
                leader: Seat(3),
                turn: Seat(3),
                tricks_won: [0, 0],
                completed_tricks: Vec::new(),
            })),
        };
        let mut last_events = Vec::new();
        for seat in [Seat(3), Seat(2), Seat(1), Seat(0)] {
            let card = match state.phase() {
                Phase::Playing(p) => p.hands[seat.index()][0],
                _ => unreachable!(),
            };
            let (next, events) =
                apply_with_events(&state, Action::PlayCard { seat, card }).unwrap();
            state = next;
            last_events = events;
        }
        assert!(last_events.iter().any(|e| matches!(
            e,
            Event::TrickWon { seat, .. } if *seat == Seat(0)
        )));
        match state.phase() {
            Phase::Playing(p) => {
                assert_eq!(p.leader, Seat(0), "cutter leads the next trick");
                assert_eq!(p.turn, Seat(0), "cutter plays first next trick");
                assert_eq!(p.tricks_won, [1, 0]);
            }
            other => panic!("expected playing, got {other:?}"),
        }
    }

    /// The mirror case: seat 0 cuts, but seat 3 (playing after seat 0
    /// in counter-clockwise order 2 -> 1 -> 0 -> 3) overcuts with a
    /// higher trump. Seat 3 legitimately wins and leads next — this is
    /// the one situation where «بریدم ولی حریف شروع کرد» is correct
    /// play, and the engine must keep distinguishing it.
    #[test]
    fn overcut_after_cut_wins_trick_and_leads_next() {
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[0] = vec![card(Suit::Spades, Rank::Two), card(Suit::Clubs, Rank::Three)];
        hands[1] = vec![card(Suit::Hearts, Rank::Two), card(Suit::Clubs, Rank::Four)];
        hands[2] = vec![card(Suit::Hearts, Rank::King), card(Suit::Clubs, Rank::Five)];
        hands[3] = vec![card(Suit::Spades, Rank::Three), card(Suit::Clubs, Rank::Six)];
        let mut state = State {
            rules: HokmRuleSet::default(),
            match_seed: [0u8; 32],
            round: 1,
            hakem: Seat(2),
            scores: [0, 0],
            phase: Phase::Playing(Box::new(PlayingState {
                trump: Suit::Spades,
                hands,
                current_trick: Vec::new(),
                leader: Seat(2),
                turn: Seat(2),
                tricks_won: [0, 0],
                completed_tricks: Vec::new(),
            })),
        };
        for seat in [Seat(2), Seat(1), Seat(0), Seat(3)] {
            let card = match state.phase() {
                Phase::Playing(p) => p.hands[seat.index()][0],
                _ => unreachable!(),
            };
            state = apply(&state, Action::PlayCard { seat, card }).unwrap();
        }
        match state.phase() {
            Phase::Playing(p) => {
                assert_eq!(p.leader, Seat(3), "overcutter leads the next trick");
                assert_eq!(p.turn, Seat(3));
                assert_eq!(p.tricks_won, [0, 1]);
            }
            other => panic!("expected playing, got {other:?}"),
        }
    }
}
