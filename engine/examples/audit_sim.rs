//! Audit simulation harness (not shipped): bot-vs-bot statistics +
//! invariant checks for Hokm and Shelem. Run:
//! cargo run --release -p hokm_engine --example audit_sim

use hokm_engine::bot::{
    casual_hokm_cards, casual_shelem_cards, choose_action, choose_shelem_action,
};
use hokm_engine::card::{Card, Rank, Suit};
use hokm_engine::hokm::{self, Action as HAction, Event as HEvent, Phase as HPhase};
use hokm_engine::projection::{project, project_shelem};
use hokm_engine::ruleset::{AllPassRule, HokmRuleSet, MakeBidScoring, ShelemRuleSet};
use hokm_engine::seat::Seat;
use hokm_engine::shelem::{self, Action as SAction, Event as SEvent, Phase as SPhase};
use hokm_engine::trick::{legal_cards, trick_winner, PlayedCard};

fn seed(n: u64) -> [u8; 32] {
    let mut s = [0u8; 32];
    s[..8].copy_from_slice(&n.to_le_bytes());
    s[8..16].copy_from_slice(&(n.wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes());
    s[16] = 0xA5;
    s
}

// tiny rng for difficulty simulation
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn pct(&mut self, p: u64) -> bool {
        self.next() % 100 < p
    }
    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[(self.next() as usize) % items.len()]
    }
}

#[derive(Default)]
struct HokmStats {
    matches: u64,
    rounds: u64,
    tricks: u64,
    kot: u64,
    hakem_kot: u64,
    hakem_team_round_wins: u64,
    first_hakem: [u64; 4],
    match_len_rounds: u64,
    // dumb-behavior counters
    trump_while_partner_winning: u64,
    overtake_partner: u64,
    trump_in_not_last: u64,
    lead_trump: u64,
    lead_ace_king_offsuit: u64,
    side_ace_wasted: u64,
    plays: u64,
}

fn hokm_bot_action(
    state: &hokm::State,
    seat: Seat,
    random_pct: u64,
    rng: &mut Rng,
) -> Option<HAction> {
    if random_pct > 0 && rng.pct(random_pct) {
        match state.phase() {
            HPhase::TrumpSelection { .. } => {
                if seat == state.hakem() {
                    return Some(HAction::ChooseTrump {
                        seat,
                        suit: rng.pick(&Suit::ALL),
                    });
                }
                return None;
            }
            HPhase::Playing(p) => {
                if p.turn != seat {
                    return None;
                }
                let view = project(state, seat);
                let casual = casual_hokm_cards(&view, p.trump);
                return Some(HAction::PlayCard {
                    seat,
                    card: rng.pick(&casual),
                });
            }
            HPhase::MatchEnd { .. } => return None,
        }
    }
    choose_action(&project(state, seat))
}

fn run_hokm(
    rules: HokmRuleSet,
    matches: u64,
    pct: [u64; 4],
    stats: Option<&mut HokmStats>,
) -> [u64; 2] {
    let mut wins = [0u64; 2];
    let mut dummy = HokmStats::default();
    let st = stats.unwrap_or(&mut dummy);
    for m in 0..matches {
        let mut rng = Rng(0x1234_5678 ^ m.wrapping_mul(2654435761));
        let (mut state, events) = hokm::new_match(rules.clone(), seed(m)).unwrap();
        for e in &events {
            if let HEvent::HakemSelected { seat } = e {
                st.first_hakem[seat.index()] += 1;
            }
        }
        let mut prev_hakem = state.hakem();
        let mut rounds_this = 0u64;
        for _step in 0..100_000 {
            if state.is_match_over() {
                break;
            }
            // invariants
            if let HPhase::Playing(p) = state.phase() {
                let total: usize = p.hands.iter().map(|h| h.len()).sum::<usize>()
                    + p.current_trick.len()
                    + p.completed_tricks.len() * 4;
                assert_eq!(total, 52, "hokm card accounting");
                assert_eq!(
                    p.tricks_won[0] as usize + p.tricks_won[1] as usize,
                    p.completed_tricks.len()
                );
                // turn order: turn is leader advanced by trick length CCW
                let mut expect = p.leader;
                for _ in 0..p.current_trick.len() {
                    expect = expect.next_ccw();
                }
                assert_eq!(p.turn, expect, "turn order");
            }
            let mut acted = false;
            for seat in Seat::ALL {
                let Some(action) = hokm_bot_action(&state, seat, pct[seat.index()], &mut rng)
                else {
                    continue;
                };
                // dumb-behavior metrics (heuristic seats only)
                if pct[seat.index()] == 0 {
                    if let (HAction::PlayCard { card, .. }, HPhase::Playing(p)) =
                        (action, state.phase())
                    {
                        st.plays += 1;
                        let legal = legal_cards(&p.hands[seat.index()], &p.current_trick);
                        if p.current_trick.is_empty() {
                            if card.suit == p.trump {
                                st.lead_trump += 1;
                            } else if matches!(card.rank, Rank::Ace | Rank::King) {
                                st.lead_ace_king_offsuit += 1;
                            }
                        } else {
                            let winner = trick_winner(&p.current_trick, p.trump).unwrap();
                            if winner == seat.partner() {
                                if card.suit == p.trump && legal.iter().any(|c| c.suit != p.trump) {
                                    st.trump_while_partner_winning += 1;
                                }
                                let mut trial = p.current_trick.clone();
                                trial.push(PlayedCard { seat, card });
                                if trick_winner(&trial, p.trump) == Some(seat) {
                                    st.overtake_partner += 1;
                                }
                            } else if card.suit == p.trump
                                && p.current_trick[0].card.suit != p.trump
                                && p.current_trick.len() < 3
                            {
                                st.trump_in_not_last += 1;
                            }
                            // Owner's complaint: side ace thrown into a
                            // trick it does not win, while holding trump
                            // or a worthless legal alternative.
                            if card.rank == Rank::Ace && card.suit != p.trump {
                                let mut trial = p.current_trick.clone();
                                trial.push(PlayedCard { seat, card });
                                if trick_winner(&trial, p.trump) != Some(seat)
                                    && legal.iter().any(|c| {
                                        c.suit == p.trump
                                            || (c.suit != p.trump && c.rank.strength() <= 9)
                                    })
                                {
                                    st.side_ace_wasted += 1;
                                }
                            }
                        }
                    }
                }
                let hakem_before = state.hakem();
                let (next, evs) = hokm::apply_with_events(&state, action)
                    .unwrap_or_else(|e| panic!("illegal bot action {action:?}: {e}"));
                for e in &evs {
                    match e {
                        HEvent::TrickWon { .. } => st.tricks += 1,
                        HEvent::RoundWon {
                            team,
                            kind,
                            points,
                            scores,
                        } => {
                            st.rounds += 1;
                            rounds_this += 1;
                            match kind {
                                hokm::RoundWinKind::Kot => {
                                    st.kot += 1;
                                    assert_eq!(*points, rules.kot_points);
                                }
                                hokm::RoundWinKind::HakemKot => {
                                    st.hakem_kot += 1;
                                    assert_eq!(*points, rules.hakem_kot_points);
                                    assert_ne!(*team, hakem_before.team());
                                }
                                hokm::RoundWinKind::Normal => {
                                    assert_eq!(*points, rules.normal_win_points)
                                }
                            }
                            if *team == hakem_before.team() {
                                st.hakem_team_round_wins += 1;
                            }
                            assert_eq!(*scores, next.scores());
                        }
                        HEvent::RoundStarted { hakem, .. } => {
                            // rotation: same hakem if his team won, else next CCW
                            assert!(
                                *hakem == prev_hakem || *hakem == prev_hakem.next_ccw(),
                                "hakem rotation {prev_hakem:?} -> {hakem:?}"
                            );
                            prev_hakem = *hakem;
                        }
                        _ => {}
                    }
                }
                state = next;
                acted = true;
                break;
            }
            assert!(acted, "hokm stuck, not over");
        }
        assert!(state.is_match_over(), "hokm match did not terminate");
        let winner = state.winner().unwrap();
        assert!(state.scores()[winner.index()] >= rules.match_target_points);
        assert!(state.scores()[winner.other().index()] < rules.match_target_points);
        wins[winner.index()] += 1;
        st.matches += 1;
        st.match_len_rounds += rounds_this;
    }
    wins
}

#[derive(Default)]
struct ShelemStats {
    matches: u64,
    hands: u64,
    redeals: u64,
    bids: Vec<u32>,
    made: u64,
    failed: u64,
    shelems: u64,
    declarer_points_sum: i64,
    bid_sum: i64,
    fail_margin_sum: i64,
    // by bid bucket: [hands, made]
    buckets: [[u64; 2]; 8],
    discard_ace_ten: u64,
    discard_trump: u64,
    discards: u64,
    point_card_to_opponent_trick: u64,
    plays: u64,
    // hint calibration for declarer
    hint_n: u64,
    hint_est_sum: f64,
    hint_actual_sum: f64,
    hint_in_range: u64,
    // estimate at bid time vs outcome for all bidders who won auction
    max_bid_hands: u64,
}

/// Port of Android HandHint.estimateHandHint (returns estimate center).
fn hint_estimate(hand: &[Card]) -> f64 {
    let mut winners = 0.0f64;
    let mut safe_points = 0.0f64;
    for suit in Suit::ALL {
        let cards: Vec<&Card> = hand.iter().filter(|c| c.suit == suit).collect();
        if cards.is_empty() {
            continue;
        }
        let has = |r: Rank| cards.iter().any(|c| c.rank == r);
        let len = cards.len();
        if has(Rank::Ace) {
            winners += 1.0;
        }
        if has(Rank::King) {
            winners += if has(Rank::Ace) {
                0.95
            } else if len >= 3 {
                0.75
            } else if len == 2 {
                0.45
            } else {
                0.2
            };
        }
        if has(Rank::Queen) && (has(Rank::Ace) || has(Rank::King) || len >= 4) {
            winners += 0.55;
        }
        if has(Rank::Jack) && len >= 4 && (has(Rank::Ace) || has(Rank::King)) {
            winners += 0.35;
        }
        if len >= 5 {
            winners += (len - 4) as f64 * 0.7;
        }
        let control = (if has(Rank::Ace) { 0.35 } else { 0.0 })
            + (if has(Rank::King) { 0.2 } else { 0.0 })
            + len as f64 * 0.06;
        for c in &cards {
            let pts = match c.rank {
                Rank::Ace | Rank::Ten => 10.0,
                Rank::Five => 5.0,
                _ => 0.0,
            };
            if pts > 0.0 {
                safe_points += pts * (0.45 + control).min(0.95);
            }
        }
    }
    let longest = Suit::ALL
        .iter()
        .map(|s| hand.iter().filter(|c| c.suit == *s).count())
        .max()
        .unwrap_or(0);
    let voids = Suit::ALL
        .iter()
        .filter(|s| !hand.iter().any(|c| c.suit == **s))
        .count();
    let expected_tricks = (winners + 3.6 + voids as f64 * 0.5).clamp(1.0, 11.5);
    let trick_points = expected_tricks * 5.0;
    let capture_share = (expected_tricks / 12.0).clamp(0.15, 0.92);
    let card_points = 100.0 * capture_share * 0.85 + safe_points * 0.55;
    let widow_bonus = if longest >= 5 { 10.0 } else { 6.0 };
    (trick_points + card_points + widow_bonus).clamp(25.0, 160.0)
}

fn shelem_bot_action(
    state: &shelem::State,
    seat: Seat,
    random_pct: u64,
    rng: &mut Rng,
) -> Option<SAction> {
    // mirror ffi: bidding/discard randomness halved
    let eff_pct = match state.phase() {
        SPhase::Bidding(_) | SPhase::Discard(_) => random_pct / 2,
        _ => random_pct,
    };
    if eff_pct > 0 && rng.pct(eff_pct) {
        // mirror ffi random_shelem_action
        match state.phase() {
            SPhase::Bidding(b) => {
                if b.turn != seat || b.passed[seat.index()] {
                    return None;
                }
                let rules = state.rules();
                let next_bid = match b.current_bid {
                    None => rules.min_bid,
                    Some((_, amount)) => amount + rules.bid_step,
                };
                if next_bid <= rules.max_allowed_bid() && rng.next().is_multiple_of(3) {
                    return Some(SAction::Bid {
                        seat,
                        amount: next_bid,
                    });
                }
                return Some(SAction::Pass { seat });
            }
            SPhase::Discard(d) => {
                if d.declarer != seat {
                    return None;
                }
                let mut hand = d.hands[seat.index()].clone();
                let n = state.rules().widow_size as usize;
                let mut cards = Vec::new();
                for _ in 0..n.min(hand.len()) {
                    let idx = (rng.next() as usize) % hand.len();
                    cards.push(hand.remove(idx));
                }
                return Some(SAction::Discard { seat, cards });
            }
            SPhase::Playing(p) => {
                if p.turn != seat {
                    return None;
                }
                let view = project_shelem(state, seat);
                let casual = match p.trump {
                    Some(trump) => casual_shelem_cards(&view, trump),
                    None => legal_cards(&p.hands[seat.index()], &p.current_trick),
                };
                return Some(SAction::PlayCard {
                    seat,
                    card: rng.pick(&casual),
                });
            }
            SPhase::MatchEnd { .. } => return None,
        }
    }
    choose_shelem_action(&project_shelem(state, seat))
}

fn run_shelem(
    rules: ShelemRuleSet,
    matches: u64,
    pct: [u64; 4],
    stats: Option<&mut ShelemStats>,
) -> [u64; 2] {
    let mut wins = [0u64; 2];
    let mut dummy = ShelemStats::default();
    let st = stats.unwrap_or(&mut dummy);
    for m in 0..matches {
        let mut rng = Rng(0xBEEF_1234 ^ m.wrapping_mul(40503));
        let (mut state, _) = shelem::new_match(rules.clone(), seed(10_000 + m)).unwrap();
        let mut prev_dealer = state.dealer();
        // declarer's initial 12-card hand (for hint calibration)
        let mut initial_hands: [Vec<Card>; 4] = Default::default();
        let mut capture_initial = true;
        for _step in 0..200_000 {
            if state.is_match_over() {
                break;
            }
            match state.phase() {
                SPhase::Bidding(b) => {
                    if capture_initial {
                        initial_hands = b.hands.clone();
                        capture_initial = false;
                    }
                    let total: usize =
                        b.hands.iter().map(|h| h.len()).sum::<usize>() + b.widow.len();
                    assert_eq!(total, 52);
                }
                SPhase::Playing(p) => {
                    let total: usize = p.hands.iter().map(|h| h.len()).sum::<usize>()
                        + p.current_trick.len()
                        + p.completed_tricks.len() * 4
                        + p.discards.len();
                    assert_eq!(total, 52, "shelem card accounting");
                    assert_eq!(
                        p.tricks_won[0] as usize + p.tricks_won[1] as usize,
                        p.completed_tricks.len()
                    );
                    let mut expect = p.leader;
                    for _ in 0..p.current_trick.len() {
                        expect = expect.next_ccw();
                    }
                    assert_eq!(p.turn, expect);
                }
                _ => {}
            }
            let mut acted = false;
            for seat in Seat::ALL {
                let Some(action) = shelem_bot_action(&state, seat, pct[seat.index()], &mut rng)
                else {
                    continue;
                };
                if pct[seat.index()] == 0 {
                    match (&action, state.phase()) {
                        (SAction::Discard { cards, .. }, SPhase::Discard(d)) => {
                            // trump will be declarer's best suit; approximate:
                            // count discarded aces/tens and cards of longest suit
                            let hand = &d.hands[seat.index()];
                            let longest = Suit::ALL
                                .iter()
                                .max_by_key(|s| hand.iter().filter(|c| c.suit == **s).count())
                                .copied()
                                .unwrap();
                            for c in cards {
                                st.discards += 1;
                                if matches!(c.rank, Rank::Ace | Rank::Ten) {
                                    st.discard_ace_ten += 1;
                                }
                                if c.suit == longest {
                                    st.discard_trump += 1;
                                }
                            }
                        }
                        (SAction::PlayCard { card, .. }, SPhase::Playing(p)) => {
                            st.plays += 1;
                            if !p.current_trick.is_empty() {
                                if let Some(trump) = p.trump {
                                    let winner = trick_winner(&p.current_trick, trump).unwrap();
                                    let legal =
                                        legal_cards(&p.hands[seat.index()], &p.current_trick);
                                    let pts = rules.card_points(card.rank);
                                    if winner.team() != seat.team()
                                        && pts >= 10
                                        && legal.iter().any(|c| rules.card_points(c.rank) == 0)
                                    {
                                        // feeding a 10/ace to opponents while
                                        // holding a worthless legal card
                                        let mut trial = p.current_trick.clone();
                                        trial.push(PlayedCard { seat, card: *card });
                                        if trick_winner(&trial, trump) != Some(seat) {
                                            st.point_card_to_opponent_trick += 1;
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let (next, evs) = shelem::apply_with_events(&state, action.clone())
                    .unwrap_or_else(|e| panic!("illegal shelem bot action {action:?}: {e}"));
                for e in &evs {
                    match e {
                        SEvent::HandRedealt { dealer, .. } => {
                            st.redeals += 1;
                            assert_eq!(*dealer, prev_dealer.next_ccw());
                            prev_dealer = *dealer;
                            capture_initial = true;
                        }
                        SEvent::HandStarted { dealer, .. } => {
                            if st.hands > 0 || st.redeals > 0 {
                                assert_eq!(*dealer, prev_dealer.next_ccw(), "dealer rotation");
                            }
                            prev_dealer = *dealer;
                            capture_initial = true;
                        }
                        SEvent::HandScored {
                            declarer,
                            bid,
                            declarer_points,
                            defender_points,
                            score_delta,
                            shelem: is_shelem,
                            ..
                        } => {
                            st.hands += 1;
                            st.bids.push(*bid);
                            st.bid_sum += *bid as i64;
                            st.declarer_points_sum += *declarer_points as i64;
                            assert_eq!(
                                declarer_points + defender_points,
                                rules.total_points(),
                                "points must sum to hand total"
                            );
                            let bucket = (((*bid).saturating_sub(100)) / 10).min(7) as usize;
                            st.buckets[bucket][0] += 1;
                            if *is_shelem {
                                st.shelems += 1;
                                assert_eq!(
                                    score_delta[declarer.team().index()],
                                    rules.shelem_points as i32
                                );
                            }
                            if declarer_points >= bid {
                                st.made += 1;
                                st.buckets[bucket][1] += 1;
                            } else {
                                st.failed += 1;
                                st.fail_margin_sum += (*bid - *declarer_points) as i64;
                                if !is_shelem {
                                    assert_eq!(
                                        score_delta[declarer.team().index()],
                                        -(*bid as i32 * rules.fail_penalty_multiplier as i32)
                                    );
                                }
                            }
                            assert_eq!(
                                score_delta[declarer.team().other().index()],
                                *defender_points as i32
                            );
                            if *bid >= 160 {
                                st.max_bid_hands += 1;
                            }
                            // hint calibration on declarer's initial hand
                            let est = hint_estimate(&initial_hands[declarer.index()]);
                            st.hint_n += 1;
                            st.hint_est_sum += est;
                            st.hint_actual_sum += *declarer_points as f64;
                            let low = ((est - 12.0) / 5.0).round() * 5.0;
                            let high = ((est + 12.0) / 5.0).round() * 5.0;
                            if (*declarer_points as f64) >= low && (*declarer_points as f64) <= high
                            {
                                st.hint_in_range += 1;
                            }
                        }
                        _ => {}
                    }
                }
                state = next;
                acted = true;
                break;
            }
            assert!(acted, "shelem stuck, not over");
        }
        assert!(state.is_match_over(), "shelem match did not terminate");
        let winner = state.winner().unwrap();
        let scores = state.scores();
        assert!(scores[winner.index()] >= rules.match_target_points as i32);
        assert!(scores[winner.index()] > scores[winner.other().index()]);
        wins[winner.index()] += 1;
        st.matches += 1;
    }
    wins
}

fn main() {
    println!("=== HOKM default (target 7), 400 matches, all heuristic ===");
    let mut hs = HokmStats::default();
    let wins = run_hokm(HokmRuleSet::default(), 400, [0; 4], Some(&mut hs));
    println!(
        "wins A/B {:?} rounds {} avg rounds/match {:.2} kot {} ({:.1}%) hakem-kot {} ({:.1}%) hakem-team round win {:.1}% first hakem {:?}",
        wins,
        hs.rounds,
        hs.match_len_rounds as f64 / hs.matches as f64,
        hs.kot,
        hs.kot as f64 / hs.rounds as f64 * 100.0,
        hs.hakem_kot,
        hs.hakem_kot as f64 / hs.rounds as f64 * 100.0,
        hs.hakem_team_round_wins as f64 / hs.rounds as f64 * 100.0,
        hs.first_hakem
    );
    println!(
        "plays {} trump-while-partner-winning {} overtake-partner {} trump-in-not-last {} lead-trump {} lead-A/K-off {} side-ace-wasted {}",
        hs.plays, hs.trump_while_partner_winning, hs.overtake_partner, hs.trump_in_not_last,
        hs.lead_trump, hs.lead_ace_king_offsuit, hs.side_ace_wasted
    );

    println!("\n=== HOKM target 15, 100 matches ===");
    let rules15 = HokmRuleSet {
        match_target_points: 15,
        ..Default::default()
    };
    let mut hs15 = HokmStats::default();
    let wins = run_hokm(rules15, 100, [0; 4], Some(&mut hs15));
    println!(
        "wins {:?} avg rounds/match {:.2}",
        wins,
        hs15.match_len_rounds as f64 / 100.0
    );

    println!("\n=== HOKM variants: preview 4, tricks-to-win 10, kot 3/5 ===");
    let variant = HokmRuleSet {
        hakem_preview_cards: 4,
        tricks_to_win_round: 10,
        normal_win_points: 1,
        kot_points: 3,
        hakem_kot_points: 5,
        match_target_points: 11,
        player_count: 4,
    };
    let wins = run_hokm(variant, 100, [0; 4], None);
    println!("wins {:?}", wins);

    println!("\n=== HOKM difficulty: hard(A) vs easy 50%(B), 300 matches ===");
    let wins = run_hokm(HokmRuleSet::default(), 300, [0, 50, 0, 50], None);
    println!("hard wins {} / easy wins {}", wins[0], wins[1]);
    println!("=== HOKM difficulty: hard(A) vs medium 20%(B), 300 matches ===");
    let wins = run_hokm(HokmRuleSet::default(), 300, [0, 20, 0, 20], None);
    println!("hard wins {} / medium wins {}", wins[0], wins[1]);
    println!("=== HOKM difficulty: medium(A) vs easy(B), 300 matches ===");
    let wins = run_hokm(HokmRuleSet::default(), 300, [20, 50, 20, 50], None);
    println!("medium wins {} / easy wins {}", wins[0], wins[1]);

    println!("\n=== SHELEM default (1165), 200 matches, all heuristic ===");
    let mut ss = ShelemStats::default();
    let wins = run_shelem(ShelemRuleSet::default(), 200, [0; 4], Some(&mut ss));
    let mut bids = ss.bids.clone();
    bids.sort_unstable();
    let avg_bid = ss.bid_sum as f64 / ss.hands as f64;
    println!(
        "wins {:?} hands {} avg hands/match {:.1} redeals {} ({:.1}% of deals) shelems {}",
        wins,
        ss.hands,
        ss.hands as f64 / ss.matches as f64,
        ss.redeals,
        ss.redeals as f64 / (ss.hands + ss.redeals) as f64 * 100.0,
        ss.shelems
    );
    println!(
        "bid avg {:.1} median {} p90 {} max {} | made {} failed {} make-rate {:.1}% avg declarer pts {:.1} avg fail margin {:.1}",
        avg_bid,
        bids[bids.len() / 2],
        bids[bids.len() * 9 / 10],
        bids[bids.len() - 1],
        ss.made,
        ss.failed,
        ss.made as f64 / ss.hands as f64 * 100.0,
        ss.declarer_points_sum as f64 / ss.hands as f64,
        if ss.failed > 0 { ss.fail_margin_sum as f64 / ss.failed as f64 } else { 0.0 }
    );
    for (i, b) in ss.buckets.iter().enumerate() {
        if b[0] > 0 {
            println!(
                "  bid {}-{}: {} hands, made {:.0}%",
                100 + i * 10,
                109 + i * 10,
                b[0],
                b[1] as f64 / b[0] as f64 * 100.0
            );
        }
    }
    println!(
        "discards {} ace/ten discarded {} trump-suit discarded {} | point-card fed to opponent trick {} / plays {}",
        ss.discards, ss.discard_ace_ten, ss.discard_trump, ss.point_card_to_opponent_trick, ss.plays
    );
    println!(
        "hint calibration (declarer): n {} avg estimate {:.1} avg actual {:.1} in-range {:.0}%",
        ss.hint_n,
        ss.hint_est_sum / ss.hint_n as f64,
        ss.hint_actual_sum / ss.hint_n as f64,
        ss.hint_in_range as f64 / ss.hint_n as f64 * 100.0
    );

    println!("\n=== SHELEM quick (615) 100 matches; variants ===");
    let wins = run_shelem(ShelemRuleSet::quick(), 100, [0; 4], None);
    println!("quick wins {:?}", wins);
    let forced = ShelemRuleSet {
        all_pass: AllPassRule::ForcedMinBid,
        ..ShelemRuleSet::quick()
    };
    let wins = run_shelem(forced, 50, [0; 4], None);
    println!("forced-bid wins {:?}", wins);
    let variant = ShelemRuleSet {
        make_bid_scoring: MakeBidScoring::BidAmount,
        discards_to_declarer: false,
        fail_penalty_multiplier: 2,
        min_bid: 90,
        ..ShelemRuleSet::quick()
    };
    let wins = run_shelem(variant, 50, [0; 4], None);
    println!("variant wins {:?}", wins);

    println!("\n=== SHELEM difficulty (quick): hard(A) vs easy 50%(B), 100 matches ===");
    let wins = run_shelem(ShelemRuleSet::quick(), 100, [0, 50, 0, 50], None);
    println!("hard wins {} / easy wins {}", wins[0], wins[1]);
    println!("=== SHELEM difficulty (quick): hard(A) vs medium 20%(B), 100 matches ===");
    let wins = run_shelem(ShelemRuleSet::quick(), 100, [0, 20, 0, 20], None);
    println!("hard wins {} / medium wins {}", wins[0], wins[1]);

    println!("\nALL INVARIANTS HELD");
}
