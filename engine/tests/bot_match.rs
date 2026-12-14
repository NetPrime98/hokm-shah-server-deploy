//! Bot-vs-bot full-match simulation across seeds and rule variants.

use hokm_engine::bot::choose_action;
use hokm_engine::hokm::{apply_with_events, new_match, State};
use hokm_engine::projection::project;
use hokm_engine::ruleset::HokmRuleSet;
use hokm_engine::seat::Seat;

fn play_bot_match(seed: [u8; 32], rules: HokmRuleSet) -> State {
    let (mut state, _) = new_match(rules, seed).unwrap();
    for _ in 0..10_000 {
        if state.is_match_over() {
            return state;
        }
        let mut acted = false;
        for seat in Seat::ALL {
            if let Some(action) = choose_action(&project(&state, seat)) {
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
        let state = play_bot_match([n; 32], HokmRuleSet::default());
        let winner = state.winner().expect("match over");
        assert!(state.scores()[winner.index()] >= 7);
        assert!(state.scores()[winner.other().index()] < 7);
        assert!(state.round() >= 3, "at least 3 rounds to reach 7 points");
    }
}

#[test]
fn user_changed_rules_complete() {
    // Room with custom rules: quick match, preview 5, kot worth more.
    let rules = HokmRuleSet {
        match_target_points: 3,
        kot_points: 2,
        hakem_kot_points: 3,
        ..HokmRuleSet::default()
    };
    let state = play_bot_match([99u8; 32], rules);
    let winner = state.winner().unwrap();
    assert!(state.scores()[winner.index()] >= 3);
}

#[test]
fn thirteen_trick_round_variant_completes() {
    // tricks_to_win_round = 13 exercises the "cards exhausted" round end.
    let rules = HokmRuleSet {
        tricks_to_win_round: 13,
        match_target_points: 2,
        ..HokmRuleSet::default()
    };
    let state = play_bot_match([5u8; 32], rules);
    assert!(state.is_match_over());
}
