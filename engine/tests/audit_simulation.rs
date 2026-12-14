//! Audit regression (2026-12-10): large bot-vs-bot simulations asserting
//! game-logic invariants for both games — no illegal bot actions, no
//! stuck states, card/point accounting, hakem/dealer rotation, and
//! match termination. The full 400/200-match statistics harness lives
//! in `examples/audit_sim.rs`; this keeps a fast slice in CI.

use hokm_engine::bot::{choose_action, choose_shelem_action};
use hokm_engine::hokm::{self, Event as HEvent, Phase as HPhase};
use hokm_engine::projection::{project, project_shelem};
use hokm_engine::ruleset::{AllPassRule, HokmRuleSet, ShelemRuleSet};
use hokm_engine::seat::Seat;
use hokm_engine::shelem::{self, Event as SEvent, Phase as SPhase};

fn seed(n: u64) -> [u8; 32] {
    let mut s = [0u8; 32];
    s[..8].copy_from_slice(&n.to_le_bytes());
    s[8..16].copy_from_slice(&n.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes());
    s[16] = 0xA5;
    s
}

#[test]
fn hokm_bot_matches_hold_invariants() {
    for (rules, matches) in [
        (HokmRuleSet::default(), 60),
        (
            HokmRuleSet {
                match_target_points: 15,
                ..Default::default()
            },
            20,
        ),
        (
            HokmRuleSet {
                hakem_preview_cards: 4,
                tricks_to_win_round: 10,
                kot_points: 3,
                hakem_kot_points: 5,
                match_target_points: 11,
                ..Default::default()
            },
            20,
        ),
    ] {
        for m in 0..matches {
            let (mut state, _) = hokm::new_match(rules.clone(), seed(m)).unwrap();
            let mut prev_hakem = state.hakem();
            for _ in 0..100_000 {
                if state.is_match_over() {
                    break;
                }
                if let HPhase::Playing(p) = state.phase() {
                    let total: usize = p.hands.iter().map(|h| h.len()).sum::<usize>()
                        + p.current_trick.len()
                        + p.completed_tricks.len() * 4;
                    assert_eq!(total, 52, "card accounting");
                    let mut expect = p.leader;
                    for _ in 0..p.current_trick.len() {
                        expect = expect.next_ccw();
                    }
                    assert_eq!(p.turn, expect, "turn order");
                }
                let mut acted = false;
                for seat in Seat::ALL {
                    if let Some(action) = choose_action(&project(&state, seat)) {
                        let (next, evs) = hokm::apply_with_events(&state, action)
                            .expect("bot action must be legal");
                        for e in &evs {
                            if let HEvent::RoundStarted { hakem, .. } = e {
                                assert!(
                                    *hakem == prev_hakem || *hakem == prev_hakem.next_ccw(),
                                    "hakem rotation"
                                );
                                prev_hakem = *hakem;
                            }
                        }
                        state = next;
                        acted = true;
                        break;
                    }
                }
                assert!(acted, "hokm stuck");
            }
            assert!(state.is_match_over());
            let winner = state.winner().unwrap();
            assert!(state.scores()[winner.index()] >= rules.match_target_points);
            assert!(state.scores()[winner.other().index()] < rules.match_target_points);
        }
    }
}

#[test]
fn shelem_bot_matches_hold_invariants() {
    for (rules, matches) in [
        (ShelemRuleSet::quick(), 40),
        (
            ShelemRuleSet {
                all_pass: AllPassRule::ForcedMinBid,
                ..ShelemRuleSet::quick()
            },
            15,
        ),
        (ShelemRuleSet::default(), 10),
    ] {
        for m in 0..matches {
            let (mut state, _) = shelem::new_match(rules.clone(), seed(10_000 + m)).unwrap();
            let mut prev_dealer = state.dealer();
            let mut seen_hand_start = false;
            for _ in 0..200_000 {
                if state.is_match_over() {
                    break;
                }
                if let SPhase::Playing(p) = state.phase() {
                    let total: usize = p.hands.iter().map(|h| h.len()).sum::<usize>()
                        + p.current_trick.len()
                        + p.completed_tricks.len() * 4
                        + p.discards.len();
                    assert_eq!(total, 52, "card accounting");
                }
                let mut acted = false;
                for seat in Seat::ALL {
                    if let Some(action) = choose_shelem_action(&project_shelem(&state, seat)) {
                        let (next, evs) = shelem::apply_with_events(&state, action)
                            .expect("bot action must be legal");
                        for e in &evs {
                            match e {
                                SEvent::HandRedealt { dealer, .. } => {
                                    assert_eq!(*dealer, prev_dealer.next_ccw());
                                    prev_dealer = *dealer;
                                }
                                SEvent::HandStarted { dealer, .. } => {
                                    if seen_hand_start {
                                        assert_eq!(*dealer, prev_dealer.next_ccw());
                                    }
                                    seen_hand_start = true;
                                    prev_dealer = *dealer;
                                }
                                SEvent::HandScored {
                                    declarer_points,
                                    defender_points,
                                    ..
                                } => {
                                    assert_eq!(
                                        declarer_points + defender_points,
                                        rules.total_points(),
                                        "points sum to hand total (165 default)"
                                    );
                                }
                                _ => {}
                            }
                        }
                        state = next;
                        acted = true;
                        break;
                    }
                }
                assert!(acted, "shelem stuck");
            }
            assert!(state.is_match_over());
            let winner = state.winner().unwrap();
            let scores = state.scores();
            assert!(scores[winner.index()] >= rules.match_target_points as i32);
            assert!(scores[winner.index()] > scores[winner.other().index()]);
        }
    }
}
