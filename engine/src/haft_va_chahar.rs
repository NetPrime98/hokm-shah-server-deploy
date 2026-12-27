//! Haft va Chahar (هفت و چهار / Pasur) state machine: fishing captures to
//! 11, شاه/بی‌بی pairs, سرباز sweeps, سور (sur) bonus, point scoring.
//! Pure reducer — no I/O, deterministic from seed.
//! Design: `docs/haft-va-chahar-design.md`.
//!
//! The full [`State`] is server-only (every hand + undealt deck + seed).
//! Clients receive only [`crate::projection::HaftVaChaharPlayerView`].

use crate::card::{shuffled_deck, Card, Rank, Suit};
use crate::ruleset::{HaftVaChaharRuleSet, RuleSetError};
use crate::seat::{Seat, Team};
use rand::seq::SliceRandom;
use rand::{RngCore, SeedableRng};
use rand_chacha::ChaCha20Rng;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Numeric value for capture sums: آس=1, 2..=10 face, face cards none.
pub fn capture_value(rank: Rank) -> Option<u8> {
    match rank {
        Rank::Ace => Some(1),
        Rank::Two => Some(2),
        Rank::Three => Some(3),
        Rank::Four => Some(4),
        Rank::Five => Some(5),
        Rank::Six => Some(6),
        Rank::Seven => Some(7),
        Rank::Eight => Some(8),
        Rank::Nine => Some(9),
        Rank::Ten => Some(10),
        Rank::Jack | Rank::Queen | Rank::King => None,
    }
}

/// Every legal capture set for `card` against `table` (empty vec = no
/// capture exists; trailing is then the only move). Single source of
/// truth for UI highlighting, bots and server validation.
pub fn legal_captures(table: &[Card], card: Card) -> Vec<Vec<Card>> {
    match card.rank {
        Rank::Jack => {
            // سرباز takes every numeral card and سرباز, never شاه/بی‌بی.
            let take: Vec<Card> = table
                .iter()
                .copied()
                .filter(|c| capture_value(c.rank).is_some() || c.rank == Rank::Jack)
                .collect();
            if take.is_empty() {
                Vec::new()
            } else {
                vec![take]
            }
        }
        Rank::King | Rank::Queen => table
            .iter()
            .copied()
            .filter(|c| c.rank == card.rank)
            .map(|c| vec![c])
            .collect(),
        _ => {
            let need = 11 - capture_value(card.rank).unwrap();
            let numerals: Vec<Card> = table
                .iter()
                .copied()
                .filter(|c| capture_value(c.rank).is_some())
                .collect();
            // Backtracking subset-sum enumeration (pruned on the running
            // sum, depth <= 10 since every numeral is worth >= 1 and
            // `need` <= 10). The previous bitmask enumeration capped the
            // table at 20 numerals, so a capture that only existed via a
            // 21st (or later) table card was silently missed — the engine
            // then allowed an illegal trail / rejected a legal capture.
            // A table can grow past 20 numerals when players keep
            // trailing, so no cap is correct here.
            let mut out = Vec::new();
            let mut cur = Vec::new();
            collect_capture_subsets(&numerals, 0, need, &mut cur, &mut out);
            out
        }
    }
}

/// All subsets of `numerals[start..]` whose capture values sum to
/// `need` (each card used at most once). Prunes branches whose running
/// sum already exceeds `need`.
fn collect_capture_subsets(
    numerals: &[Card],
    start: usize,
    need: u8,
    cur: &mut Vec<Card>,
    out: &mut Vec<Vec<Card>>,
) {
    if need == 0 {
        out.push(cur.clone());
        return;
    }
    for i in start..numerals.len() {
        let v = capture_value(numerals[i].rank).unwrap();
        if v > need {
            continue;
        }
        cur.push(numerals[i]);
        collect_capture_subsets(numerals, i + 1, need - v, cur, out);
        cur.pop();
    }
}

/// State while a hand is being played.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayingState {
    /// Every player's remaining cards. Server-only.
    pub hands: [Vec<Card>; 4],
    /// Face-up cards on the زمین (table) — public.
    pub table: Vec<Card>,
    /// Undealt deck. Server-only; only its count is public.
    pub deck: Vec<Card>,
    /// Captured cards by team index. Contents were public when captured;
    /// projection exposes counts + point-card tallies.
    pub captured: [Vec<Card>; 2],
    /// سور count by team index this hand.
    pub surs: [u32; 2],
    /// Which deal of the hand (1-based; 3 with standard rules).
    pub deal_number: u32,
    pub turn: Seat,
    /// Last seat to capture; takes the remaining table at hand end.
    pub last_capturer: Option<Seat>,
    /// Most recent play, public, for UI animation.
    pub last_play: Option<LastPlay>,
}

/// One public play: card played and cards it captured (empty = trailed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastPlay {
    pub seat: Seat,
    pub card: Card,
    pub captured: Vec<Card>,
    pub sur: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Playing(Box<PlayingState>),
    MatchEnd { winner: Team },
}

/// Full authoritative match state. Server-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    rules: HaftVaChaharRuleSet,
    match_seed: [u8; 32],
    hand: u32,
    dealer: Seat,
    scores: [u32; 2],
    phase: Phase,
}

impl State {
    pub fn rules(&self) -> &HaftVaChaharRuleSet {
        &self.rules
    }
    pub fn hand(&self) -> u32 {
        self.hand
    }
    pub fn dealer(&self) -> Seat {
        self.dealer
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

/// A player intent. `capture` is the exact table set taken; empty trails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    PlayCard {
        seat: Seat,
        card: Card,
        capture: Vec<Card>,
    },
}

impl Action {
    pub fn seat(&self) -> Seat {
        match *self {
            Action::PlayCard { seat, .. } => seat,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    HandStarted {
        hand: u32,
        dealer: Seat,
    },
    /// A card was played; `captured` empty means it stayed on the table.
    CardPlayed {
        seat: Seat,
        card: Card,
        captured: Vec<Card>,
        sur: bool,
    },
    /// Hands refilled from the deck (deal 2, 3, …).
    CardsDealt {
        deal_number: u32,
    },
    HandScored {
        hand_points: [u32; 2],
        surs: [u32; 2],
        scores: [u32; 2],
    },
    MatchWon {
        team: Team,
        scores: [u32; 2],
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleError {
    WrongPhase,
    NotYourTurn {
        expected: Seat,
        got: Seat,
    },
    CardNotInHand {
        seat: Seat,
        card: Card,
    },
    /// A capture exists and rules require taking it.
    MustCapture {
        seat: Seat,
        card: Card,
    },
    /// The named capture set is not a legal capture for this card.
    IllegalCapture {
        seat: Seat,
        card: Card,
    },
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
                write!(f, "seat {} does not hold {card:?}", seat.0)
            }
            RuleError::MustCapture { seat, card } => {
                write!(f, "seat {} must capture with {card:?}", seat.0)
            }
            RuleError::IllegalCapture { seat, card } => {
                write!(f, "illegal capture set for seat {} with {card:?}", seat.0)
            }
        }
    }
}

impl std::error::Error for RuleError {}

fn derive_seed(match_seed: &[u8; 32], hand: u32, attempt: u32) -> [u8; 32] {
    let mut seed = *match_seed;
    for (i, byte) in hand.to_le_bytes().iter().enumerate() {
        seed[i] ^= byte;
    }
    for (i, byte) in attempt.to_le_bytes().iter().enumerate() {
        seed[4 + i] ^= byte;
    }
    seed[31] ^= 0x48; // 'H' for Haft va Chahar.
    let mut rng = ChaCha20Rng::from_seed(seed);
    let mut out = [0u8; 32];
    rng.fill_bytes(&mut out);
    out
}

fn draw_first_dealer(match_seed: &[u8; 32], player_count: u8) -> Seat {
    let draw_seed = derive_seed(match_seed, 0, u32::MAX);
    let deck = shuffled_deck(&draw_seed);
    let mut seat = Seat(draw_seed[0] % player_count);
    for card in deck {
        if card.rank == Rank::Ace {
            return seat;
        }
        seat = seat.next_for(player_count);
    }
    unreachable!("a 52-card deck always contains an ace")
}

/// Total deals per hand (standard rules: 3 deals of 4 in 4-player,
/// 6 deals of 4 in 2-player; both plus the 4-card pool use all 52).
pub fn total_deals(rules: &HaftVaChaharRuleSet) -> u32 {
    (52 - rules.cards_per_deal as u32) / (rules.player_count as u32 * rules.cards_per_deal as u32)
}

fn start_hand(
    rules: &HaftVaChaharRuleSet,
    match_seed: &[u8; 32],
    hand: u32,
    dealer: Seat,
) -> Phase {
    // Pool with >1 سرباز or >2 بی‌بی/شاه: gather, reshuffle, redeal.
    // A سرباز in the pool goes back and is replaced — and the final
    // table is re-validated, because the replacement card can itself
    // be a بی‌بی/شاه that pushes the pool over the >2 limit (the old
    // code only checked the pool before replacement).
    let per_deal = rules.cards_per_deal as usize;
    let mut attempt = 0u32;
    let (table, mut deck) = loop {
        let seed = derive_seed(match_seed, hand, attempt);
        let mut deck = shuffled_deck(&seed);
        let pool = &deck[..per_deal];
        let count = |rank: Rank| pool.iter().filter(|c| c.rank == rank).count();
        if count(Rank::Jack) > 1 || count(Rank::Queen) > 2 || count(Rank::King) > 2 {
            attempt += 1;
            continue;
        }
        // Table (زمین) first; a سرباز in the pool goes back and is replaced.
        let mut table: Vec<Card> = deck.drain(..per_deal).collect();
        let mut rng = ChaCha20Rng::from_seed(derive_seed(match_seed, hand, 1000 + attempt));
        while let Some(pos) = table.iter().position(|c| c.rank == Rank::Jack) {
            let jack = table.remove(pos);
            deck.push(jack);
            deck.shuffle(&mut rng);
            table.push(deck.remove(0));
        }
        let count_table = |rank: Rank| table.iter().filter(|c| c.rank == rank).count();
        if count_table(Rank::Queen) > 2 || count_table(Rank::King) > 2 {
            attempt += 1;
            continue;
        }
        break (table, deck);
    };
    let mut hands: [Vec<Card>; 4] = Default::default();
    deal_to_hands(&mut deck, &mut hands, per_deal, dealer, rules.player_count);
    Phase::Playing(Box::new(PlayingState {
        hands,
        table,
        deck,
        captured: Default::default(),
        surs: [0, 0],
        deal_number: 1,
        turn: dealer.next_for(rules.player_count),
        last_capturer: None,
        last_play: None,
    }))
}

fn deal_to_hands(
    deck: &mut Vec<Card>,
    hands: &mut [Vec<Card>; 4],
    per_deal: usize,
    dealer: Seat,
    player_count: u8,
) {
    let mut seat = dealer.next_for(player_count);
    for _ in 0..player_count {
        let take = per_deal.min(deck.len());
        hands[seat.index()].extend(deck.drain(..take));
        hands[seat.index()].sort();
        seat = seat.next_for(player_count);
    }
}

pub fn new_match(
    rules: HaftVaChaharRuleSet,
    match_seed: [u8; 32],
) -> Result<(State, Vec<Event>), RuleSetError> {
    rules.validate()?;
    let dealer = draw_first_dealer(&match_seed, rules.player_count);
    let phase = start_hand(&rules, &match_seed, 1, dealer);
    let state = State {
        rules,
        match_seed,
        hand: 1,
        dealer,
        scores: [0, 0],
        phase,
    };
    Ok((state, vec![Event::HandStarted { hand: 1, dealer }]))
}

/// Points for one team's captured pile (excluding سور and clubs majority,
/// which needs both piles — see [`score_hand`]).
pub fn pile_points(rules: &HaftVaChaharRuleSet, pile: &[Card]) -> u32 {
    pile.iter()
        .map(|c| match c.rank {
            Rank::Ace => rules.ace_points,
            Rank::Jack => rules.jack_points,
            Rank::Two if c.suit == Suit::Clubs => rules.two_of_clubs_points,
            Rank::Ten if c.suit == Suit::Diamonds => rules.ten_of_diamonds_points,
            _ => 0,
        })
        .sum()
}

/// Full hand score by team: piles + گشنیز majority + سور points.
pub fn score_hand(
    rules: &HaftVaChaharRuleSet,
    captured: &[Vec<Card>; 2],
    surs: [u32; 2],
) -> [u32; 2] {
    let net_surs = if rules.sur_cancels_opponent {
        [
            surs[0].saturating_sub(surs[1]),
            surs[1].saturating_sub(surs[0]),
        ]
    } else {
        surs
    };
    let mut points = [
        pile_points(rules, &captured[0]) + net_surs[0] * rules.sur_points,
        pile_points(rules, &captured[1]) + net_surs[1] * rules.sur_points,
    ];
    let clubs = [
        captured[0].iter().filter(|c| c.suit == Suit::Clubs).count(),
        captured[1].iter().filter(|c| c.suit == Suit::Clubs).count(),
    ];
    if clubs[0] > clubs[1] {
        points[0] += rules.clubs_majority_points;
    } else if clubs[1] > clubs[0] {
        points[1] += rules.clubs_majority_points;
    }
    points
}

pub fn apply(state: &State, action: Action) -> Result<State, RuleError> {
    apply_with_events(state, action).map(|(next, _)| next)
}

pub fn apply_with_events(state: &State, action: Action) -> Result<(State, Vec<Event>), RuleError> {
    let Action::PlayCard {
        seat,
        card,
        capture,
    } = action;
    let playing = match &state.phase {
        Phase::Playing(p) => p,
        Phase::MatchEnd { .. } => return Err(RuleError::WrongPhase),
    };
    if playing.turn != seat {
        return Err(RuleError::NotYourTurn {
            expected: playing.turn,
            got: seat,
        });
    }
    if !playing.hands[seat.index()].contains(&card) {
        return Err(RuleError::CardNotInHand { seat, card });
    }
    let legal = legal_captures(&playing.table, card);
    let mut capture_sorted = capture.clone();
    capture_sorted.sort();
    let capture_is_legal = legal.iter().any(|set| {
        let mut s = set.clone();
        s.sort();
        s == capture_sorted
    });
    if capture.is_empty() {
        if state.rules.must_capture && !legal.is_empty() {
            return Err(RuleError::MustCapture { seat, card });
        }
    } else if !capture_is_legal {
        return Err(RuleError::IllegalCapture { seat, card });
    }

    let mut next = state.clone();
    let mut events = Vec::new();
    let p = match &mut next.phase {
        Phase::Playing(p) => p,
        _ => unreachable!(),
    };
    let hand = &mut p.hands[seat.index()];
    let pos = hand.iter().position(|c| *c == card).unwrap();
    hand.remove(pos);

    let mut sur = false;
    if capture.is_empty() {
        p.table.push(card);
    } else {
        for c in &capture {
            if let Some(i) = p.table.iter().position(|t| t == c) {
                p.table.remove(i);
            }
        }
        let team = seat.team().index();
        p.captured[team].extend(capture.iter().copied());
        p.captured[team].push(card);
        p.last_capturer = Some(seat);
        let last_deal = p.deal_number >= total_deals(&next.rules);
        sur = p.table.is_empty()
            && !(card.rank == Rank::Jack && next.rules.sur_not_with_jack)
            && !(last_deal && next.rules.sur_not_on_last_deal)
            && next
                .rules
                .sur_max_match_score
                .map_or(true, |max| next.scores[team] < max);
        if sur {
            p.surs[team] += 1;
        }
    }
    p.last_play = Some(LastPlay {
        seat,
        card,
        captured: capture.clone(),
        sur,
    });
    events.push(Event::CardPlayed {
        seat,
        card,
        captured: capture,
        sur,
    });
    p.turn = seat.next_for(next.rules.player_count);

    if p.hands.iter().all(|h| h.is_empty()) {
        if !p.deck.is_empty() {
            // Refill hands; table stays as it is.
            let per_deal = next.rules.cards_per_deal as usize;
            let dealer = next.dealer;
            let player_count = next.rules.player_count;
            deal_to_hands(&mut p.deck, &mut p.hands, per_deal, dealer, player_count);
            p.deal_number += 1;
            p.turn = dealer.next_for(player_count);
            events.push(Event::CardsDealt {
                deal_number: p.deal_number,
            });
        } else {
            // Hand end: remaining table to the last capturer.
            if let Some(last) = p.last_capturer {
                let rest: Vec<Card> = p.table.drain(..).collect();
                p.captured[last.team().index()].extend(rest);
            }
            let hand_points = score_hand(&next.rules, &p.captured, p.surs);
            let surs = p.surs;
            next.scores[0] += hand_points[0];
            next.scores[1] += hand_points[1];
            events.push(Event::HandScored {
                hand_points,
                surs,
                scores: next.scores,
            });
            let target = next.rules.match_target_points;
            let winner = if next.scores[0] >= target || next.scores[1] >= target {
                if next.scores[0] > next.scores[1] {
                    Some(Team::A)
                } else if next.scores[1] > next.scores[0] {
                    Some(Team::B)
                } else {
                    None // exact tie: another hand
                }
            } else {
                None
            };
            if let Some(team) = winner {
                next.phase = Phase::MatchEnd { winner: team };
                events.push(Event::MatchWon {
                    team,
                    scores: next.scores,
                });
            } else {
                next.hand += 1;
                next.dealer = next.dealer.next_for(next.rules.player_count);
                let (rules, seed, hand_no, dealer) =
                    (next.rules.clone(), next.match_seed, next.hand, next.dealer);
                next.phase = start_hand(&rules, &seed, hand_no, dealer);
                events.push(Event::HandStarted {
                    hand: hand_no,
                    dealer,
                });
            }
        }
    }
    Ok((next, events))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(suit: Suit, rank: Rank) -> Card {
        Card::new(suit, rank)
    }

    #[test]
    fn capture_rules() {
        // 5 captures 6, or 2+4, or ace+5? (1+5=6) etc.
        let table = vec![
            card(Suit::Hearts, Rank::Six),
            card(Suit::Clubs, Rank::Two),
            card(Suit::Spades, Rank::Four),
            card(Suit::Diamonds, Rank::King),
        ];
        let caps = legal_captures(&table, card(Suit::Hearts, Rank::Five));
        assert!(caps.contains(&vec![card(Suit::Hearts, Rank::Six)]));
        assert!(caps.iter().any(|s| s.len() == 2));
        // King only pairs with King.
        assert_eq!(
            legal_captures(&table, card(Suit::Spades, Rank::King)),
            vec![vec![card(Suit::Diamonds, Rank::King)]]
        );
        // Jack sweeps numerals, leaves King.
        let caps = legal_captures(&table, card(Suit::Spades, Rank::Jack));
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].len(), 3);
        // Ace captures 10.
        let table = vec![card(Suit::Diamonds, Rank::Ten)];
        assert_eq!(
            legal_captures(&table, card(Suit::Clubs, Rank::Ace)).len(),
            1
        );
    }

    #[test]
    fn new_match_deals_four_each_and_pool_without_jack() {
        for seed_byte in 0..40u8 {
            let (state, _) = new_match(HaftVaChaharRuleSet::default(), [seed_byte; 32]).unwrap();
            match state.phase() {
                Phase::Playing(p) => {
                    assert!(p.hands.iter().all(|h| h.len() == 4));
                    assert_eq!(p.table.len(), 4);
                    assert!(p.table.iter().all(|c| c.rank != Rank::Jack));
                    assert_eq!(p.deck.len(), 52 - 20);
                }
                _ => panic!("playing"),
            }
        }
    }

    #[test]
    fn scoring_standard() {
        let rules = HaftVaChaharRuleSet::default();
        assert_eq!(rules.hand_points_without_sur(), 20);
        let captured = [
            vec![
                card(Suit::Clubs, Rank::Two),
                card(Suit::Diamonds, Rank::Ten),
                card(Suit::Hearts, Rank::Ace),
                card(Suit::Clubs, Rank::Five),
                card(Suit::Clubs, Rank::Six),
            ],
            vec![card(Suit::Spades, Rank::Jack), card(Suit::Clubs, Rank::Ace)],
        ];
        // A: 2+3+1 + clubs majority (3 vs 2)=7 => 13; B: jack1+ace1=2, sur 5.
        assert_eq!(score_hand(&rules, &captured, [0, 1]), [13, 7]);
    }

    /// Scoring audit: a whole deck split between the teams always
    /// sums to the 20 hand points (4 aces + 4 jacks + 2♣ + 10♦ +
    /// clubs majority) plus 5 per سور — سورs never cancel each
    /// other (owner rule 2026-12-19).
    #[test]
    fn scoring_audit_full_deck_sums_to_twenty_plus_sur_points() {
        let rules = HaftVaChaharRuleSet::default();
        let deck = crate::card::full_deck();
        for split in [0usize, 7, 13, 26, 39, 52] {
            let captured = [deck[..split].to_vec(), deck[split..].to_vec()];
            // One team holds every club except at the extremes;
            // majority always lands somewhere with a full deck.
            let plain = score_hand(&rules, &captured, [0, 0]);
            assert_eq!(plain[0] + plain[1], 20, "split {split}");
            let both = score_hand(&rules, &captured, [2, 2]);
            assert_eq!(both, [plain[0] + 10, plain[1] + 10], "surs never cancel, split {split}");
            let net = score_hand(&rules, &captured, [3, 1]);
            assert_eq!(net[0], plain[0] + 15, "3 surs = +15, split {split}");
            assert_eq!(net[1], plain[1] + 5, "1 sur = +5, split {split}");
        }
    }

    fn playing_state(
        hands: [Vec<Card>; 4],
        table: Vec<Card>,
        deck: Vec<Card>,
        turn: Seat,
    ) -> State {
        State {
            rules: HaftVaChaharRuleSet::default(),
            match_seed: [0u8; 32],
            hand: 1,
            dealer: Seat(1),
            scores: [0, 0],
            phase: Phase::Playing(Box::new(PlayingState {
                hands,
                table,
                deck,
                captured: [Vec::new(), Vec::new()],
                surs: [0, 0],
                deal_number: 1,
                turn,
                last_capturer: None,
                last_play: None,
            })),
        }
    }

    /// Audit 2026-12-17: a capture does NOT grant another turn in
    /// هفت و چهار — play simply rotates counter-clockwise, and
    /// clearing the table (سور) still passes the turn on.
    #[test]
    fn capture_and_sur_pass_turn_to_next_player() {
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[0] = vec![card(Suit::Hearts, Rank::Five), card(Suit::Clubs, Rank::Three)];
        hands[1] = vec![card(Suit::Clubs, Rank::Four)];
        hands[2] = vec![card(Suit::Clubs, Rank::Seven)];
        hands[3] = vec![card(Suit::Clubs, Rank::Eight)];
        // Table holds only the six: 5 captures it and clears = سور.
        let state = playing_state(
            hands,
            vec![card(Suit::Spades, Rank::Six)],
            vec![card(Suit::Diamonds, Rank::Nine)],
            Seat(0),
        );
        let (state, events) = apply_with_events(
            &state,
            Action::PlayCard {
                seat: Seat(0),
                card: card(Suit::Hearts, Rank::Five),
                capture: vec![card(Suit::Spades, Rank::Six)],
            },
        )
        .unwrap();
        assert!(events.iter().any(|e| matches!(e, Event::CardPlayed { seat, sur: true, .. } if *seat == Seat(0))));
        match state.phase() {
            Phase::Playing(p) => {
                assert_eq!(p.turn, Seat(3), "next player counter-clockwise");
                assert_eq!(p.surs, [1, 0]);
                assert!(p.table.is_empty());
                assert_eq!(p.last_capturer, Some(Seat(0)));
            }
            other => panic!("expected playing, got {other:?}"),
        }
    }

    /// Standard Pasur (owner 2026-12-23: «سرباز انداختم کل زمین رو
    /// بردم ولی چرا سور شد؟»): a Jack sweep clearing the table is
    /// NOT سور. Non-Jack clears still score سور (+5), including on
    /// the last deal / at a high match score (owner 2026-12-19:
    /// «۵ روی زمین بود با ورق ۶ برش داشتم ولی سور نشد»).
    #[test]
    fn jack_sweep_is_not_sur_but_other_clears_are() {
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[0] = vec![card(Suit::Spades, Rank::Jack), card(Suit::Clubs, Rank::Three)];
        hands[1] = vec![card(Suit::Clubs, Rank::Four)];
        hands[2] = vec![card(Suit::Clubs, Rank::Seven)];
        hands[3] = vec![card(Suit::Clubs, Rank::Eight)];
        let state = playing_state(
            hands,
            vec![card(Suit::Hearts, Rank::Six)],
            vec![card(Suit::Diamonds, Rank::Nine)],
            Seat(0),
        );
        let (state, events) = apply_with_events(
            &state,
            Action::PlayCard {
                seat: Seat(0),
                card: card(Suit::Spades, Rank::Jack),
                capture: vec![card(Suit::Hearts, Rank::Six)],
            },
        )
        .unwrap();
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::CardPlayed { seat, sur: false, .. } if *seat == Seat(0)
            )),
            "jack clear must not emit sur (no banner/shake/voice client-side)"
        );
        match state.phase() {
            Phase::Playing(p) => {
                assert_eq!(p.surs, [0, 0], "jack sweep clearing the table is not sur");
                assert_eq!(p.last_play.as_ref().map(|lp| lp.sur), Some(false));
                assert!(p.table.is_empty());
            }
            other => panic!("expected playing, got {other:?}"),
        }

        // Exact owner case on the LAST deal with a high match
        // score: only a 5 on the table, captured with a 6 — سور.
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[0] = vec![card(Suit::Hearts, Rank::Six), card(Suit::Clubs, Rank::Three)];
        hands[1] = vec![card(Suit::Clubs, Rank::Four)];
        hands[2] = vec![card(Suit::Clubs, Rank::Seven)];
        hands[3] = vec![card(Suit::Clubs, Rank::Eight)];
        let mut state = playing_state(
            hands,
            vec![card(Suit::Spades, Rank::Five)],
            Vec::new(),
            Seat(0),
        );
        state.scores = [55, 40];
        if let Phase::Playing(p) = &mut state.phase {
            p.deal_number = total_deals(&state.rules);
        }
        let (state, events) = apply_with_events(
            &state,
            Action::PlayCard {
                seat: Seat(0),
                card: card(Suit::Hearts, Rank::Six),
                capture: vec![card(Suit::Spades, Rank::Five)],
            },
        )
        .unwrap();
        assert!(events.iter().any(|e| matches!(e, Event::CardPlayed { seat, sur: true, .. } if *seat == Seat(0))));
        match state.phase() {
            Phase::Playing(p) => assert_eq!(p.surs, [1, 0], "5 captured by 6 on last deal is sur"),
            other => panic!("expected playing, got {other:?}"),
        }
    }

    /// Hand-end totals (audit 2026-12-27): the LAST card of the hand
    /// clearing the table with a سرباز scores no سور (+0 — only the
    /// captured Jack's own 1 pile point), while an ordinary last-card
    /// clear scores the full +5 in HandScored. Also covers 2-player:
    /// seat 1 (team B) Jack clear is not سور, ordinary clear is.
    #[test]
    fn jack_clear_on_final_card_scores_no_sur_ordinary_clear_scores_five() {
        // Final card, Jack sweep: hand_points = [1, 0] (Jack pile
        // point only, no clubs majority at 0-0, no +5 سور).
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[0] = vec![card(Suit::Spades, Rank::Jack)];
        let mut state = playing_state(
            hands,
            vec![card(Suit::Hearts, Rank::Six)],
            Vec::new(),
            Seat(0),
        );
        if let Phase::Playing(p) = &mut state.phase {
            p.deal_number = total_deals(&state.rules);
        }
        let (state, events) = apply_with_events(
            &state,
            Action::PlayCard {
                seat: Seat(0),
                card: card(Suit::Spades, Rank::Jack),
                capture: vec![card(Suit::Hearts, Rank::Six)],
            },
        )
        .unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            Event::HandScored { hand_points: [1, 0], surs: [0, 0], scores: [1, 0] }
        )), "jack final clear: +0 sur, events {events:?}");
        assert_eq!(state.scores(), [1, 0]);

        // Final card, ordinary clear (6 takes the 5): +5 سور and
        // nothing else (no pile points, clubs 0-0).
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[0] = vec![card(Suit::Hearts, Rank::Six)];
        let mut state = playing_state(
            hands,
            vec![card(Suit::Spades, Rank::Five)],
            Vec::new(),
            Seat(0),
        );
        if let Phase::Playing(p) = &mut state.phase {
            p.deal_number = total_deals(&state.rules);
        }
        let (state, events) = apply_with_events(
            &state,
            Action::PlayCard {
                seat: Seat(0),
                card: card(Suit::Hearts, Rank::Six),
                capture: vec![card(Suit::Spades, Rank::Five)],
            },
        )
        .unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            Event::HandScored { hand_points: [5, 0], surs: [1, 0], scores: [5, 0] }
        )), "ordinary final clear: +5 sur, events {events:?}");
        assert_eq!(state.scores(), [5, 0]);

        // 2-player: seat 1 is team B. Jack clear -> no سور;
        // ordinary clear -> سور for team B.
        for (played, table_card, expect_sur, expect_surs) in [
            (card(Suit::Spades, Rank::Jack), card(Suit::Hearts, Rank::Six), false, [0, 0]),
            (card(Suit::Hearts, Rank::Six), card(Suit::Spades, Rank::Five), true, [0, 1]),
        ] {
            let mut hands: [Vec<Card>; 4] = Default::default();
            hands[0] = vec![card(Suit::Clubs, Rank::Three)];
            hands[1] = vec![played, card(Suit::Clubs, Rank::Four)];
            let mut state = playing_state(hands, vec![table_card], Vec::new(), Seat(1));
            state.rules.player_count = 2;
            let (state, events) = apply_with_events(
                &state,
                Action::PlayCard {
                    seat: Seat(1),
                    card: played,
                    capture: vec![table_card],
                },
            )
            .unwrap();
            assert!(events.iter().any(|e| matches!(
                e,
                Event::CardPlayed { seat, sur, .. } if *seat == Seat(1) && *sur == expect_sur
            )), "2p played {played:?}");
            match state.phase() {
                Phase::Playing(p) => assert_eq!(p.surs, expect_surs, "2p played {played:?}"),
                other => panic!("expected playing, got {other:?}"),
            }
        }
    }

    /// Audit 2026-12-17: when the hand ends, whatever is left on the
    /// table goes to the last capturer's team.
    #[test]
    fn remaining_table_goes_to_last_capturer_at_hand_end() {
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[0] = vec![card(Suit::Hearts, Rank::King)];
        let mut state = playing_state(
            hands,
            vec![card(Suit::Diamonds, Rank::Ten)],
            Vec::new(),
            Seat(0),
        );
        if let Phase::Playing(p) = &mut state.phase {
            p.last_capturer = Some(Seat(0));
            p.captured[0] = vec![card(Suit::Clubs, Rank::Ace)];
        }
        // King cannot capture the ten, so it trails; hand ends and the
        // ten (3 points) must land with seat 0's team.
        let state = apply(
            &state,
            Action::PlayCard {
                seat: Seat(0),
                card: card(Suit::Hearts, Rank::King),
                capture: Vec::new(),
            },
        )
        .unwrap();
        // New hand or match end: either way team 0 scored the ace (1)
        // plus the ten of diamonds (3), team 1 scored nothing extra
        // from the table remainder.
        assert!(state.scores()[0] >= 4, "scores {:?}", state.scores());
    }
}
