//! A/B: search bot vs heuristic-only bot, seats swapped to cancel bias.
use hokm_engine::bot::{
    choose_action, choose_action_heuristic, choose_shelem_action, choose_shelem_action_heuristic,
};
use hokm_engine::hokm::{self, Phase as HPhase};
use hokm_engine::projection::{project, project_shelem};
use hokm_engine::ruleset::{HokmRuleSet, ShelemRuleSet};
use hokm_engine::seat::Seat;
use hokm_engine::shelem::{self, Phase as SPhase};
use std::time::Instant;

fn seed(n: u64) -> [u8; 32] {
    let mut s = [0u8; 32];
    s[..8].copy_from_slice(&n.to_le_bytes());
    s[8..16].copy_from_slice(&n.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes());
    s[16] = 0xA5;
    s
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let matches: u64 = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(60);
    // Hokm: search team A vs heuristic B, then swapped.
    let (mut sw, mut hw) = (0u64, 0u64);
    let t = Instant::now();
    for swap in [false, true] {
        for m in 0..matches {
            let (mut state, _) = hokm::new_match(
                HokmRuleSet::default(),
                seed(m + if swap { 100_000 } else { 0 }),
            )
            .unwrap();
            for _ in 0..100_000 {
                if state.is_match_over() {
                    break;
                }
                let mut acted = false;
                for seat in Seat::ALL {
                    let search = (seat.team().index() == 0) != swap;
                    let view = project(&state, seat);
                    let action = if search {
                        choose_action(&view)
                    } else {
                        choose_action_heuristic(&view)
                    };
                    if let Some(a) = action {
                        let (next, _) = hokm::apply_with_events(&state, a).unwrap();
                        state = next;
                        acted = true;
                        break;
                    }
                }
                if !acted {
                    break;
                }
            }
            if let HPhase::MatchEnd { winner } = state.phase() {
                if (winner.index() == 0) != swap {
                    sw += 1;
                } else {
                    hw += 1;
                }
            }
        }
    }
    println!(
        "HOKM search {sw} - heuristic {hw} ({} matches, {:?})",
        matches * 2,
        t.elapsed()
    );

    // Shelem: full matches, search vs heuristic swapped.
    let smatches = matches / 2;
    let (mut sw, mut hw) = (0u64, 0u64);
    let (mut spts, mut hpts) = (0i64, 0i64);
    let t = Instant::now();
    for swap in [false, true] {
        for m in 0..smatches {
            let (mut state, _) = shelem::new_match(
                ShelemRuleSet::default(),
                seed(m + if swap { 200_000 } else { 50_000 }),
            )
            .unwrap();
            for _ in 0..100_000 {
                if state.is_match_over() {
                    break;
                }
                let mut acted = false;
                for seat in Seat::ALL {
                    let search = (seat.team().index() == 0) != swap;
                    let view = project_shelem(&state, seat);
                    let action = if search {
                        choose_shelem_action(&view)
                    } else {
                        choose_shelem_action_heuristic(&view)
                    };
                    if let Some(a) = action {
                        let (next, _) = shelem::apply_with_events(&state, a).unwrap();
                        state = next;
                        acted = true;
                        break;
                    }
                }
                if !acted {
                    break;
                }
            }
            if let SPhase::MatchEnd { winner } = state.phase() {
                if (winner.index() == 0) != swap {
                    sw += 1;
                } else {
                    hw += 1;
                }
            }
            let scores = state.scores();
            let (s, h) = if swap {
                (scores[1], scores[0])
            } else {
                (scores[0], scores[1])
            };
            spts += s as i64;
            hpts += h as i64;
        }
    }
    println!(
        "SHELEM search {sw} - heuristic {hw} ({} matches, points {spts} vs {hpts}, {:?})",
        smatches * 2,
        t.elapsed()
    );
}
