//! Property tests: invariants that must hold for every seed and every step.

use hokm_engine::bot::choose_action;
use hokm_engine::hokm::{apply, apply_with_events, new_match, Action, Event, Phase, State};
use hokm_engine::projection::project;
use hokm_engine::ruleset::HokmRuleSet;
use hokm_engine::seat::Seat;
use hokm_engine::{Card, RoundWinKind, Suit};
use proptest::prelude::*;
use std::collections::HashSet;

/// All cards that exist in the state right now (server-side view).
fn all_cards(state: &State) -> Vec<Card> {
    match state.phase() {
        Phase::TrumpSelection { preview, undealt } => {
            preview.iter().chain(undealt.iter()).copied().collect()
        }
        Phase::Playing(p) => {
            let mut cards: Vec<Card> = p.hands.iter().flatten().copied().collect();
            cards.extend(p.current_trick.iter().map(|pc| pc.card));
            cards.extend(p.completed_tricks.iter().flatten().map(|pc| pc.card));
            cards
        }
        Phase::MatchEnd { .. } => Vec::new(),
    }
}

fn assert_card_accounting(state: &State) {
    if state.is_match_over() {
        return;
    }
    let cards = all_cards(state);
    assert_eq!(cards.len(), 52, "all 52 cards accounted for");
    let unique: HashSet<_> = cards.iter().collect();
    assert_eq!(unique.len(), 52, "no duplicate cards");
}

fn assert_projections_hide_cards(state: &State) {
    for seat in Seat::ALL {
        let view = project(state, seat);
        // Own hand must be exactly what the seat actually holds.
        match state.phase() {
            Phase::TrumpSelection { preview, undealt } => {
                if seat == state.hakem() {
                    assert_eq!(&view.own_hand, preview);
                } else {
                    assert!(view.own_hand.is_empty());
                    for card in preview.iter().chain(undealt.iter()) {
                        assert!(!view.own_hand.contains(card));
                    }
                }
            }
            Phase::Playing(p) => {
                assert_eq!(view.own_hand, p.hands[seat.index()]);
                // No other player's card may appear in this view's hand or
                // be smuggled via trick fields (trick cards are public and
                // already played, so they are not in anyone's hand).
                for other in Seat::ALL {
                    if other != seat {
                        for card in &p.hands[other.index()] {
                            assert!(
                                !view.own_hand.contains(card),
                                "seat {} view leaks seat {}'s card",
                                seat.0,
                                other.0
                            );
                        }
                    }
                }
                assert_eq!(view.current_trick, p.current_trick);
            }
            Phase::MatchEnd { .. } => {
                assert!(view.own_hand.is_empty());
            }
        }
        // The seed must never be serialized into a client view.
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("seed"), "view must not contain the seed");
    }
}

/// Plays a full bot match, asserting invariants at every step and that
/// wrong-seat actions are always rejected.
fn play_and_check(seed: [u8; 32], rules: HokmRuleSet) -> State {
    let (mut state, _) = new_match(rules.clone(), seed).unwrap();
    for _ in 0..10_000 {
        assert_card_accounting(&state);
        assert_projections_hide_cards(&state);
        if state.is_match_over() {
            let winner = state.winner().unwrap();
            assert!(state.scores()[winner.index()] >= rules.match_target_points);
            assert!(state.scores()[winner.other().index()] < rules.match_target_points);
            return state;
        }
        // Find the seat to move via its projection, like a real client.
        let mut moved = false;
        for seat in Seat::ALL {
            let view = project(&state, seat);
            if let Some(action) = choose_action(&view) {
                // The same action from a wrong seat must be rejected.
                let wrong = seat.next_ccw();
                let wrong_action = match action {
                    Action::ChooseTrump { suit, .. } => Action::ChooseTrump { seat: wrong, suit },
                    Action::PlayCard { card, .. } => Action::PlayCard { seat: wrong, card },
                };
                assert!(
                    apply(&state, wrong_action).is_err(),
                    "wrong-seat action must be rejected"
                );
                // A trump choice with a nonsense extra action in play phase
                // is covered by unit tests; here verify event/score rules.
                let (next, events) = apply_with_events(&state, action).unwrap();
                for event in &events {
                    if let Event::RoundWon { kind, points, .. } = event {
                        let expected = match kind {
                            RoundWinKind::Normal => rules.normal_win_points,
                            RoundWinKind::Kot => rules.kot_points,
                            RoundWinKind::HakemKot => rules.hakem_kot_points,
                        };
                        assert_eq!(*points, expected, "points must match RuleSet");
                    }
                }
                state = next;
                moved = true;
                break;
            }
        }
        assert!(moved, "some seat must have a legal move");
    }
    panic!("match did not finish");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn bot_matches_hold_invariants(seed in prop::array::uniform32(any::<u8>())) {
        play_and_check(seed, HokmRuleSet::default());
    }

    #[test]
    fn custom_rules_hold_invariants(seed in prop::array::uniform32(any::<u8>())) {
        // User-changed room rules: shorter match, bigger kot, preview of 4.
        let rules = HokmRuleSet {
            hakem_preview_cards: 4,
            tricks_to_win_round: 7,
            normal_win_points: 1,
            kot_points: 3,
            hakem_kot_points: 5,
            match_target_points: 5,
            player_count: 4,
        };
        play_and_check(seed, rules);
    }

    #[test]
    fn random_actions_never_panic_and_illegal_ones_rejected(
        seed in prop::array::uniform32(any::<u8>()),
        actions in prop::collection::vec((0u8..4, 0u8..4, 0usize..52), 0..200),
    ) {
        let (mut state, _) = new_match(HokmRuleSet::default(), seed).unwrap();
        let deck = hokm_engine::card::full_deck();
        for (seat_n, suit_n, card_i) in actions {
            let seat = Seat(seat_n);
            let action = if suit_n == 0 {
                Action::ChooseTrump { seat, suit: Suit::ALL[card_i % 4] }
            } else {
                Action::PlayCard { seat, card: deck[card_i] }
            };
            // Whoever is actually to move: only they may act successfully.
            let expected_mover = match state.phase() {
                Phase::TrumpSelection { .. } => Some(state.hakem()),
                Phase::Playing(p) => Some(p.turn),
                Phase::MatchEnd { .. } => None,
            };
            match apply(&state, action) {
                Ok(next) => {
                    assert_eq!(Some(seat), expected_mover,
                        "only the seat to move may act");
                    state = next;
                    assert_card_accounting(&state);
                }
                Err(_) => {
                    // Rejection must not change anything (state untouched
                    // because apply is pure; verified by continuing play).
                }
            }
            if state.is_match_over() {
                break;
            }
        }
    }
}
