//! Property tests for Shelem: invariants that must hold for every seed
//! and every step — card accounting (incl. زمین/طاق and discards),
//! projection secrecy, point totals, and RuleSet-consistent scoring.

use hokm_engine::bot::choose_shelem_action;
use hokm_engine::projection::project_shelem;
use hokm_engine::ruleset::{AllPassRule, MakeBidScoring, ShelemRuleSet};
use hokm_engine::seat::Seat;
use hokm_engine::shelem::{apply, apply_with_events, new_match, Action, Event, Phase, State};
use hokm_engine::Card;
use proptest::prelude::*;
use std::collections::HashSet;

/// All cards that exist in the state right now (server-side view).
fn all_cards(state: &State) -> Vec<Card> {
    match state.phase() {
        Phase::Bidding(b) => {
            let mut cards: Vec<Card> = b.hands.iter().flatten().copied().collect();
            cards.extend(b.widow.iter().copied());
            cards
        }
        Phase::Discard(d) => d.hands.iter().flatten().copied().collect(),
        Phase::Playing(p) => {
            let mut cards: Vec<Card> = p.hands.iter().flatten().copied().collect();
            cards.extend(p.discards.iter().copied());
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
    // Cards that must not appear in a given seat's view.
    let hidden_for = |seat: Seat| -> Vec<Card> {
        match state.phase() {
            Phase::Bidding(b) => {
                // Other hands and the whole widow.
                let mut hidden = b.widow.clone();
                for other in Seat::ALL {
                    if other != seat {
                        hidden.extend(b.hands[other.index()].iter().copied());
                    }
                }
                hidden
            }
            Phase::Discard(d) => Seat::ALL
                .iter()
                .filter(|&&other| other != seat)
                .flat_map(|other| d.hands[other.index()].iter().copied())
                .collect(),
            Phase::Playing(p) => {
                // Other hands and the discards (hidden from everyone).
                let mut hidden = p.discards.clone();
                for other in Seat::ALL {
                    if other != seat {
                        hidden.extend(p.hands[other.index()].iter().copied());
                    }
                }
                hidden
            }
            Phase::MatchEnd { .. } => Vec::new(),
        }
    };

    for seat in Seat::ALL {
        let view = project_shelem(state, seat);
        // Own hand must be exactly what the seat actually holds.
        match state.phase() {
            Phase::Bidding(b) => {
                assert_eq!(view.own_hand, b.hands[seat.index()]);
                assert_eq!(view.widow_count as usize, b.widow.len());
            }
            Phase::Discard(d) => assert_eq!(view.own_hand, d.hands[seat.index()]),
            Phase::Playing(p) => {
                assert_eq!(view.own_hand, p.hands[seat.index()]);
                assert_eq!(view.current_trick, p.current_trick);
            }
            Phase::MatchEnd { .. } => assert!(view.own_hand.is_empty()),
        }
        // No hidden card may be smuggled via hand or trick fields.
        let visible_trick_cards: Vec<Card> = view
            .current_trick
            .iter()
            .chain(view.last_trick.iter().flatten())
            .map(|pc| pc.card)
            .collect();
        for card in hidden_for(seat) {
            assert!(
                !view.own_hand.contains(&card),
                "seat {} view leaks hidden card {card:?}",
                seat.0
            );
            assert!(
                !visible_trick_cards.contains(&card),
                "seat {} view leaks hidden card {card:?} via trick",
                seat.0
            );
        }
        // The seed must never be serialized into a client view.
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("seed"), "view must not contain the seed");
    }
}

/// The same action attempted from a wrong seat must be rejected.
fn wrong_seat_action(action: &Action) -> Action {
    let wrong = action.seat().next_ccw();
    match action {
        Action::Bid { amount, .. } => Action::Bid {
            seat: wrong,
            amount: *amount,
        },
        Action::Pass { .. } => Action::Pass { seat: wrong },
        Action::Discard { cards, .. } => Action::Discard {
            seat: wrong,
            cards: cards.clone(),
        },
        Action::PlayCard { card, .. } => Action::PlayCard {
            seat: wrong,
            card: *card,
        },
    }
}

/// Plays a full bot match, asserting invariants at every step.
fn play_and_check(seed: [u8; 32], rules: ShelemRuleSet) -> State {
    let (mut state, _) = new_match(rules.clone(), seed).unwrap();
    for _ in 0..100_000 {
        assert_card_accounting(&state);
        assert_projections_hide_cards(&state);
        if state.is_match_over() {
            let winner = state.winner().unwrap();
            let scores = state.scores();
            assert!(scores[winner.index()] >= rules.match_target_points as i32);
            assert!(scores[winner.index()] > scores[winner.other().index()]);
            return state;
        }
        let mut moved = false;
        for seat in Seat::ALL {
            let view = project_shelem(&state, seat);
            if let Some(action) = choose_shelem_action(&view) {
                assert!(
                    apply(&state, wrong_seat_action(&action)).is_err(),
                    "wrong-seat action must be rejected"
                );
                let (next, events) = apply_with_events(&state, action).unwrap();
                for event in &events {
                    if let Event::HandScored {
                        declarer,
                        bid,
                        declarer_points,
                        defender_points,
                        score_delta,
                        shelem,
                        ..
                    } = event
                    {
                        // Every point in the hand is accounted for.
                        assert_eq!(
                            declarer_points + defender_points,
                            rules.total_points(),
                            "hand points must sum to the RuleSet total"
                        );
                        // Score deltas follow the RuleSet exactly.
                        let dt = declarer.team().index();
                        let expected_declarer = if *shelem {
                            rules.shelem_points as i32
                        } else if declarer_points >= bid {
                            match rules.make_bid_scoring {
                                MakeBidScoring::PointsTaken => *declarer_points as i32,
                                MakeBidScoring::BidAmount => *bid as i32,
                            }
                        } else {
                            -(*bid as i32 * rules.fail_penalty_multiplier as i32)
                        };
                        assert_eq!(score_delta[dt], expected_declarer);
                        assert_eq!(score_delta[1 - dt], *defender_points as i32);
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
    #![proptest_config(ProptestConfig::with_cases(12))]

    #[test]
    fn bot_matches_hold_invariants(seed in prop::array::uniform32(any::<u8>())) {
        play_and_check(seed, ShelemRuleSet::default());
    }

    #[test]
    fn custom_rules_hold_invariants(seed in prop::array::uniform32(any::<u8>())) {
        // User-changed room rules exercising every variant at once.
        let rules = ShelemRuleSet {
            min_bid: 85,
            all_pass: AllPassRule::ForcedMinBid,
            fail_penalty_multiplier: 2,
            make_bid_scoring: MakeBidScoring::BidAmount,
            discards_to_declarer: false,
            ..ShelemRuleSet::quick()
        };
        play_and_check(seed, rules);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn random_actions_never_panic_and_illegal_ones_rejected(
        seed in prop::array::uniform32(any::<u8>()),
        actions in prop::collection::vec((0u8..4, 0u8..4, 0u32..200, 0usize..52), 0..200),
    ) {
        let (mut state, _) = new_match(ShelemRuleSet::default(), seed).unwrap();
        let deck = hokm_engine::card::full_deck();
        for (seat_n, kind, amount, card_i) in actions {
            let seat = Seat(seat_n);
            let action = match kind {
                0 => Action::Bid { seat, amount },
                1 => Action::Pass { seat },
                2 => Action::Discard {
                    seat,
                    cards: (0..4).map(|k| deck[(card_i + k) % 52]).collect(),
                },
                _ => Action::PlayCard { seat, card: deck[card_i] },
            };
            // Whoever is actually to move: only they may act successfully.
            let expected_mover = match state.phase() {
                Phase::Bidding(b) => Some(b.turn),
                Phase::Discard(d) => Some(d.declarer),
                Phase::Playing(p) => Some(p.turn),
                Phase::MatchEnd { .. } => None,
            };
            if let Ok(next) = apply(&state, action) {
                assert_eq!(Some(seat), expected_mover,
                    "only the seat to move may act");
                state = next;
                assert_card_accounting(&state);
                assert_projections_hide_cards(&state);
            }
            if state.is_match_over() {
                break;
            }
        }
    }
}
