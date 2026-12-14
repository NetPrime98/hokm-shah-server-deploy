//! Bot-vs-bot full Shelem match simulation across seeds and rule variants.

use hokm_engine::bot::choose_shelem_action;
use hokm_engine::projection::project_shelem;
use hokm_engine::ruleset::{AllPassRule, ShelemRuleSet};
use hokm_engine::seat::Seat;
use hokm_engine::shelem::{apply_with_events, new_match, State};

fn play_bot_match(seed: [u8; 32], rules: ShelemRuleSet) -> State {
    let (mut state, _) = new_match(rules, seed).unwrap();
    for _ in 0..100_000 {
        if state.is_match_over() {
            return state;
        }
        let mut acted = false;
        for seat in Seat::ALL {
            if let Some(action) = choose_shelem_action(&project_shelem(&state, seat)) {
                state = apply_with_events(&state, action).unwrap().0;
                acted = true;
                break;
            }
        }
        assert!(acted, "some bot must have a move");
    }
    panic!("match did not finish");
}

#[test]
fn twenty_seeds_all_complete() {
    for n in 0..20u8 {
        let state = play_bot_match([n; 32], ShelemRuleSet::default());
        let winner = state.winner().expect("match over");
        let scores = state.scores();
        assert!(scores[winner.index()] >= 1165);
        assert!(scores[winner.index()] > scores[winner.other().index()]);
        // Even four شلم (330) hands are needed to pass 1165.
        assert!(state.hand() >= 4);
    }
}

#[test]
fn quick_game_with_lower_min_bid_completes() {
    // User-changed room rules: quick 615 target, اعلام from 85.
    let rules = ShelemRuleSet {
        min_bid: 85,
        ..ShelemRuleSet::quick()
    };
    for n in 0..5u8 {
        let state = play_bot_match([100 + n; 32], rules.clone());
        let winner = state.winner().expect("match over");
        assert!(state.scores()[winner.index()] >= 615);
    }
}

#[test]
fn forced_bid_variant_completes() {
    let rules = ShelemRuleSet {
        all_pass: AllPassRule::ForcedMinBid,
        ..ShelemRuleSet::quick()
    };
    let state = play_bot_match([7u8; 32], rules);
    assert!(state.is_match_over());
}
