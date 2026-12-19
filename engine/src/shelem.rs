//! Shelem (شلم) state machine: اعلام (bidding), زمین/طاق (widow) pickup and
//! discard, trump set by the declarer's first lead, 12 tricks, point
//! scoring, شلم bonus, dealer rotation, and match end. Pure reducer — no
//! I/O, deterministic from seed. Design: `docs/shelem-design.md`.
//!
//! The full [`State`] is server-only: it contains every hand, the widow,
//! the discards, and the match seed. Clients must only ever receive a
//! [`crate::projection::ShelemPlayerView`].

use crate::card::{shuffled_deck, Card, Rank, Suit};
use crate::ruleset::{AllPassRule, MakeBidScoring, RuleSetError, ShelemRuleSet};
use crate::seat::{Seat, Team};
use crate::trick::{is_legal, led_suit, trick_winner, PlayedCard};
use rand::RngCore;
use rand::SeedableRng;
use rand_chacha::ChaCha20Rng;
use serde::{Deserialize, Serialize};
use std::fmt;

/// One public entry in the اعلام (bidding) history: a bid amount, or
/// `None` for پاس (pass).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BidRecord {
    pub seat: Seat,
    pub bid: Option<u32>,
}

/// State while اعلام (bidding) is running. `hands` and `widow` are hidden:
/// each player sees only their own hand (via projection), nobody sees the
/// widow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BiddingState {
    pub hands: [Vec<Card>; 4],
    /// زمین/طاق — face-down widow cards. Server-only until pickup.
    pub widow: Vec<Card>,
    /// Whose turn it is to bid or pass.
    pub turn: Seat,
    /// Current high bid and who made it, if anyone has bid.
    pub current_bid: Option<(Seat, u32)>,
    /// Who has passed; پاس is final for the hand.
    pub passed: [bool; 4],
    /// Public bidding history, in order.
    pub history: Vec<BidRecord>,
}

/// State after the declarer (حاکم) took the widow and must discard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscardState {
    /// Declarer holds `cards_per_player + widow_size` cards; others hold
    /// `cards_per_player`. Server-only.
    pub hands: [Vec<Card>; 4],
    pub declarer: Seat,
    pub bid: u32,
}

/// State while tricks are being played.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayingState {
    /// Every player's remaining cards. Server-only.
    pub hands: [Vec<Card>; 4],
    /// The declarer's face-down discards. Server-only; never revealed.
    pub discards: Vec<Card>,
    pub declarer: Seat,
    pub bid: u32,
    /// حکم — trump suit; `None` until the declarer's first lead sets it.
    pub trump: Option<Suit>,
    /// Who led the current trick.
    pub leader: Seat,
    /// Whose turn it is.
    pub turn: Seat,
    /// Cards played into the current trick (دست) so far, in play order.
    pub current_trick: Vec<PlayedCard>,
    /// Completed tricks this hand, in order.
    pub completed_tricks: Vec<Vec<PlayedCard>>,
    /// Tricks won this hand, indexed by `Team::index`.
    pub tricks_won: [u8; 2],
    /// Points captured in completed tricks, by team. Discard points are
    /// added only at hand end so they are never revealed early.
    pub points_taken: [u32; 2],
    /// Winner of the most recently completed trick, if any.
    pub last_trick_winner: Option<Seat>,
}

/// The phase of a Shelem match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// اعلام — bidding for the widow and the contract.
    Bidding(Box<BiddingState>),
    /// Declarer took the widow and must discard.
    Discard(Box<DiscardState>),
    /// Tricks are being played.
    Playing(Box<PlayingState>),
    /// The match is over.
    MatchEnd { winner: Team },
}

/// Full authoritative match state. Server-only — never send to clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    rules: ShelemRuleSet,
    /// Match seed. Hidden: knowing it reveals every hand. Stored server-side
    /// per match for audit/replay; never projected to clients.
    match_seed: [u8; 32],
    /// Hand (دست) number, starting at 1. Redeals keep the same number.
    hand: u32,
    /// How many times this hand has been redealt after all-pass.
    deal_attempt: u32,
    dealer: Seat,
    /// Match scores by team; may go negative.
    scores: [i32; 2],
    phase: Phase,
}

impl State {
    pub fn rules(&self) -> &ShelemRuleSet {
        &self.rules
    }
    pub fn hand(&self) -> u32 {
        self.hand
    }
    pub fn dealer(&self) -> Seat {
        self.dealer
    }
    pub fn scores(&self) -> [i32; 2] {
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
    /// The declarer (حاکم), once bidding has produced one.
    pub fn declarer(&self) -> Option<Seat> {
        match &self.phase {
            Phase::Bidding(b) => b.current_bid.map(|(seat, _)| seat),
            Phase::Discard(d) => Some(d.declarer),
            Phase::Playing(p) => Some(p.declarer),
            Phase::MatchEnd { .. } => None,
        }
    }
}

/// A player intent. The server validates it through [`apply`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    /// اعلام — bid `amount` points.
    Bid { seat: Seat, amount: u32 },
    /// پاس — pass; final for this hand.
    Pass { seat: Seat },
    /// Declarer discards exactly `widow_size` cards face down.
    Discard { seat: Seat, cards: Vec<Card> },
    /// Play a card into the current trick.
    PlayCard { seat: Seat, card: Card },
}

impl Action {
    pub fn seat(&self) -> Seat {
        match *self {
            Action::Bid { seat, .. } => seat,
            Action::Pass { seat } => seat,
            Action::Discard { seat, .. } => seat,
            Action::PlayCard { seat, .. } => seat,
        }
    }
}

/// Typed events emitted by a transition, for broadcast/animation. Events
/// never contain hidden cards: widow pickup and discards are count-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    /// A new hand begins; اعلام starts with the player after the dealer.
    HandStarted { hand: u32, dealer: Seat },
    /// Everyone passed; the hand is redealt with the next dealer.
    HandRedealt { hand: u32, dealer: Seat },
    /// A bid was placed.
    BidPlaced { seat: Seat, amount: u32 },
    /// A player passed (پاس).
    Passed { seat: Seat },
    /// Bidding ended; `seat` is declarer (حاکم) at `amount`.
    BiddingWon { seat: Seat, amount: u32 },
    /// Declarer took the زمین/طاق (widow). Cards are not revealed.
    WidowTaken { seat: Seat },
    /// Declarer discarded face down. Cards are not revealed.
    CardsDiscarded { seat: Seat, count: u8 },
    /// The declarer's first lead set حکم (trump).
    TrumpSet { seat: Seat, suit: Suit },
    /// A card was played into the current trick.
    CardPlayed { seat: Seat, card: Card },
    /// A trick was completed and won.
    TrickWon {
        seat: Seat,
        tricks_won: [u8; 2],
        points_taken: [u32; 2],
    },
    /// A hand ended and points were scored.
    HandScored {
        declarer: Seat,
        bid: u32,
        /// Points the declarer's team captured (incl. discards per rules).
        declarer_points: u32,
        /// Points the defending team captured.
        defender_points: u32,
        /// Score change by team index.
        score_delta: [i32; 2],
        scores: [i32; 2],
        /// شلم — declarer's team took every trick.
        shelem: bool,
    },
    /// The match ended.
    MatchWon { team: Team, scores: [i32; 2] },
}

/// Why an action was rejected. State is never mutated on error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleError {
    /// Action does not match the current phase.
    WrongPhase,
    /// It is another seat's turn (or another seat is declarer).
    NotYourTurn { expected: Seat, got: Seat },
    /// پاس is final: this seat already passed and cannot bid or pass again.
    AlreadyPassed { seat: Seat },
    /// Bid below the minimum opening bid.
    BidTooLow { minimum: u32, got: u32 },
    /// Bid does not exceed the current high bid.
    BidNotHigher { current: u32, got: u32 },
    /// Bid is not `min_bid + k * bid_step`.
    InvalidBidStep { step: u32, got: u32 },
    /// Bid above the maximum allowed.
    BidTooHigh { maximum: u32, got: u32 },
    /// Forced-bid variant: the last player may not pass without a bid.
    MustBid { seat: Seat },
    /// Declarer must discard exactly `widow_size` cards.
    WrongDiscardCount { expected: u8, got: usize },
    /// The same card appears twice in the discard.
    DuplicateCard { card: Card },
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
            RuleError::AlreadyPassed { seat } => {
                write!(f, "seat {} already passed; pass is final", seat.0)
            }
            RuleError::BidTooLow { minimum, got } => {
                write!(f, "bid {got} below minimum {minimum}")
            }
            RuleError::BidNotHigher { current, got } => {
                write!(f, "bid {got} does not exceed current bid {current}")
            }
            RuleError::InvalidBidStep { step, got } => {
                write!(f, "bid {got} is not on the {step}-point step")
            }
            RuleError::BidTooHigh { maximum, got } => {
                write!(f, "bid {got} above maximum {maximum}")
            }
            RuleError::MustBid { seat } => {
                write!(f, "seat {} must bid; passing is not allowed", seat.0)
            }
            RuleError::WrongDiscardCount { expected, got } => {
                write!(f, "must discard exactly {expected} cards, got {got}")
            }
            RuleError::DuplicateCard { card } => {
                write!(f, "card {card:?} discarded twice")
            }
            RuleError::CardNotInHand { seat, card } => {
                write!(f, "seat {} does not hold {card:?}", seat.0)
            }
            RuleError::MustFollowSuit { seat, suit } => {
                write!(f, "seat {} must follow suit {suit:?}", seat.0)
            }
        }
    }
}

impl std::error::Error for RuleError {}

/// Derives a per-hand, per-attempt deal seed from the match seed, so the
/// whole match (including redeals) replays from the single stored seed.
fn derive_seed(match_seed: &[u8; 32], hand: u32, attempt: u32) -> [u8; 32] {
    let mut seed = *match_seed;
    for (i, byte) in hand.to_le_bytes().iter().enumerate() {
        seed[i] ^= byte;
    }
    for (i, byte) in attempt.to_le_bytes().iter().enumerate() {
        seed[4 + i] ^= byte;
    }
    seed[31] ^= 0x53; // 'S' for Shelem: distinct from Hokm derivations.
    let mut rng = ChaCha20Rng::from_seed(seed);
    let mut out = [0u8; 32];
    rng.fill_bytes(&mut out);
    out
}

/// Ace-draw for the first dealer, mirroring Hokm's first-حاکم draw:
/// deal face-up counter-clockwise until the first آس (ace).
fn draw_first_dealer(match_seed: &[u8; 32], player_count: u8) -> Seat {
    let draw_seed = derive_seed(match_seed, 0, u32::MAX);
    let deck = shuffled_deck(&draw_seed);
    // Seed-derived starting seat, same fairness fix as Hokm's ace-draw.
    let mut seat = Seat(draw_seed[0] % player_count);
    for card in deck {
        if card.rank == Rank::Ace {
            return seat;
        }
        seat = seat.next_for(player_count);
    }
    unreachable!("a 52-card deck always contains an ace")
}

/// Deals a hand: packets of up to 4 in turn order starting with the
/// player after the dealer; the next `widow_size` cards are the
/// زمین/طاق (widow). 2-player: 12 each + 4 widow and the remaining 24
/// cards stay undealt/unused (their point cards are simply not in play).
fn deal(rules: &ShelemRuleSet, seed: &[u8; 32], dealer: Seat) -> ([Vec<Card>; 4], Vec<Card>) {
    let deck = shuffled_deck(seed);
    let per_player = rules.cards_per_player as usize;
    let player_count = rules.player_count;
    let (to_deal, rest) = deck.split_at(player_count as usize * per_player);
    let widow = &rest[..rules.widow_size as usize];
    let mut hands: [Vec<Card>; 4] = Default::default();
    let mut dealt = 0usize;
    let mut seat = dealer.next_for(player_count);
    while dealt < to_deal.len() {
        let take = 4
            .min(per_player - hands[seat.index()].len())
            .min(to_deal.len() - dealt);
        hands[seat.index()].extend_from_slice(&to_deal[dealt..dealt + take]);
        dealt += take;
        seat = seat.next_for(player_count);
    }
    for hand in &mut hands {
        hand.sort();
    }
    (hands, widow.to_vec())
}

/// Builds the bidding phase for a hand.
fn start_hand(
    rules: &ShelemRuleSet,
    match_seed: &[u8; 32],
    hand: u32,
    attempt: u32,
    dealer: Seat,
) -> Phase {
    let seed = derive_seed(match_seed, hand, attempt);
    let (hands, widow) = deal(rules, &seed, dealer);
    Phase::Bidding(Box::new(BiddingState {
        hands,
        widow,
        turn: dealer.next_for(rules.player_count),
        current_bid: None,
        passed: [false; 4],
        history: Vec::new(),
    }))
}

/// Starts a new match: validates rules, draws the first dealer, deals
/// hand 1 and opens اعلام (bidding).
pub fn new_match(
    rules: ShelemRuleSet,
    match_seed: [u8; 32],
) -> Result<(State, Vec<Event>), RuleSetError> {
    rules.validate()?;
    let dealer = draw_first_dealer(&match_seed, rules.player_count);
    let phase = start_hand(&rules, &match_seed, 1, 0, dealer);
    let state = State {
        rules,
        match_seed,
        hand: 1,
        deal_attempt: 0,
        dealer,
        scores: [0, 0],
        phase,
    };
    let events = vec![Event::HandStarted { hand: 1, dealer }];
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
        Action::Bid { seat, amount } => bid(state, seat, amount),
        Action::Pass { seat } => pass(state, seat),
        Action::Discard { seat, cards } => discard(state, seat, cards),
        Action::PlayCard { seat, card } => play_card(state, seat, card),
    }
}

/// Next active seat from `from` that has not passed.
fn next_active(from: Seat, passed: &[bool; 4], player_count: u8) -> Seat {
    let mut seat = from.next_for(player_count);
    while passed[seat.index()] {
        seat = seat.next_for(player_count);
    }
    seat
}

fn passed_count(passed: &[bool; 4]) -> usize {
    passed.iter().filter(|&&p| p).count()
}

/// Ends bidding: declarer takes the widow and must discard. Caller has
/// already recorded the final bid/pass in `next_state`.
fn end_bidding(next_state: &mut State, events: &mut Vec<Event>) {
    let bidding = match &next_state.phase {
        Phase::Bidding(b) => b.clone(),
        _ => unreachable!("end_bidding only from bidding phase"),
    };
    let (declarer, amount) = bidding.current_bid.expect("bidding ends with a bid");
    let mut hands = bidding.hands;
    hands[declarer.index()].extend(bidding.widow.iter().copied());
    hands[declarer.index()].sort();
    next_state.phase = Phase::Discard(Box::new(DiscardState {
        hands,
        declarer,
        bid: amount,
    }));
    events.push(Event::BiddingWon {
        seat: declarer,
        amount,
    });
    events.push(Event::WidowTaken { seat: declarer });
}

fn bid(state: &State, seat: Seat, amount: u32) -> Result<(State, Vec<Event>), RuleError> {
    let bidding = match &state.phase {
        Phase::Bidding(b) => b,
        _ => return Err(RuleError::WrongPhase),
    };
    // Out-of-range seat must error, never panic indexing
    // `passed` (audit 2026-12-19).
    if seat.index() >= state.rules.player_count as usize {
        return Err(RuleError::NotYourTurn {
            expected: bidding.turn,
            got: seat,
        });
    }
    if bidding.passed[seat.index()] {
        return Err(RuleError::AlreadyPassed { seat });
    }
    if seat != bidding.turn {
        return Err(RuleError::NotYourTurn {
            expected: bidding.turn,
            got: seat,
        });
    }
    let rules = &state.rules;
    if amount < rules.min_bid {
        return Err(RuleError::BidTooLow {
            minimum: rules.min_bid,
            got: amount,
        });
    }
    if !(amount - rules.min_bid).is_multiple_of(rules.bid_step) {
        return Err(RuleError::InvalidBidStep {
            step: rules.bid_step,
            got: amount,
        });
    }
    if amount > rules.max_allowed_bid() {
        return Err(RuleError::BidTooHigh {
            maximum: rules.max_allowed_bid(),
            got: amount,
        });
    }
    if let Some((_, current)) = bidding.current_bid {
        if amount <= current {
            return Err(RuleError::BidNotHigher {
                current,
                got: amount,
            });
        }
    }

    let mut next_state = state.clone();
    let mut events = vec![Event::BidPlaced { seat, amount }];
    let bidding = match &mut next_state.phase {
        Phase::Bidding(b) => b,
        _ => unreachable!(),
    };
    bidding.current_bid = Some((seat, amount));
    bidding.history.push(BidRecord {
        seat,
        bid: Some(amount),
    });
    if passed_count(&bidding.passed) == rules.player_count as usize - 1 {
        // Only reachable in the forced-bid variant: everyone else passed.
        end_bidding(&mut next_state, &mut events);
    } else {
        bidding.turn = next_active(seat, &bidding.passed, rules.player_count);
    }
    Ok((next_state, events))
}

fn pass(state: &State, seat: Seat) -> Result<(State, Vec<Event>), RuleError> {
    let bidding = match &state.phase {
        Phase::Bidding(b) => b,
        _ => return Err(RuleError::WrongPhase),
    };
    // Out-of-range seat must error, never panic indexing
    // `passed` (audit 2026-12-19).
    if seat.index() >= state.rules.player_count as usize {
        return Err(RuleError::NotYourTurn {
            expected: bidding.turn,
            got: seat,
        });
    }
    if bidding.passed[seat.index()] {
        return Err(RuleError::AlreadyPassed { seat });
    }
    if seat != bidding.turn {
        return Err(RuleError::NotYourTurn {
            expected: bidding.turn,
            got: seat,
        });
    }
    if bidding.current_bid.is_none()
        && passed_count(&bidding.passed) == state.rules.player_count as usize - 1
        && state.rules.all_pass == AllPassRule::ForcedMinBid
    {
        return Err(RuleError::MustBid { seat });
    }

    let mut next_state = state.clone();
    let mut events = vec![Event::Passed { seat }];
    let (all_passed, bidding_over) = {
        let bidding = match &mut next_state.phase {
            Phase::Bidding(b) => b,
            _ => unreachable!(),
        };
        bidding.passed[seat.index()] = true;
        bidding.history.push(BidRecord { seat, bid: None });
        (
            passed_count(&bidding.passed) == state.rules.player_count as usize,
            passed_count(&bidding.passed) == state.rules.player_count as usize - 1
                && bidding.current_bid.is_some(),
        )
    };

    if all_passed {
        // Redeal variant: next dealer, same hand number, fresh shuffle.
        next_state.dealer = state.dealer.next_for(state.rules.player_count);
        next_state.deal_attempt += 1;
        next_state.phase = start_hand(
            &next_state.rules,
            &next_state.match_seed,
            next_state.hand,
            next_state.deal_attempt,
            next_state.dealer,
        );
        events.push(Event::HandRedealt {
            hand: next_state.hand,
            dealer: next_state.dealer,
        });
        return Ok((next_state, events));
    }
    if bidding_over {
        end_bidding(&mut next_state, &mut events);
        return Ok((next_state, events));
    }
    let bidding = match &mut next_state.phase {
        Phase::Bidding(b) => b,
        _ => unreachable!(),
    };
    bidding.turn = next_active(seat, &bidding.passed, state.rules.player_count);
    Ok((next_state, events))
}

fn discard(state: &State, seat: Seat, cards: Vec<Card>) -> Result<(State, Vec<Event>), RuleError> {
    let discard_state = match &state.phase {
        Phase::Discard(d) => d,
        _ => return Err(RuleError::WrongPhase),
    };
    if seat != discard_state.declarer {
        return Err(RuleError::NotYourTurn {
            expected: discard_state.declarer,
            got: seat,
        });
    }
    if cards.len() != state.rules.widow_size as usize {
        return Err(RuleError::WrongDiscardCount {
            expected: state.rules.widow_size,
            got: cards.len(),
        });
    }
    let hand = &discard_state.hands[seat.index()];
    for (i, card) in cards.iter().enumerate() {
        if cards[..i].contains(card) {
            return Err(RuleError::DuplicateCard { card: *card });
        }
        if !hand.contains(card) {
            return Err(RuleError::CardNotInHand { seat, card: *card });
        }
    }

    let mut next_state = state.clone();
    let mut hands = discard_state.hands.clone();
    for card in &cards {
        let pos = hands[seat.index()]
            .iter()
            .position(|c| c == card)
            .expect("card checked in hand");
        hands[seat.index()].remove(pos);
    }
    let count = cards.len() as u8;
    next_state.phase = Phase::Playing(Box::new(PlayingState {
        hands,
        discards: cards,
        declarer: discard_state.declarer,
        bid: discard_state.bid,
        trump: None,
        leader: discard_state.declarer,
        turn: discard_state.declarer,
        current_trick: Vec::new(),
        completed_tricks: Vec::new(),
        tricks_won: [0, 0],
        points_taken: [0, 0],
        last_trick_winner: None,
    }));
    Ok((next_state, vec![Event::CardsDiscarded { seat, count }]))
}

fn play_card(state: &State, seat: Seat, card: Card) -> Result<(State, Vec<Event>), RuleError> {
    let playing = match &state.phase {
        Phase::Playing(p) => p,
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
        Phase::Playing(p) => p,
        _ => unreachable!(),
    };
    let pos = playing.hands[seat.index()]
        .iter()
        .position(|c| *c == card)
        .expect("card checked in hand");
    playing.hands[seat.index()].remove(pos);
    if playing.trump.is_none() {
        // Declarer's first lead sets حکم (trump).
        playing.trump = Some(card.suit);
        events.push(Event::TrumpSet {
            seat,
            suit: card.suit,
        });
    }
    playing.current_trick.push(PlayedCard { seat, card });

    if playing.current_trick.len() < state.rules.player_count as usize {
        playing.turn = seat.next_for(state.rules.player_count);
        return Ok((next_state, events));
    }

    // Trick complete.
    let trump = playing.trump.expect("trump set on first lead");
    let winner_seat = trick_winner(&playing.current_trick, trump).expect("trick is complete");
    let trick = std::mem::take(&mut playing.current_trick);
    let trick_value = state.rules.trick_points
        + trick
            .iter()
            .map(|pc| state.rules.card_points(pc.card.rank))
            .sum::<u32>();
    playing.completed_tricks.push(trick);
    playing.tricks_won[winner_seat.team().index()] += 1;
    playing.points_taken[winner_seat.team().index()] += trick_value;
    playing.last_trick_winner = Some(winner_seat);
    playing.leader = winner_seat;
    playing.turn = winner_seat;
    events.push(Event::TrickWon {
        seat: winner_seat,
        tricks_won: playing.tricks_won,
        points_taken: playing.points_taken,
    });

    if !playing.hands.iter().all(|h| h.is_empty()) {
        return Ok((next_state, events));
    }
    score_hand(&mut next_state, &mut events);
    Ok((next_state, events))
}

/// Scores a finished hand, then either ends the match or deals the next
/// hand with the dealer rotated counter-clockwise.
fn score_hand(next_state: &mut State, events: &mut Vec<Event>) {
    let playing = match &next_state.phase {
        Phase::Playing(p) => p.clone(),
        _ => unreachable!("score_hand only from playing phase"),
    };
    let rules = next_state.rules.clone();
    let declarer_team = playing.declarer.team();
    let defender_team = declarer_team.other();

    // Discards count as one trick (points + trick value) for the
    // declarer's team, or for the last trick's winner in that variant.
    let discard_value = rules.trick_points
        + playing
            .discards
            .iter()
            .map(|c| rules.card_points(c.rank))
            .sum::<u32>();
    let mut points = playing.points_taken;
    let discard_recipient = if rules.discards_to_declarer {
        declarer_team
    } else {
        playing.last_trick_winner.expect("a hand has tricks").team()
    };
    points[discard_recipient.index()] += discard_value;

    let declarer_points = points[declarer_team.index()];
    let defender_points = points[defender_team.index()];
    let shelem = playing.tricks_won[declarer_team.index()] == rules.cards_per_player;

    let mut score_delta = [0i32; 2];
    score_delta[declarer_team.index()] = if shelem {
        rules.shelem_points as i32
    } else if declarer_points >= playing.bid {
        match rules.make_bid_scoring {
            MakeBidScoring::PointsTaken => declarer_points as i32,
            MakeBidScoring::BidAmount => playing.bid as i32,
        }
    } else {
        -(playing.bid as i32 * rules.fail_penalty_multiplier as i32)
    };
    score_delta[defender_team.index()] = defender_points as i32;
    for team in [Team::A, Team::B] {
        next_state.scores[team.index()] += score_delta[team.index()];
    }
    events.push(Event::HandScored {
        declarer: playing.declarer,
        bid: playing.bid,
        declarer_points,
        defender_points,
        score_delta,
        scores: next_state.scores,
        shelem,
    });

    // Match end: a team at/above target and strictly ahead. Both teams
    // crossing in one hand is possible (defenders score too); the higher
    // score wins, an exact tie plays another hand.
    let target = rules.match_target_points as i32;
    let [a, b] = next_state.scores;
    if a.max(b) >= target && a != b {
        let winner = if a > b { Team::A } else { Team::B };
        next_state.phase = Phase::MatchEnd { winner };
        events.push(Event::MatchWon {
            team: winner,
            scores: next_state.scores,
        });
        return;
    }

    next_state.hand += 1;
    next_state.deal_attempt = 0;
    next_state.dealer = next_state.dealer.next_for(next_state.rules.player_count);
    next_state.phase = start_hand(
        &next_state.rules,
        &next_state.match_seed,
        next_state.hand,
        0,
        next_state.dealer,
    );
    events.push(Event::HandStarted {
        hand: next_state.hand,
        dealer: next_state.dealer,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started() -> State {
        new_match(ShelemRuleSet::default(), [42u8; 32]).unwrap().0
    }

    fn turn(state: &State) -> Seat {
        match state.phase() {
            Phase::Bidding(b) => b.turn,
            Phase::Playing(p) => p.turn,
            other => panic!("no turn in {other:?}"),
        }
    }

    /// First bidder bids 100, the other three pass: declarer must discard.
    fn discarding() -> State {
        let mut state = started();
        let first = turn(&state);
        state = apply(
            &state,
            Action::Bid {
                seat: first,
                amount: 100,
            },
        )
        .unwrap();
        for _ in 0..3 {
            let seat = turn(&state);
            state = apply(&state, Action::Pass { seat }).unwrap();
        }
        assert!(matches!(state.phase(), Phase::Discard(_)));
        state
    }

    /// Declarer discards their first 4 cards and must lead.
    fn playing() -> State {
        let state = discarding();
        let (declarer, cards) = match state.phase() {
            Phase::Discard(d) => (d.declarer, d.hands[d.declarer.index()][..4].to_vec()),
            _ => unreachable!(),
        };
        apply(
            &state,
            Action::Discard {
                seat: declarer,
                cards,
            },
        )
        .unwrap()
    }

    #[test]
    fn new_match_deals_twelve_each_plus_widow() {
        let (state, events) = new_match(ShelemRuleSet::default(), [42u8; 32]).unwrap();
        assert_eq!(state.hand(), 1);
        assert_eq!(state.scores(), [0, 0]);
        match state.phase() {
            Phase::Bidding(b) => {
                for hand in &b.hands {
                    assert_eq!(hand.len(), 12);
                }
                assert_eq!(b.widow.len(), 4);
                assert_eq!(b.turn, state.dealer().next_ccw());
                assert_eq!(b.current_bid, None);
                assert_eq!(b.passed, [false; 4]);
            }
            other => panic!("expected bidding, got {other:?}"),
        }
        assert!(matches!(events[0], Event::HandStarted { hand: 1, .. }));
        // Deterministic: same seed, same dealer and deal.
        let (again, _) = new_match(ShelemRuleSet::default(), [42u8; 32]).unwrap();
        assert_eq!(state, again);
    }

    #[test]
    fn invalid_rules_rejected_at_match_start() {
        let rules = ShelemRuleSet {
            min_bid: 200,
            ..ShelemRuleSet::default()
        };
        assert!(new_match(rules, [1u8; 32]).is_err());
    }

    #[test]
    fn illegal_bids_rejected() {
        let state = started();
        let seat = turn(&state);
        // Below minimum.
        assert_eq!(
            apply(&state, Action::Bid { seat, amount: 95 }).unwrap_err(),
            RuleError::BidTooLow {
                minimum: 100,
                got: 95
            }
        );
        // Off the 5-point step.
        assert_eq!(
            apply(&state, Action::Bid { seat, amount: 102 }).unwrap_err(),
            RuleError::InvalidBidStep { step: 5, got: 102 }
        );
        // Above the hand total.
        assert_eq!(
            apply(&state, Action::Bid { seat, amount: 170 }).unwrap_err(),
            RuleError::BidTooHigh {
                maximum: 165,
                got: 170
            }
        );
        // Out of turn.
        let other = seat.next_ccw();
        assert_eq!(
            apply(
                &state,
                Action::Bid {
                    seat: other,
                    amount: 100
                }
            )
            .unwrap_err(),
            RuleError::NotYourTurn {
                expected: seat,
                got: other
            }
        );
        assert_eq!(
            apply(&state, Action::Pass { seat: other }).unwrap_err(),
            RuleError::NotYourTurn {
                expected: seat,
                got: other
            }
        );
        // Not higher than the current bid.
        let state = apply(&state, Action::Bid { seat, amount: 110 }).unwrap();
        let next = turn(&state);
        assert_eq!(
            apply(
                &state,
                Action::Bid {
                    seat: next,
                    amount: 110
                }
            )
            .unwrap_err(),
            RuleError::BidNotHigher {
                current: 110,
                got: 110
            }
        );
        assert_eq!(
            apply(
                &state,
                Action::Bid {
                    seat: next,
                    amount: 105
                }
            )
            .unwrap_err(),
            RuleError::BidNotHigher {
                current: 110,
                got: 105
            }
        );
    }

    #[test]
    fn pass_is_final() {
        let mut state = started();
        let passer = turn(&state);
        state = apply(&state, Action::Pass { seat: passer }).unwrap();
        // Bid after پاس: rejected even though it is not their turn either.
        assert_eq!(
            apply(
                &state,
                Action::Bid {
                    seat: passer,
                    amount: 100
                }
            )
            .unwrap_err(),
            RuleError::AlreadyPassed { seat: passer }
        );
        assert_eq!(
            apply(&state, Action::Pass { seat: passer }).unwrap_err(),
            RuleError::AlreadyPassed { seat: passer }
        );
    }

    #[test]
    fn bidding_skips_passed_players_and_ends_at_three_passes() {
        let mut state = started();
        let first = turn(&state);
        state = apply(
            &state,
            Action::Bid {
                seat: first,
                amount: 100,
            },
        )
        .unwrap();
        let second = turn(&state);
        state = apply(
            &state,
            Action::Bid {
                seat: second,
                amount: 105,
            },
        )
        .unwrap();
        // first raises again after second: turn came back around.
        state = apply(&state, Action::Pass { seat: turn(&state) }).unwrap();
        state = apply(&state, Action::Pass { seat: turn(&state) }).unwrap();
        assert_eq!(turn(&state), first, "passed players are skipped");
        let (state, events) = apply_with_events(&state, Action::Pass { seat: first }).unwrap();
        match state.phase() {
            Phase::Discard(d) => {
                assert_eq!(d.declarer, second);
                assert_eq!(d.bid, 105);
                assert_eq!(d.hands[second.index()].len(), 16);
                for seat in Seat::ALL {
                    if seat != second {
                        assert_eq!(d.hands[seat.index()].len(), 12);
                    }
                }
            }
            other => panic!("expected discard, got {other:?}"),
        }
        assert!(events.iter().any(|e| matches!(
            e,
            Event::BiddingWon { seat, amount: 105 } if *seat == second
        )));
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::WidowTaken { seat } if *seat == second)));
    }

    #[test]
    fn all_pass_redeals_with_next_dealer() {
        let mut state = started();
        let dealer = state.dealer();
        let mut events = Vec::new();
        for _ in 0..4 {
            let seat = turn(&state);
            let (next, ev) = apply_with_events(&state, Action::Pass { seat }).unwrap();
            state = next;
            events = ev;
        }
        assert_eq!(state.hand(), 1, "redeal keeps the hand number");
        assert_eq!(state.dealer(), dealer.next_ccw());
        assert_eq!(state.scores(), [0, 0]);
        match state.phase() {
            Phase::Bidding(b) => {
                assert_eq!(b.turn, state.dealer().next_ccw());
                assert_eq!(b.current_bid, None);
                assert_eq!(b.passed, [false; 4]);
                assert!(b.history.is_empty());
            }
            other => panic!("expected bidding after redeal, got {other:?}"),
        }
        assert!(events.iter().any(|e| matches!(
            e,
            Event::HandRedealt { hand: 1, dealer: d } if *d == dealer.next_ccw()
        )));
    }

    #[test]
    fn forced_min_bid_variant() {
        let rules = ShelemRuleSet {
            all_pass: AllPassRule::ForcedMinBid,
            ..ShelemRuleSet::default()
        };
        let mut state = new_match(rules, [42u8; 32]).unwrap().0;
        for _ in 0..3 {
            let seat = turn(&state);
            state = apply(&state, Action::Pass { seat }).unwrap();
        }
        let last = turn(&state);
        assert_eq!(
            apply(&state, Action::Pass { seat: last }).unwrap_err(),
            RuleError::MustBid { seat: last }
        );
        // The forced bid ends bidding immediately: last player is declarer.
        let state = apply(
            &state,
            Action::Bid {
                seat: last,
                amount: 100,
            },
        )
        .unwrap();
        match state.phase() {
            Phase::Discard(d) => {
                assert_eq!(d.declarer, last);
                assert_eq!(d.bid, 100);
            }
            other => panic!("expected discard, got {other:?}"),
        }
    }

    #[test]
    fn illegal_discards_rejected() {
        let state = discarding();
        let (declarer, hand) = match state.phase() {
            Phase::Discard(d) => (d.declarer, d.hands[d.declarer.index()].clone()),
            _ => unreachable!(),
        };
        // Wrong count.
        assert_eq!(
            apply(
                &state,
                Action::Discard {
                    seat: declarer,
                    cards: hand[..3].to_vec()
                }
            )
            .unwrap_err(),
            RuleError::WrongDiscardCount {
                expected: 4,
                got: 3
            }
        );
        assert_eq!(
            apply(
                &state,
                Action::Discard {
                    seat: declarer,
                    cards: hand[..5].to_vec()
                }
            )
            .unwrap_err(),
            RuleError::WrongDiscardCount {
                expected: 4,
                got: 5
            }
        );
        // Duplicate card.
        let mut dup = hand[..3].to_vec();
        dup.push(hand[0]);
        assert_eq!(
            apply(
                &state,
                Action::Discard {
                    seat: declarer,
                    cards: dup
                }
            )
            .unwrap_err(),
            RuleError::DuplicateCard { card: hand[0] }
        );
        // Card not held (someone else's card).
        let foreign = match state.phase() {
            Phase::Discard(d) => d.hands[declarer.next_ccw().index()][0],
            _ => unreachable!(),
        };
        let mut cards = hand[..3].to_vec();
        cards.push(foreign);
        assert_eq!(
            apply(
                &state,
                Action::Discard {
                    seat: declarer,
                    cards
                }
            )
            .unwrap_err(),
            RuleError::CardNotInHand {
                seat: declarer,
                card: foreign
            }
        );
        // Only the declarer discards.
        let other = declarer.next_ccw();
        assert_eq!(
            apply(
                &state,
                Action::Discard {
                    seat: other,
                    cards: hand[..4].to_vec()
                }
            )
            .unwrap_err(),
            RuleError::NotYourTurn {
                expected: declarer,
                got: other
            }
        );
    }

    #[test]
    fn wrong_phase_actions_rejected() {
        let state = started();
        let seat = turn(&state);
        assert_eq!(
            apply(
                &state,
                Action::PlayCard {
                    seat,
                    card: Card::new(Suit::Spades, Rank::Ace)
                }
            )
            .unwrap_err(),
            RuleError::WrongPhase
        );
        assert_eq!(
            apply(
                &state,
                Action::Discard {
                    seat,
                    cards: Vec::new()
                }
            )
            .unwrap_err(),
            RuleError::WrongPhase
        );
        let state = playing();
        let seat = turn(&state);
        assert_eq!(
            apply(&state, Action::Bid { seat, amount: 100 }).unwrap_err(),
            RuleError::WrongPhase
        );
        assert_eq!(
            apply(&state, Action::Pass { seat }).unwrap_err(),
            RuleError::WrongPhase
        );
    }

    #[test]
    fn discard_then_declarer_leads_and_first_lead_sets_trump() {
        let state = playing();
        let (declarer, lead_card) = match state.phase() {
            Phase::Playing(p) => {
                assert_eq!(p.trump, None);
                assert_eq!(p.turn, p.declarer);
                assert_eq!(p.leader, p.declarer);
                assert_eq!(p.discards.len(), 4);
                for hand in &p.hands {
                    assert_eq!(hand.len(), 12);
                }
                (p.declarer, p.hands[p.declarer.index()][0])
            }
            other => panic!("expected playing, got {other:?}"),
        };
        let (state, events) = apply_with_events(
            &state,
            Action::PlayCard {
                seat: declarer,
                card: lead_card,
            },
        )
        .unwrap();
        match state.phase() {
            Phase::Playing(p) => {
                assert_eq!(p.trump, Some(lead_card.suit));
                assert_eq!(p.turn, declarer.next_ccw());
            }
            other => panic!("expected playing, got {other:?}"),
        }
        assert!(events.iter().any(|e| matches!(
            e,
            Event::TrumpSet { seat, suit } if *seat == declarer && *suit == lead_card.suit
        )));
    }

    #[test]
    fn play_card_wrong_turn_and_not_in_hand() {
        let state = playing();
        let declarer = turn(&state);
        let other = declarer.next_ccw();
        let foreign = match state.phase() {
            Phase::Playing(p) => p.hands[other.index()][0],
            _ => unreachable!(),
        };
        assert_eq!(
            apply(
                &state,
                Action::PlayCard {
                    seat: other,
                    card: foreign
                }
            )
            .unwrap_err(),
            RuleError::NotYourTurn {
                expected: declarer,
                got: other
            }
        );
        assert_eq!(
            apply(
                &state,
                Action::PlayCard {
                    seat: declarer,
                    card: foreign
                }
            )
            .unwrap_err(),
            RuleError::CardNotInHand {
                seat: declarer,
                card: foreign
            }
        );
    }
}

#[cfg(test)]
mod scoring_tests {
    use super::*;

    fn card(suit: Suit, rank: Rank) -> Card {
        Card::new(suit, rank)
    }

    /// One trick left, declarer seat 0 (team A) leads, trump hearts.
    /// Discards are four low clubs (worth the 5-point trick value only).
    /// Default hands: spades 7/9/J/8 by seat, so seat 2 (یار) wins the
    /// last trick for team A with no point cards in it.
    fn final_trick_state(
        rules: ShelemRuleSet,
        scores: [i32; 2],
        bid: u32,
        tricks_won: [u8; 2],
        points_taken: [u32; 2],
        hands: [Vec<Card>; 4],
    ) -> State {
        State {
            rules,
            match_seed: [0u8; 32],
            hand: 1,
            deal_attempt: 0,
            dealer: Seat(1),
            scores,
            phase: Phase::Playing(Box::new(PlayingState {
                hands,
                discards: vec![
                    card(Suit::Clubs, Rank::Two),
                    card(Suit::Clubs, Rank::Three),
                    card(Suit::Clubs, Rank::Four),
                    card(Suit::Clubs, Rank::Six),
                ],
                declarer: Seat(0),
                bid,
                trump: Some(Suit::Hearts),
                leader: Seat(0),
                turn: Seat(0),
                current_trick: Vec::new(),
                completed_tricks: Vec::new(),
                tricks_won,
                points_taken,
                last_trick_winner: None,
            })),
        }
    }

    fn a_wins_last_trick() -> [Vec<Card>; 4] {
        [
            vec![card(Suit::Spades, Rank::Seven)],
            vec![card(Suit::Spades, Rank::Nine)],
            vec![card(Suit::Spades, Rank::Jack)],
            vec![card(Suit::Spades, Rank::Eight)],
        ]
    }

    fn b_wins_last_trick() -> [Vec<Card>; 4] {
        [
            vec![card(Suit::Spades, Rank::Seven)],
            vec![card(Suit::Spades, Rank::Nine)],
            vec![card(Suit::Spades, Rank::Eight)],
            vec![card(Suit::Spades, Rank::Jack)],
        ]
    }

    /// Plays the single remaining trick in turn order (0, 3, 2, 1).
    fn play_out(mut state: State) -> (State, Vec<Event>) {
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

    /// (declarer_points, defender_points, score_delta, shelem)
    fn hand_scored(events: &[Event]) -> (u32, u32, [i32; 2], bool) {
        events
            .iter()
            .find_map(|e| match e {
                Event::HandScored {
                    declarer_points,
                    defender_points,
                    score_delta,
                    shelem,
                    ..
                } => Some((*declarer_points, *defender_points, *score_delta, *shelem)),
                _ => None,
            })
            .expect("hand scored event")
    }

    #[test]
    fn make_bid_scores_points_taken_defenders_score_theirs() {
        // A: 100 + last trick 5 + discards 5 = 110 >= bid 100. B: 55.
        let state = final_trick_state(
            ShelemRuleSet::default(),
            [0, 0],
            100,
            [6, 5],
            [100, 55],
            a_wins_last_trick(),
        );
        let (state, events) = play_out(state);
        assert_eq!(hand_scored(&events), (110, 55, [110, 55], false));
        assert_eq!(state.scores(), [110, 55]);
        assert_eq!(state.hand(), 2);
        assert_eq!(state.dealer(), Seat(0), "dealer rotates counter-clockwise");
        assert!(matches!(state.phase(), Phase::Bidding(_)));
    }

    #[test]
    fn fail_bid_loses_bid_and_scores_can_go_negative() {
        // A: 80 + 5 + 5 = 90 < bid 100. B: 75.
        let state = final_trick_state(
            ShelemRuleSet::default(),
            [50, 0],
            100,
            [6, 5],
            [80, 75],
            a_wins_last_trick(),
        );
        let (state, events) = play_out(state);
        assert_eq!(hand_scored(&events), (90, 75, [-100, 75], false));
        assert_eq!(state.scores(), [-50, 75]);
    }

    #[test]
    fn exactly_the_bid_makes_it_and_five_short_fails() {
        // Owner report 2026-12-16: «امتیاز رو گرفتیم ولی گفت اعلام رو
        // نیاوردیم». The bar is reaching the bid itself, not beating
        // the defenders: exactly the bid makes it, anything under
        // fails even when the declarer team took more points.
        // Exactly: A 105 + last trick 5 + discards 5 = 115 = bid.
        let state = final_trick_state(
            ShelemRuleSet::default(),
            [0, 0],
            115,
            [6, 5],
            [105, 50],
            a_wins_last_trick(),
        );
        let (_state, events) = play_out(state);
        assert_eq!(hand_scored(&events), (115, 50, [115, 50], false));

        // Five short but ahead of the defenders: A 100 + 5 + 5 = 110
        // against bid 115, defenders only 55 — still a failed bid.
        let state = final_trick_state(
            ShelemRuleSet::default(),
            [0, 0],
            115,
            [6, 5],
            [100, 55],
            a_wins_last_trick(),
        );
        let (_state, events) = play_out(state);
        assert_eq!(hand_scored(&events), (110, 55, [-115, 55], false));
        // Whole hand still sums to 165 either way.
        let (declarer_points, defender_points, _, _) = hand_scored(&events);
        assert_eq!(declarer_points + defender_points, 165);
    }

    #[test]
    fn shelem_scores_330_regardless_of_bid() {
        // A took 11 tricks and wins the last with آس/۱۰/۵ of spades in it:
        // points 130 + trick 30 + discards 5 = 165, bid was 165.
        let hands = [
            vec![card(Suit::Spades, Rank::Ace)],
            vec![card(Suit::Spades, Rank::King)],
            vec![card(Suit::Spades, Rank::Five)],
            vec![card(Suit::Spades, Rank::Ten)],
        ];
        let state = final_trick_state(
            ShelemRuleSet::default(),
            [0, 0],
            165,
            [11, 0],
            [130, 0],
            hands,
        );
        let (state, events) = play_out(state);
        assert_eq!(hand_scored(&events), (165, 0, [330, 0], true));
        assert_eq!(state.scores(), [330, 0]);
    }

    #[test]
    fn defenders_taking_all_tricks_is_not_shelem() {
        // B took 11 tricks and the last one; A only gets discard points.
        let state = final_trick_state(
            ShelemRuleSet::default(),
            [0, 0],
            100,
            [0, 11],
            [0, 155],
            b_wins_last_trick(),
        );
        let (state, events) = play_out(state);
        assert_eq!(hand_scored(&events), (5, 160, [-100, 160], false));
        assert_eq!(state.scores(), [-100, 160]);
    }

    #[test]
    fn trick_points_accumulate_from_point_cards() {
        let hands = [
            vec![card(Suit::Spades, Rank::Ace)],
            vec![card(Suit::Spades, Rank::King)],
            vec![card(Suit::Spades, Rank::Five)],
            vec![card(Suit::Spades, Rank::Ten)],
        ];
        let state = final_trick_state(ShelemRuleSet::default(), [0, 0], 100, [5, 6], [0, 0], hands);
        let (_state, events) = play_out(state);
        // Trick: 5 (trick) + 10 (ace) + 10 (ten) + 5 (five) = 30 to A,
        // plus 5 discard points at hand end.
        assert!(events.iter().any(|e| matches!(
            e,
            Event::TrickWon {
                points_taken: [30, 0],
                ..
            }
        )));
        assert_eq!(hand_scored(&events).0, 35);
    }

    #[test]
    fn match_ends_at_target() {
        let state = final_trick_state(
            ShelemRuleSet::default(),
            [1100, 900],
            100,
            [6, 5],
            [100, 55],
            a_wins_last_trick(),
        );
        let (state, events) = play_out(state);
        assert_eq!(state.scores(), [1210, 955]);
        assert_eq!(state.winner(), Some(Team::A));
        assert!(events.iter().any(|e| matches!(e, Event::MatchWon { .. })));
        // No further actions accepted.
        assert_eq!(
            apply(&state, Action::Pass { seat: Seat(0) }).unwrap_err(),
            RuleError::WrongPhase
        );
    }

    #[test]
    fn both_crossing_target_higher_score_wins() {
        let state = final_trick_state(
            ShelemRuleSet::default(),
            [1150, 1160],
            100,
            [6, 5],
            [100, 55],
            a_wins_last_trick(),
        );
        let (state, _events) = play_out(state);
        assert_eq!(state.scores(), [1260, 1215]);
        assert_eq!(state.winner(), Some(Team::A));
    }

    #[test]
    fn defenders_crossing_target_win_the_match() {
        let state = final_trick_state(
            ShelemRuleSet::default(),
            [0, 1150],
            100,
            [6, 5],
            [80, 75],
            a_wins_last_trick(),
        );
        let (state, _events) = play_out(state);
        assert_eq!(state.scores(), [-100, 1225]);
        assert_eq!(state.winner(), Some(Team::B));
    }

    #[test]
    fn tie_at_target_plays_another_hand() {
        let state = final_trick_state(
            ShelemRuleSet::default(),
            [1055, 1110],
            100,
            [6, 5],
            [100, 55],
            a_wins_last_trick(),
        );
        let (state, _events) = play_out(state);
        assert_eq!(state.scores(), [1165, 1165]);
        assert_eq!(state.winner(), None);
        assert_eq!(state.hand(), 2);
        assert!(matches!(state.phase(), Phase::Bidding(_)));
    }

    #[test]
    fn fail_penalty_multiplier_variant() {
        let rules = ShelemRuleSet {
            fail_penalty_multiplier: 2,
            ..ShelemRuleSet::default()
        };
        let state = final_trick_state(rules, [0, 0], 100, [6, 5], [80, 75], a_wins_last_trick());
        let (_state, events) = play_out(state);
        assert_eq!(hand_scored(&events), (90, 75, [-200, 75], false));
    }

    #[test]
    fn bid_amount_scoring_variant() {
        let rules = ShelemRuleSet {
            make_bid_scoring: MakeBidScoring::BidAmount,
            ..ShelemRuleSet::default()
        };
        let state = final_trick_state(rules, [0, 0], 100, [6, 5], [100, 55], a_wins_last_trick());
        let (_state, events) = play_out(state);
        // Took 110 but scores only the 100 bid.
        assert_eq!(hand_scored(&events), (110, 55, [100, 55], false));
    }

    #[test]
    fn discards_to_last_trick_winner_variant() {
        let rules = ShelemRuleSet {
            discards_to_declarer: false,
            ..ShelemRuleSet::default()
        };
        // B wins the last trick, so B also gets the discard trick:
        // A stays at 100 (makes the bid exactly), B: 50 + 5 + 5 = 60.
        let state = final_trick_state(rules, [0, 0], 100, [6, 5], [100, 50], b_wins_last_trick());
        let (_state, events) = play_out(state);
        assert_eq!(hand_scored(&events), (100, 60, [100, 60], false));
    }

    #[test]
    fn must_follow_suit_enforced() {
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[0] = vec![card(Suit::Hearts, Rank::King)];
        hands[3] = vec![card(Suit::Hearts, Rank::Two), card(Suit::Spades, Rank::Ace)];
        hands[2] = vec![card(Suit::Hearts, Rank::Three)];
        hands[1] = vec![card(Suit::Hearts, Rank::Four)];
        let state = State {
            rules: ShelemRuleSet::default(),
            match_seed: [0u8; 32],
            hand: 1,
            deal_attempt: 0,
            dealer: Seat(1),
            scores: [0, 0],
            phase: Phase::Playing(Box::new(PlayingState {
                hands,
                discards: Vec::new(),
                declarer: Seat(0),
                bid: 100,
                trump: Some(Suit::Clubs),
                leader: Seat(0),
                turn: Seat(0),
                current_trick: Vec::new(),
                completed_tricks: Vec::new(),
                tricks_won: [0, 0],
                points_taken: [0, 0],
                last_trick_winner: None,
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

    /// Owner report 2026-12-17: cutting must win the trick and the
    /// cutter must lead the next one, in Shelem exactly as in Hokm.
    /// Trump is spades (already established), hearts led 3 -> 2 -> 1,
    /// seat 0 cuts last with the two of spades.
    #[test]
    fn cut_as_last_card_wins_trick_and_leads_next() {
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[0] = vec![card(Suit::Spades, Rank::Two), card(Suit::Clubs, Rank::Three)];
        hands[1] = vec![card(Suit::Hearts, Rank::Queen), card(Suit::Clubs, Rank::Four)];
        hands[2] = vec![card(Suit::Hearts, Rank::Two), card(Suit::Clubs, Rank::Five)];
        hands[3] = vec![card(Suit::Hearts, Rank::King), card(Suit::Clubs, Rank::Six)];
        let mut state = State {
            rules: ShelemRuleSet::default(),
            match_seed: [0u8; 32],
            hand: 1,
            deal_attempt: 0,
            dealer: Seat(1),
            scores: [0, 0],
            phase: Phase::Playing(Box::new(PlayingState {
                hands,
                discards: Vec::new(),
                declarer: Seat(3),
                bid: 100,
                trump: Some(Suit::Spades),
                leader: Seat(3),
                turn: Seat(3),
                current_trick: Vec::new(),
                completed_tricks: Vec::new(),
                tricks_won: [0, 0],
                points_taken: [0, 0],
                last_trick_winner: None,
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
                assert_eq!(p.last_trick_winner, Some(Seat(0)));
            }
            other => panic!("expected playing, got {other:?}"),
        }
    }

    /// Mirror case: seat 0 cuts, seat 3 overcuts with a higher trump
    /// and legitimately leads the next trick.
    #[test]
    fn overcut_after_cut_wins_trick_and_leads_next() {
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[0] = vec![card(Suit::Spades, Rank::Two), card(Suit::Clubs, Rank::Three)];
        hands[1] = vec![card(Suit::Hearts, Rank::Two), card(Suit::Clubs, Rank::Four)];
        hands[2] = vec![card(Suit::Hearts, Rank::King), card(Suit::Clubs, Rank::Five)];
        hands[3] = vec![card(Suit::Spades, Rank::Three), card(Suit::Clubs, Rank::Six)];
        let mut state = State {
            rules: ShelemRuleSet::default(),
            match_seed: [0u8; 32],
            hand: 1,
            deal_attempt: 0,
            dealer: Seat(1),
            scores: [0, 0],
            phase: Phase::Playing(Box::new(PlayingState {
                hands,
                discards: Vec::new(),
                declarer: Seat(2),
                bid: 100,
                trump: Some(Suit::Spades),
                leader: Seat(2),
                turn: Seat(2),
                current_trick: Vec::new(),
                completed_tricks: Vec::new(),
                tricks_won: [0, 0],
                points_taken: [0, 0],
                last_trick_winner: None,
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
                assert_eq!(p.last_trick_winner, Some(Seat(3)));
            }
            other => panic!("expected playing, got {other:?}"),
        }
    }
}
