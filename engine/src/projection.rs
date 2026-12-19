//! Per-seat state projection: what one player is allowed to see.
//!
//! This is the ONLY game-state representation that may be sent to a client.
//! It contains the player's own hand and public information — never other
//! players' hands, undealt cards, or the match seed.

use crate::card::{Card, Suit};
use crate::haft_va_chahar::{LastPlay, Phase as HaftPhase, State as HaftState};
use crate::hokm::{Phase, State};
use crate::ruleset::{default_player_count, HaftVaChaharRuleSet, HokmRuleSet, ShelemRuleSet};
use crate::seat::{Seat, Team};
use crate::shelem::{BidRecord, Phase as ShelemPhase, State as ShelemState};
use crate::trick::PlayedCard;
use serde::{Deserialize, Serialize};

/// Public phase information in a [`PlayerView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewPhase {
    /// Hakem is choosing trump (حکم). Only the hakem sees their preview,
    /// delivered as `own_hand`.
    TrumpSelection,
    /// Tricks are being played.
    Playing {
        trump: Suit,
        leader: Seat,
        turn: Seat,
        tricks_won: [u8; 2],
    },
    /// The match is over.
    MatchEnd { winner: Team },
}

/// Everything one seat may see. Safe to serialize to that client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerView {
    pub seat: Seat,
    /// The room's rule set (match target included): public, and the
    /// client must show/end at exactly the chosen target — it used
    /// to fall back to the offline default 7 (owner 2026-12-18:
    /// «۳ دسته انتخاب می‌کنم ولی می‌رود روی ۷ دسته»).
    #[serde(default)]
    pub rules: HokmRuleSet,
    /// 2 or 4. In 2-player games only seats 0/1 are active (hand_counts
    /// for seats 2/3 stay 0, tricks hold 2 cards, there is no یار).
    #[serde(default = "default_player_count")]
    pub player_count: u8,
    pub round: u32,
    pub hakem: Seat,
    pub scores: [u32; 2],
    pub phase: ViewPhase,
    /// Own cards: the preview for the hakem during trump selection, the
    /// hand during play, empty otherwise.
    pub own_hand: Vec<Card>,
    /// How many cards each seat holds (counts only, never the cards).
    pub hand_counts: [u8; 4],
    /// Cards played into the current trick — public.
    pub current_trick: Vec<PlayedCard>,
    /// The most recently completed trick — public, for UI display.
    pub last_trick: Option<Vec<PlayedCard>>,
    /// Every card played in completed tricks this round, in play order
    /// (groups of `player_count`) — public information every player saw. Lets
    /// clients/bots count cards and infer voids; contains no hidden cards.
    #[serde(default)]
    pub played_cards: Vec<PlayedCard>,
}

/// Projects the authoritative state down to what `seat` may see.
pub fn project(state: &State, seat: Seat) -> PlayerView {
    let base = |phase, own_hand, hand_counts, current_trick, last_trick, played_cards| PlayerView {
        seat,
        rules: state.rules().clone(),
        player_count: state.rules().player_count,
        round: state.round(),
        hakem: state.hakem(),
        scores: state.scores(),
        phase,
        own_hand,
        hand_counts,
        current_trick,
        last_trick,
        played_cards,
    };
    match state.phase() {
        Phase::TrumpSelection { preview, .. } => {
            let mut counts = [0u8; 4];
            counts[state.hakem().index()] = preview.len() as u8;
            let own_hand = if seat == state.hakem() {
                preview.clone()
            } else {
                Vec::new()
            };
            base(
                ViewPhase::TrumpSelection,
                own_hand,
                counts,
                Vec::new(),
                None,
                Vec::new(),
            )
        }
        Phase::Playing(p) => {
            let mut counts = [0u8; 4];
            for s in Seat::ALL {
                counts[s.index()] = p.hands[s.index()].len() as u8;
            }
            base(
                ViewPhase::Playing {
                    trump: p.trump,
                    leader: p.leader,
                    turn: p.turn,
                    tricks_won: p.tricks_won,
                },
                p.hands[seat.index()].clone(),
                counts,
                p.current_trick.clone(),
                p.completed_tricks.last().cloned(),
                p.completed_tricks.iter().flatten().copied().collect(),
            )
        }
        Phase::MatchEnd { winner } => base(
            ViewPhase::MatchEnd { winner: *winner },
            Vec::new(),
            [0; 4],
            Vec::new(),
            None,
            Vec::new(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hokm::{apply, new_match, Action};
    use crate::ruleset::HokmRuleSet;

    /// Owner 2026-12-18: online target 3 must reach the client as 3,
    /// never the offline default 7.
    #[test]
    fn view_carries_chosen_match_target() {
        for target in [3u32, 5] {
            let rules = HokmRuleSet {
                match_target_points: target,
                ..Default::default()
            };
            let (state, _) = new_match(rules, [9u8; 32]).unwrap();
            for seat in Seat::ALL {
                assert_eq!(project(&state, seat).rules.match_target_points, target);
            }
        }
    }

    #[test]
    fn preview_visible_only_to_hakem() {
        let (state, _) = new_match(HokmRuleSet::default(), [9u8; 32]).unwrap();
        let hakem_view = project(&state, state.hakem());
        assert_eq!(hakem_view.own_hand.len(), 5);
        for seat in Seat::ALL {
            if seat != state.hakem() {
                let view = project(&state, seat);
                assert!(view.own_hand.is_empty());
                // The hakem's preview cards appear nowhere in others' views.
                for card in &hakem_view.own_hand {
                    assert!(!view.own_hand.contains(card));
                    assert!(view.current_trick.iter().all(|p| p.card != *card));
                }
            }
        }
    }

    #[test]
    fn view_shows_only_own_hand_during_play() {
        let (state, _) = new_match(HokmRuleSet::default(), [9u8; 32]).unwrap();
        let state = apply(
            &state,
            Action::ChooseTrump {
                seat: state.hakem(),
                suit: Suit::Hearts,
            },
        )
        .unwrap();
        if let Phase::Playing(p) = state.phase() {
            for seat in Seat::ALL {
                let view = project(&state, seat);
                assert_eq!(view.own_hand, p.hands[seat.index()]);
                assert_eq!(view.hand_counts, [13, 13, 13, 13]);
            }
        } else {
            panic!("expected playing phase");
        }
    }
}

/// Public phase information in a [`ShelemPlayerView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShelemViewPhase {
    /// اعلام — bidding. History, current bid, and passes are public.
    Bidding {
        turn: Seat,
        current_bid: Option<(Seat, u32)>,
        passed: [bool; 4],
        history: Vec<BidRecord>,
    },
    /// Declarer (حاکم) took the زمین/طاق and must discard. The declarer's
    /// 16 cards are visible only to the declarer, as `own_hand`.
    Discard { declarer: Seat, bid: u32 },
    /// Tricks are being played. `trump` is `None` until the declarer's
    /// first lead. `points_taken` counts completed tricks only; discard
    /// points stay hidden until hand end.
    Playing {
        declarer: Seat,
        bid: u32,
        trump: Option<Suit>,
        leader: Seat,
        turn: Seat,
        tricks_won: [u8; 2],
        points_taken: [u32; 2],
    },
    /// The match is over.
    MatchEnd { winner: Team },
}

/// Everything one seat may see in Shelem. Safe to serialize to that client:
/// own hand and public information only — never other hands, the widow
/// before pickup, the discards, or the seed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShelemPlayerView {
    pub seat: Seat,
    /// 2 or 4 (also in `rules.player_count`; duplicated for UI convenience).
    #[serde(default = "default_player_count")]
    pub player_count: u8,
    pub hand: u32,
    pub dealer: Seat,
    pub scores: [i32; 2],
    /// Room rules are public knowledge (bidding limits, point values).
    pub rules: ShelemRuleSet,
    pub phase: ShelemViewPhase,
    /// Own cards: 12 during bidding/play, 16 for the declarer while
    /// discarding, empty at match end.
    pub own_hand: Vec<Card>,
    /// How many cards each seat holds (counts only, never the cards).
    pub hand_counts: [u8; 4],
    /// Widow (زمین/طاق) size while it is still face down, else 0.
    /// Count only — contents are never projected before pickup.
    pub widow_count: u8,
    /// Cards played into the current trick — public.
    pub current_trick: Vec<PlayedCard>,
    /// The most recently completed trick — public, for UI display.
    pub last_trick: Option<Vec<PlayedCard>>,
    /// Every card played in completed tricks this hand, in play order
    /// (groups of `player_count`) — public information. The declarer's discards
    /// are NOT included (they stay hidden until hand end).
    #[serde(default)]
    pub played_cards: Vec<PlayedCard>,
    /// Declarer's own discards, projected ONLY to the declarer
    /// (audit 2026-12-19): they know what they buried; everyone
    /// else gets an empty list.
    #[serde(default)]
    pub own_discards: Vec<Card>,
}

/// Projects the authoritative Shelem state down to what `seat` may see.
pub fn project_shelem(state: &ShelemState, seat: Seat) -> ShelemPlayerView {
    let base =
        |phase, own_hand, hand_counts, widow_count, current_trick, last_trick, played_cards, own_discards| {
            ShelemPlayerView {
                seat,
                player_count: state.rules().player_count,
                hand: state.hand(),
                dealer: state.dealer(),
                scores: state.scores(),
                rules: state.rules().clone(),
                phase,
                own_hand,
                hand_counts,
                widow_count,
                current_trick,
                last_trick,
                played_cards,
                own_discards,
            }
        };
    let counts = |hands: &[Vec<Card>; 4]| {
        let mut counts = [0u8; 4];
        for s in Seat::ALL {
            counts[s.index()] = hands[s.index()].len() as u8;
        }
        counts
    };
    match state.phase() {
        ShelemPhase::Bidding(b) => base(
            ShelemViewPhase::Bidding {
                turn: b.turn,
                current_bid: b.current_bid,
                passed: b.passed,
                history: b.history.clone(),
            },
            b.hands[seat.index()].clone(),
            counts(&b.hands),
            b.widow.len() as u8,
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
        ),
        ShelemPhase::Discard(d) => base(
            ShelemViewPhase::Discard {
                declarer: d.declarer,
                bid: d.bid,
            },
            d.hands[seat.index()].clone(),
            counts(&d.hands),
            0,
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
        ),
        ShelemPhase::Playing(p) => base(
            ShelemViewPhase::Playing {
                declarer: p.declarer,
                bid: p.bid,
                trump: p.trump,
                leader: p.leader,
                turn: p.turn,
                tricks_won: p.tricks_won,
                points_taken: p.points_taken,
            },
            p.hands[seat.index()].clone(),
            counts(&p.hands),
            0,
            p.current_trick.clone(),
            p.completed_tricks.last().cloned(),
            p.completed_tricks.iter().flatten().copied().collect(),
            if seat == p.declarer {
                p.discards.clone()
            } else {
                Vec::new()
            },
        ),
        ShelemPhase::MatchEnd { winner } => base(
            ShelemViewPhase::MatchEnd { winner: *winner },
            Vec::new(),
            [0; 4],
            0,
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
        ),
    }
}

// ---------------------------------------------------------- Haft va Chahar

/// Everything one seat may see in هفت و چهار: own hand, the public table,
/// captured tallies and scores — never other hands or the deck order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaftVaChaharPlayerView {
    pub seat: Seat,
    /// 2 or 4 (also in `rules.player_count`; duplicated for UI convenience).
    #[serde(default = "default_player_count")]
    pub player_count: u8,
    pub hand: u32,
    pub dealer: Seat,
    pub scores: [u32; 2],
    pub rules: HaftVaChaharRuleSet,
    pub own_hand: Vec<Card>,
    pub hand_counts: [u8; 4],
    /// Face-up table cards (زمین) — public.
    pub table: Vec<Card>,
    /// Undealt deck size (count only).
    pub deck_count: u8,
    /// Captured card counts by team.
    pub captured_counts: [u8; 2],
    /// Captured گشنیز (clubs) counts by team — public tally.
    pub captured_clubs: [u8; 2],
    /// سور counts by team this hand.
    pub surs: [u32; 2],
    /// Points each team has banked THIS hand so far (pile points +
    /// net surs; clubs-majority is only decided at hand end, so it
    /// is excluded here). Public: captured piles are public tallies.
    #[serde(default)]
    pub hand_points: [u32; 2],
    pub deal_number: u32,
    pub turn: Option<Seat>,
    pub last_capturer: Option<Seat>,
    pub last_play: Option<LastPlay>,
    pub winner: Option<Team>,
}

pub fn project_haft_va_chahar(state: &HaftState, seat: Seat) -> HaftVaChaharPlayerView {
    match state.phase() {
        HaftPhase::Playing(p) => {
            let mut hand_counts = [0u8; 4];
            for s in Seat::ALL {
                hand_counts[s.index()] = p.hands[s.index()].len() as u8;
            }
            HaftVaChaharPlayerView {
                seat,
                player_count: state.rules().player_count,
                hand: state.hand(),
                dealer: state.dealer(),
                scores: state.scores(),
                rules: state.rules().clone(),
                own_hand: p.hands[seat.index()].clone(),
                hand_counts,
                table: p.table.clone(),
                deck_count: p.deck.len() as u8,
                captured_counts: [p.captured[0].len() as u8, p.captured[1].len() as u8],
                captured_clubs: [
                    p.captured[0]
                        .iter()
                        .filter(|c| c.suit == Suit::Clubs)
                        .count() as u8,
                    p.captured[1]
                        .iter()
                        .filter(|c| c.suit == Suit::Clubs)
                        .count() as u8,
                ],
                surs: p.surs,
                hand_points: {
                    let mut pts = crate::haft_va_chahar::score_hand(
                        state.rules(),
                        &p.captured,
                        p.surs,
                    );
                    // Clubs majority is an end-of-hand award; do not
                    // show it as banked while the hand is running.
                    let clubs = [
                        p.captured[0]
                            .iter()
                            .filter(|c| c.suit == Suit::Clubs)
                            .count(),
                        p.captured[1]
                            .iter()
                            .filter(|c| c.suit == Suit::Clubs)
                            .count(),
                    ];
                    if clubs[0] > clubs[1] {
                        pts[0] = pts[0]
                            .saturating_sub(state.rules().clubs_majority_points);
                    } else if clubs[1] > clubs[0] {
                        pts[1] = pts[1]
                            .saturating_sub(state.rules().clubs_majority_points);
                    }
                    pts
                },
                deal_number: p.deal_number,
                turn: Some(p.turn),
                last_capturer: p.last_capturer,
                last_play: p.last_play.clone(),
                winner: None,
            }
        }
        HaftPhase::MatchEnd { winner } => HaftVaChaharPlayerView {
            seat,
            player_count: state.rules().player_count,
            hand: state.hand(),
            dealer: state.dealer(),
            scores: state.scores(),
            rules: state.rules().clone(),
            own_hand: Vec::new(),
            hand_counts: [0; 4],
            table: Vec::new(),
            deck_count: 0,
            captured_counts: [0; 2],
            captured_clubs: [0; 2],
            surs: [0; 2],
            hand_points: [0; 2],
            deal_number: 0,
            turn: None,
            last_capturer: None,
            last_play: None,
            winner: Some(*winner),
        },
    }
}

#[cfg(test)]
mod shelem_tests {
    use super::*;
    use crate::shelem::{apply, new_match, Action as ShelemAction};

    #[test]
    fn widow_hidden_during_bidding() {
        let (state, _) = new_match(ShelemRuleSet::default(), [9u8; 32]).unwrap();
        let widow = match state.phase() {
            ShelemPhase::Bidding(b) => b.widow.clone(),
            other => panic!("expected bidding, got {other:?}"),
        };
        assert_eq!(widow.len(), 4);
        for seat in Seat::ALL {
            let view = project_shelem(&state, seat);
            assert_eq!(view.own_hand.len(), 12);
            assert_eq!(view.widow_count, 4);
            for card in &widow {
                assert!(
                    !view.own_hand.contains(card),
                    "widow card leaked to seat {}",
                    seat.0
                );
            }
        }
    }

    #[test]
    fn declarer_sees_sixteen_others_see_twelve() {
        let (mut state, _) = new_match(ShelemRuleSet::default(), [9u8; 32]).unwrap();
        // First bidder bids minimum; everyone else passes.
        let first = match state.phase() {
            ShelemPhase::Bidding(b) => b.turn,
            _ => unreachable!(),
        };
        state = apply(
            &state,
            ShelemAction::Bid {
                seat: first,
                amount: 100,
            },
        )
        .unwrap();
        for _ in 0..3 {
            let turn = match state.phase() {
                ShelemPhase::Bidding(b) => b.turn,
                _ => unreachable!(),
            };
            state = apply(&state, ShelemAction::Pass { seat: turn }).unwrap();
        }
        assert!(matches!(state.phase(), ShelemPhase::Discard(_)));
        for seat in Seat::ALL {
            let view = project_shelem(&state, seat);
            if seat == first {
                assert_eq!(view.own_hand.len(), 16);
            } else {
                assert_eq!(view.own_hand.len(), 12);
                // None of the declarer's cards appear in others' views.
                let declarer_view = project_shelem(&state, first);
                for card in &declarer_view.own_hand {
                    assert!(!view.own_hand.contains(card));
                }
            }
            assert_eq!(view.widow_count, 0);
        }
    }
}
