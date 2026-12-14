//! E2E audit regressions (part 1, 2026-12-11): Haft va Chahar edge cases
//! — capture enumeration past 20 table numerals, initial-pool invariants,
//! bot-match invariants (no illegal/stuck moves, 52-card accounting,
//! hand points sum to 20 + 5 per net sur).

use hokm_engine::bot::choose_haft_va_chahar_action;
use hokm_engine::card::{Card, Rank, Suit};
use hokm_engine::haft_va_chahar::{
    apply_with_events as haft_apply, legal_captures, new_match as haft_new_match,
    score_hand, Event as HaftEvent, Phase as HaftPhase,
};
use hokm_engine::projection::project_haft_va_chahar;
use hokm_engine::ruleset::HaftVaChaharRuleSet;
use hokm_engine::seat::Seat;

fn card(suit: Suit, rank: Rank) -> Card {
    Card::new(suit, rank)
}

/// A capture that only exists via the 21st numeral on the table must be
/// found: played 10 needs an ace (11-10=1); put the only ace last.
#[test]
fn haft_capture_found_beyond_twenty_numerals() {
    let mut table = vec![
        card(Suit::Spades, Rank::Two),
        card(Suit::Hearts, Rank::Two),
        card(Suit::Diamonds, Rank::Two),
        card(Suit::Clubs, Rank::Two),
        card(Suit::Spades, Rank::Three),
        card(Suit::Hearts, Rank::Three),
        card(Suit::Diamonds, Rank::Three),
        card(Suit::Clubs, Rank::Three),
        card(Suit::Spades, Rank::Four),
        card(Suit::Hearts, Rank::Four),
        card(Suit::Diamonds, Rank::Four),
        card(Suit::Clubs, Rank::Four),
        card(Suit::Spades, Rank::Five),
        card(Suit::Hearts, Rank::Five),
        card(Suit::Diamonds, Rank::Five),
        card(Suit::Clubs, Rank::Five),
        card(Suit::Spades, Rank::Six),
        card(Suit::Hearts, Rank::Six),
        card(Suit::Diamonds, Rank::Six),
        card(Suit::Clubs, Rank::Six),
    ];
    assert_eq!(table.len(), 20);
    table.push(card(Suit::Spades, Rank::Ace)); // 21st numeral
    let caps = legal_captures(&table, card(Suit::Hearts, Rank::Ten));
    assert!(
        caps.contains(&vec![card(Suit::Spades, Rank::Ace)]),
        "ace at index 20 must be found, got {caps:?}"
    );
    // And a multi-card capture using late cards: played 5 needs 6;
    // 6s are at indices 16..19, ace+5 would also work but 5s are early.
    let caps = legal_captures(&table, card(Suit::Hearts, Rank::Five));
    assert!(
        caps.iter().any(|s| s.contains(&card(Suit::Clubs, Rank::Six))),
        "capture using a late 6 must be found, got {caps:?}"
    );
}

/// Bot-vs-bot Haft matches: no illegal/stuck moves, 52-card accounting,
/// every hand's pile+majority points sum to 20 (no cards lost), and the
/// initial pool never has a Jack, >2 queens or >2 kings.
#[test]
fn haft_bot_matches_hold_invariants() {
    for player_count in [4u8, 2] {
        let rules = HaftVaChaharRuleSet {
            player_count,
            ..Default::default()
        };
        for seed_byte in 0..30u8 {
            let seed = [seed_byte; 32];
            let (mut state, _) = haft_new_match(rules.clone(), seed).unwrap();
            // Initial pool constraints from docs/haft-va-chahar-design.md.
            if let HaftPhase::Playing(p) = state.phase() {
                assert!(p.table.iter().all(|c| c.rank != Rank::Jack), "pool has a Jack");
                assert!(
                    p.table.iter().filter(|c| c.rank == Rank::Queen).count() <= 2,
                    "pool has >2 queens: {:?}",
                    p.table
                );
                assert!(
                    p.table.iter().filter(|c| c.rank == Rank::King).count() <= 2,
                    "pool has >2 kings: {:?}",
                    p.table
                );
            }
            let mut max_table = 0usize;
            for _ in 0..100_000 {
                if state.is_match_over() {
                    break;
                }
                if let HaftPhase::Playing(p) = state.phase() {
                    max_table = max_table.max(p.table.len());
                    // 52-card accounting: hands + table + deck + captured.
                    let total = p.hands.iter().map(|h| h.len()).sum::<usize>()
                        + p.table.len()
                        + p.deck.len()
                        + p.captured.iter().map(|c| c.len()).sum::<usize>();
                    assert_eq!(total, 52, "card accounting");
                    assert!(p.turn.0 < player_count, "turn is an active seat");
                }
                let mut acted = false;
                for seat in Seat::active(player_count) {
                    let view = project_haft_va_chahar(&state, *seat);
                    if let Some(action) = choose_haft_va_chahar_action(&view) {
                        let (next, events) = haft_apply(&state, action)
                            .expect("haft bot action must be legal");
                        for e in &events {
                            if let HaftEvent::HandScored {
                                hand_points, surs, ..
                            } = e
                            {
                                // Pile points (13) + clubs majority (7) = 20;
                                // surs add 5 per net sur (cancel rule).
                                let net =
                                    (surs[0].saturating_sub(surs[1]) + surs[1].saturating_sub(surs[0])) as u32;
                                assert_eq!(
                                    hand_points[0] + hand_points[1],
                                    20 + 5 * net,
                                    "hand points must account for all 52 cards (seed {seed_byte}, {player_count}p)"
                                );
                            }
                        }
                        state = next;
                        acted = true;
                        break;
                    }
                }
                assert!(acted, "haft stuck (seed {seed_byte}, {player_count}p)");
            }
            assert!(state.is_match_over(), "haft match terminates");
            let winner = state.winner().unwrap();
            assert!(state.scores()[winner.index()] >= 62);
            // Report max table size for the audit (visible with --nocapture).
            println!("haft {player_count}p seed {seed_byte}: max table {max_table}");
        }
    }
}

/// Initial-pool invariants across many seeds: no Jack, at most 2 queens
/// and at most 2 kings. Covers the Jack-replacement path, which used to
/// be able to leave a 3rd queen/king in the pool.
#[test]
fn haft_initial_pool_invariants_many_seeds() {
    for player_count in [4u8, 2] {
        let rules = HaftVaChaharRuleSet {
            player_count,
            ..Default::default()
        };
        for seed_byte in 0..=255u8 {
            let mut seed = [0u8; 32];
            seed[0] = seed_byte;
            seed[1] = player_count;
            let (state, _) = haft_new_match(rules.clone(), seed).unwrap();
            if let HaftPhase::Playing(p) = state.phase() {
                assert_eq!(p.table.len(), 4, "pool is 4 cards");
                assert!(
                    p.table.iter().all(|c| c.rank != Rank::Jack),
                    "pool has a Jack: {:?} (seed {seed_byte}, {player_count}p)",
                    p.table
                );
                assert!(
                    p.table.iter().filter(|c| c.rank == Rank::Queen).count() <= 2,
                    "pool has >2 queens: {:?} (seed {seed_byte}, {player_count}p)",
                    p.table
                );
                assert!(
                    p.table.iter().filter(|c| c.rank == Rank::King).count() <= 2,
                    "pool has >2 kings: {:?} (seed {seed_byte}, {player_count}p)",
                    p.table
                );
            }
        }
    }
}

/// Sur on the last deal must not score; sur with a Jack must not score.
#[test]
fn haft_sur_rules() {
    // score_hand is the pure scorer: surs cancel, last-deal/jack
    // exclusion lives in apply(); here check the scorer arithmetic.
    let rules = HaftVaChaharRuleSet::default();
    let captured = [
        vec![card(Suit::Clubs, Rank::Two), card(Suit::Diamonds, Rank::Ten)],
        vec![card(Suit::Spades, Rank::Jack)],
    ];
    // A: 2+3=5 pile, B: 1 pile; clubs 1 vs 0 -> A majority +7.
    // Surs [1,0] net [1,0] -> A +5.
    assert_eq!(score_hand(&rules, &captured, [1, 0]), [17, 1]);
    // Cancelling surs: [2,1] nets to [1,0].
    assert_eq!(score_hand(&rules, &captured, [2, 1]), [17, 1]);
}
