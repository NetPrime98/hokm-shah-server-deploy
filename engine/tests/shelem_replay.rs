//! Replay test: seed + action log reproduces the exact Shelem match,
//! checked against a golden file. Regenerate with
//! `UPDATE_GOLDEN=1 cargo test`.

use hokm_engine::bot::choose_shelem_action;
use hokm_engine::projection::project_shelem;
use hokm_engine::ruleset::ShelemRuleSet;
use hokm_engine::seat::Seat;
use hokm_engine::shelem::{apply, apply_with_events, new_match, Action, State};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, PartialEq, Debug)]
struct Golden {
    seed: [u8; 32],
    actions: Vec<Action>,
    final_scores: [i32; 2],
    winner: String,
    hands: u32,
}

fn play_recording(seed: [u8; 32]) -> (State, Vec<Action>) {
    let (mut state, _) = new_match(ShelemRuleSet::default(), seed).unwrap();
    let mut actions = Vec::new();
    while !state.is_match_over() {
        let mut acted = false;
        for seat in Seat::ALL {
            if let Some(action) = choose_shelem_action(&project_shelem(&state, seat)) {
                state = apply_with_events(&state, action.clone()).unwrap().0;
                actions.push(action);
                acted = true;
                break;
            }
        }
        assert!(acted);
    }
    (state, actions)
}

fn golden_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/replay_shelem.json")
}

#[test]
fn replay_from_seed_and_actions_reproduces_match() {
    let seed = [42u8; 32];
    let (final_state, actions) = play_recording(seed);

    // Replay: same seed, apply the recorded actions, identical end state.
    let (mut replayed, _) = new_match(ShelemRuleSet::default(), seed).unwrap();
    for action in &actions {
        replayed = apply(&replayed, action.clone()).unwrap();
    }
    assert_eq!(replayed, final_state, "replay must reproduce exact state");

    // Golden file: pins the exact action log and outcome for this seed, so
    // any engine change that alters dealing/bidding/play is caught. The
    // same file format will serve as shared server/Android test vectors.
    let golden = Golden {
        seed,
        actions,
        final_scores: final_state.scores(),
        winner: format!("{:?}", final_state.winner().unwrap()),
        hands: final_state.hand(),
    };
    let path = golden_path();
    if std::env::var("UPDATE_GOLDEN").is_ok() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(&golden).unwrap()).unwrap();
        return;
    }
    let recorded: Golden =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("golden file exists")).unwrap();
    assert_eq!(golden, recorded, "golden replay mismatch");
}
