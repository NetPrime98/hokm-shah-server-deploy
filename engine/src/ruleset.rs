//! Rule sets. Every rule number/variant lives here — never hard-coded in
//! game logic — so users can change rules in room settings. The defaults
//! are the standard rules approved by the owner (see `docs/rules.md`).

use crate::card::Rank;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Why a `RuleSet` is invalid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleSetError {
    /// A field is outside its allowed range.
    OutOfRange { field: &'static str, value: u32 },
    /// Kot points must be at least the normal win points, etc.
    Inconsistent(&'static str),
}

impl fmt::Display for RuleSetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RuleSetError::OutOfRange { field, value } => {
                write!(f, "rule field {field} out of range: {value}")
            }
            RuleSetError::Inconsistent(msg) => write!(f, "inconsistent rules: {msg}"),
        }
    }
}

impl std::error::Error for RuleSetError {}

/// Default player count (4) for rules JSON written before 2-player mode
/// existed, so old room settings still parse.
pub fn default_player_count() -> u8 {
    4
}

/// Only 2-player (seats 0 vs 1, no یار) and 4-player (partnerships) exist.
fn validate_player_count(player_count: u8) -> Result<(), RuleSetError> {
    if player_count == 2 || player_count == 4 {
        Ok(())
    } else {
        Err(RuleSetError::OutOfRange {
            field: "player_count",
            value: player_count as u32,
        })
    }
}

/// Hokm rules (حکم). Defaults are the standard game; rooms may override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HokmRuleSet {
    /// Cards the حاکم (hakem) sees before choosing حکم (trump). Default 5.
    pub hakem_preview_cards: u8,
    /// Tricks (دست) a team needs to win a round; round ends immediately.
    /// Default 7.
    pub tricks_to_win_round: u8,
    /// Points for a normal round win. Default 1.
    pub normal_win_points: u32,
    /// Points for a کوت (kot, 7–0). Default 2.
    pub kot_points: u32,
    /// Points for a حاکم‌کوت (hakem's team loses 0–7). Default 3.
    pub hakem_kot_points: u32,
    /// Points needed to win the match. Default 7.
    pub match_target_points: u32,
    /// 4 (partnerships, seats 0&2 vs 1&3) or 2 (seat 0 vs seat 1, no یار;
    /// 13 cards each, the other 26 stay undealt). Default 4.
    #[serde(default = "default_player_count")]
    pub player_count: u8,
}

impl Default for HokmRuleSet {
    fn default() -> Self {
        Self {
            hakem_preview_cards: 5,
            tricks_to_win_round: 7,
            normal_win_points: 1,
            kot_points: 2,
            hakem_kot_points: 3,
            match_target_points: 7,
            player_count: 4,
        }
    }
}

impl HokmRuleSet {
    /// Validates ranges and consistency. Called before a match starts so a
    /// room can never configure an unplayable game.
    pub fn validate(&self) -> Result<(), RuleSetError> {
        validate_player_count(self.player_count)?;
        if self.hakem_preview_cards == 0 || self.hakem_preview_cards > 13 {
            return Err(RuleSetError::OutOfRange {
                field: "hakem_preview_cards",
                value: self.hakem_preview_cards as u32,
            });
        }
        if self.tricks_to_win_round == 0 || self.tricks_to_win_round > 13 {
            return Err(RuleSetError::OutOfRange {
                field: "tricks_to_win_round",
                value: self.tricks_to_win_round as u32,
            });
        }
        for (field, value) in [
            ("normal_win_points", self.normal_win_points),
            ("kot_points", self.kot_points),
            ("hakem_kot_points", self.hakem_kot_points),
            ("match_target_points", self.match_target_points),
        ] {
            if value == 0 {
                return Err(RuleSetError::OutOfRange { field, value });
            }
        }
        if self.kot_points < self.normal_win_points {
            return Err(RuleSetError::Inconsistent(
                "kot_points must be >= normal_win_points",
            ));
        }
        if self.hakem_kot_points < self.kot_points {
            return Err(RuleSetError::Inconsistent(
                "hakem_kot_points must be >= kot_points",
            ));
        }
        Ok(())
    }
}

/// What happens when all four players پاس (pass) in Shelem اعلام (bidding).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AllPassRule {
    /// Gather the cards and redeal with the next dealer. Default.
    Redeal,
    /// The last player to act may not pass without a bid; they must open
    /// at `min_bid`.
    ForcedMinBid,
}

/// What the declarer's (حاکم) team scores when it makes its bid in Shelem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MakeBidScoring {
    /// Score all points actually taken. Default.
    PointsTaken,
    /// Score only the bid amount, however many points were taken.
    BidAmount,
}

/// Shelem rules (شلم). Defaults are the standard game; rooms may override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShelemRuleSet {
    /// Cards dealt to each player. Default 12.
    pub cards_per_player: u8,
    /// Face-down widow cards (زمین/طاق) the declarer picks up and then
    /// discards the same number. Default 4.
    pub widow_size: u8,
    /// Points for each آس (ace) captured. Default 10.
    pub ace_points: u32,
    /// Points for each ten captured. Default 10.
    pub ten_points: u32,
    /// Points for each five captured. Default 5.
    pub five_points: u32,
    /// Points for each دست (trick) won; the declarer's discards also count
    /// as one trick. Default 5.
    pub trick_points: u32,
    /// Minimum opening اعلام (bid). Default 100.
    pub min_bid: u32,
    /// Bids must be `min_bid + k * bid_step`. Default 5.
    pub bid_step: u32,
    /// Highest allowed bid; `None` means the hand's total points.
    /// Default `None` (165 with standard points).
    pub max_bid: Option<u32>,
    /// What happens if all four players pass. Default `Redeal`.
    pub all_pass: AllPassRule,
    /// Points for شلم (declarer's team takes every trick), regardless of
    /// the bid. Default 330.
    pub shelem_points: u32,
    /// Failing the bid loses `bid * fail_penalty_multiplier`. Default 1.
    pub fail_penalty_multiplier: u32,
    /// Scoring when the bid is made. Default `PointsTaken`.
    pub make_bid_scoring: MakeBidScoring,
    /// True: the declarer's discards (points + one trick) count for the
    /// declarer's team. False: they go to the winner of the last trick.
    /// Default true.
    pub discards_to_declarer: bool,
    /// Points needed to win the match. Default 1165 (quick game 615).
    pub match_target_points: u32,
    /// 4 (partnerships, seats 0&2 vs 1&3) or 2 (seat 0 vs seat 1, no یار;
    /// 12 cards each + 4 widow, the other 24 stay undealt — see
    /// [`ShelemRuleSet::two_player`] for the rescaled bidding/scoring
    /// defaults). Default 4.
    #[serde(default = "default_player_count")]
    pub player_count: u8,
}

impl Default for ShelemRuleSet {
    fn default() -> Self {
        Self {
            cards_per_player: 12,
            widow_size: 4,
            ace_points: 10,
            ten_points: 10,
            five_points: 5,
            trick_points: 5,
            min_bid: 100,
            bid_step: 5,
            max_bid: None,
            all_pass: AllPassRule::Redeal,
            shelem_points: 330,
            fail_penalty_multiplier: 1,
            make_bid_scoring: MakeBidScoring::PointsTaken,
            discards_to_declarer: true,
            match_target_points: 1165,
            player_count: 4,
        }
    }
}

impl ShelemRuleSet {
    /// Quick-game preset: standard rules, match target 615.
    pub fn quick() -> Self {
        Self {
            match_target_points: 615,
            ..Self::default()
        }
    }

    /// 2-player preset (seat 0 vs seat 1, no یار): 12 cards each + 4 widow,
    /// 24 cards undealt. Only 28 of 52 cards are in play, so a hand holds
    /// far fewer points than the 4-player 165 (nominal total 119 — see
    /// [`ShelemRuleSet::total_points`]); the bidding floor, شلم bonus and
    /// match target are rescaled to match: اعلام from 65, شلم 240,
    /// match target 615. Merely flipping `player_count` to 2 on the
    /// 4-player defaults stays legal but keeps the 100 opening bid and
    /// 1165 target, which makes for very frequent all-pass redeals and a
    /// long match — rooms should start from this preset instead.
    pub fn two_player() -> Self {
        Self {
            player_count: 2,
            min_bid: 65,
            shelem_points: 240,
            match_target_points: 615,
            ..Self::default()
        }
    }

    /// Nominal total points in one hand: the point cards expected to be
    /// in play plus one trick value per trick played and one for the
    /// declarer's discards. 4-player: every card is in play, so this is
    /// exact (100 + 5 * 13 = 165 by default). 2-player: only
    /// `2 * cards_per_player + widow_size` of the 52 cards are in play
    /// (28 by default) and the rest stay undealt, so the point cards
    /// actually in play vary hand to hand; this returns their expected
    /// value, rounded (100 * 28/52 ≈ 54, + 65 trick points = 119 by
    /// default). It is the cap for `max_bid` and the yardstick for
    /// `min_bid`/`shelem_points` validation; the declarer's and
    /// defender's captured points in a real hand sum to whatever point
    /// cards were actually dealt, not to this nominal total.
    pub fn total_points(&self) -> u32 {
        let cards_in_play =
            self.player_count as u32 * self.cards_per_player as u32 + self.widow_size as u32;
        let point_cards = 4 * (self.ace_points + self.ten_points + self.five_points);
        // Expected point-card value in play; exact when cards_in_play = 52.
        let expected_point_cards = (point_cards * cards_in_play + 26) / 52;
        expected_point_cards + self.trick_points * (self.cards_per_player as u32 + 1)
    }

    /// Highest bid the rules allow.
    pub fn max_allowed_bid(&self) -> u32 {
        self.max_bid.unwrap_or_else(|| self.total_points())
    }

    /// Points a captured card of this rank is worth (0 for most ranks).
    pub fn card_points(&self, rank: Rank) -> u32 {
        match rank {
            Rank::Ace => self.ace_points,
            Rank::Ten => self.ten_points,
            Rank::Five => self.five_points,
            _ => 0,
        }
    }

    /// Validates ranges and consistency. Called before a match starts so a
    /// room can never configure an unplayable game.
    pub fn validate(&self) -> Result<(), RuleSetError> {
        validate_player_count(self.player_count)?;
        if self.cards_per_player == 0 {
            return Err(RuleSetError::OutOfRange {
                field: "cards_per_player",
                value: 0,
            });
        }
        if self.widow_size == 0 {
            return Err(RuleSetError::OutOfRange {
                field: "widow_size",
                value: 0,
            });
        }
        let cards_in_play =
            self.player_count as u32 * self.cards_per_player as u32 + self.widow_size as u32;
        if cards_in_play > 52 {
            return Err(RuleSetError::Inconsistent(
                "player_count * cards_per_player + widow_size must not exceed 52",
            ));
        }
        if self.player_count == 4 && cards_in_play != 52 {
            return Err(RuleSetError::Inconsistent(
                "4 * cards_per_player + widow_size must equal 52",
            ));
        }
        for (field, value) in [
            ("ace_points", self.ace_points),
            ("ten_points", self.ten_points),
            ("five_points", self.five_points),
            ("trick_points", self.trick_points),
        ] {
            if value > 1000 {
                return Err(RuleSetError::OutOfRange { field, value });
            }
        }
        let total = self.total_points();
        if total == 0 {
            return Err(RuleSetError::Inconsistent(
                "a hand must be worth some points",
            ));
        }
        if self.min_bid == 0 || self.min_bid > total {
            return Err(RuleSetError::OutOfRange {
                field: "min_bid",
                value: self.min_bid,
            });
        }
        if self.bid_step == 0 {
            return Err(RuleSetError::OutOfRange {
                field: "bid_step",
                value: 0,
            });
        }
        if let Some(max_bid) = self.max_bid {
            if max_bid < self.min_bid || max_bid > total {
                return Err(RuleSetError::OutOfRange {
                    field: "max_bid",
                    value: max_bid,
                });
            }
        }
        if self.shelem_points < total {
            return Err(RuleSetError::Inconsistent(
                "shelem_points must be at least the hand's total points",
            ));
        }
        if self.fail_penalty_multiplier == 0 || self.fail_penalty_multiplier > 10 {
            return Err(RuleSetError::OutOfRange {
                field: "fail_penalty_multiplier",
                value: self.fail_penalty_multiplier,
            });
        }
        if self.match_target_points == 0 {
            return Err(RuleSetError::OutOfRange {
                field: "match_target_points",
                value: 0,
            });
        }
        Ok(())
    }
}

/// Haft va Chahar rules (هفت و چهار / Pasur). Defaults are the standard
/// game; rooms may override. See `docs/haft-va-chahar-design.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaftVaChaharRuleSet {
    /// Cards dealt to each player per deal, and to the table (زمین) on the
    /// first deal. Default 4 (3 deals of 4 + 4 table = 52).
    pub cards_per_deal: u8,
    /// Capture is mandatory for the played card when that card can
    /// capture; trailing a different, non-capturing card is legal.
    /// Default true.
    pub must_capture: bool,
    /// Points for سور (clearing the table by capture). Default 5.
    pub sur_points: u32,
    /// A سرباز (Jack) capture never scores سور. Default true (standard
    /// Pasur; owner 2026-12-23: «سرباز انداختم کل زمین رو بردم ولی چرا سور شد؟»).
    pub sur_not_with_jack: bool,
    /// No سور on the last deal of the hand. Default false (owner 2026-12-19).
    pub sur_not_on_last_deal: bool,
    /// سور cancels an opponent سور: only the net سور difference scores.
    /// Default false (owner 2026-12-19: each سور scores its 5 points).
    pub sur_cancels_opponent: bool,
    /// A team at/above this match score cannot score سور. Default None.
    pub sur_max_match_score: Option<u32>,
    /// Points per آس (ace) captured. Default 1.
    pub ace_points: u32,
    /// Points per سرباز (jack) captured. Default 1.
    pub jack_points: u32,
    /// Points for capturing 2 گشنیز (two of clubs). Default 2.
    pub two_of_clubs_points: u32,
    /// Points for capturing 10 خشت (ten of diamonds). Default 3.
    pub ten_of_diamonds_points: u32,
    /// Points for holding the majority of گشنیز (clubs). Default 7.
    pub clubs_majority_points: u32,
    /// Points needed to win the match. Default 62 (long game 104).
    pub match_target_points: u32,
    /// 4 (partnerships, seats 0&2 vs 1&3; 3 deals of 4) or 2 (seat 0 vs
    /// seat 1, no یار; standard Pasur 2-player: 6 deals of 4 + 4 pool =
    /// 52). Default 4.
    #[serde(default = "default_player_count")]
    pub player_count: u8,
}

impl Default for HaftVaChaharRuleSet {
    fn default() -> Self {
        Self {
            cards_per_deal: 4,
            must_capture: true,
            sur_points: 5,
            sur_not_with_jack: true,
            sur_not_on_last_deal: false,
            sur_cancels_opponent: false,
            sur_max_match_score: None,
            ace_points: 1,
            jack_points: 1,
            two_of_clubs_points: 2,
            ten_of_diamonds_points: 3,
            clubs_majority_points: 7,
            match_target_points: 62,
            player_count: 4,
        }
    }
}

impl HaftVaChaharRuleSet {
    /// Long-game preset: standard rules, match target 104.
    pub fn long() -> Self {
        Self {
            match_target_points: 104,
            ..Self::default()
        }
    }

    /// Hand points available without سور: aces + jacks + 2♣ + 10♦ + clubs
    /// majority. Default: 4 + 4 + 2 + 3 + 7 = 20.
    pub fn hand_points_without_sur(&self) -> u32 {
        4 * self.ace_points
            + 4 * self.jack_points
            + self.two_of_clubs_points
            + self.ten_of_diamonds_points
            + self.clubs_majority_points
    }

    pub fn validate(&self) -> Result<(), RuleSetError> {
        validate_player_count(self.player_count)?;
        // players * deals + table must use the whole deck exactly:
        // deals = (52 - cards_per_deal) / (player_count * cards_per_deal)
        // must be whole (4 players: 3 deals of 4; 2 players: 6 deals of 4).
        let per_deal = self.cards_per_deal as u32;
        if per_deal == 0
            || per_deal > 13
            || !(52 - per_deal).is_multiple_of(self.player_count as u32 * per_deal)
        {
            return Err(RuleSetError::OutOfRange {
                field: "cards_per_deal",
                value: per_deal,
            });
        }
        if self.match_target_points == 0 {
            return Err(RuleSetError::OutOfRange {
                field: "match_target_points",
                value: 0,
            });
        }
        if self.hand_points_without_sur() == 0 && self.sur_points == 0 {
            return Err(RuleSetError::Inconsistent(
                "a hand must be worth some points",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_standard_and_valid() {
        let rules = HokmRuleSet::default();
        assert_eq!(rules.hakem_preview_cards, 5);
        assert_eq!(rules.tricks_to_win_round, 7);
        assert_eq!(rules.normal_win_points, 1);
        assert_eq!(rules.kot_points, 2);
        assert_eq!(rules.hakem_kot_points, 3);
        assert_eq!(rules.match_target_points, 7);
        assert!(rules.validate().is_ok());
    }

    #[test]
    fn invalid_rules_rejected() {
        let r = HokmRuleSet {
            tricks_to_win_round: 0,
            ..HokmRuleSet::default()
        };
        assert!(r.validate().is_err());
        let r = HokmRuleSet {
            hakem_preview_cards: 14,
            ..HokmRuleSet::default()
        };
        assert!(r.validate().is_err());
        let r = HokmRuleSet {
            kot_points: 0,
            ..HokmRuleSet::default()
        };
        assert!(r.validate().is_err());
        let r = HokmRuleSet {
            hakem_kot_points: 1, // below kot_points=2
            ..HokmRuleSet::default()
        };
        assert!(r.validate().is_err());
    }

    #[test]
    fn ruleset_serde_round_trip() {
        let rules = HokmRuleSet::default();
        let json = serde_json::to_string(&rules).unwrap();
        let back: HokmRuleSet = serde_json::from_str(&json).unwrap();
        assert_eq!(rules, back);
    }
}

#[cfg(test)]
mod shelem_tests {
    use super::*;

    #[test]
    fn shelem_defaults_are_standard_and_valid() {
        let rules = ShelemRuleSet::default();
        assert_eq!(rules.cards_per_player, 12);
        assert_eq!(rules.widow_size, 4);
        assert_eq!(rules.total_points(), 165);
        assert_eq!(rules.min_bid, 100);
        assert_eq!(rules.bid_step, 5);
        assert_eq!(rules.max_allowed_bid(), 165);
        assert_eq!(rules.shelem_points, 330);
        assert_eq!(rules.match_target_points, 1165);
        assert!(rules.validate().is_ok());
        assert_eq!(ShelemRuleSet::quick().match_target_points, 615);
        assert!(ShelemRuleSet::quick().validate().is_ok());
    }

    #[test]
    fn shelem_card_points() {
        let rules = ShelemRuleSet::default();
        assert_eq!(rules.card_points(Rank::Ace), 10);
        assert_eq!(rules.card_points(Rank::Ten), 10);
        assert_eq!(rules.card_points(Rank::Five), 5);
        assert_eq!(rules.card_points(Rank::King), 0);
        assert_eq!(rules.card_points(Rank::Two), 0);
    }

    #[test]
    fn shelem_invalid_rules_rejected() {
        // Deal shape must use the whole deck.
        let r = ShelemRuleSet {
            cards_per_player: 13,
            ..ShelemRuleSet::default()
        };
        assert!(r.validate().is_err());
        let r = ShelemRuleSet {
            widow_size: 0,
            ..ShelemRuleSet::default()
        };
        assert!(r.validate().is_err());
        // Min bid above the hand total can never be made.
        let r = ShelemRuleSet {
            min_bid: 170,
            ..ShelemRuleSet::default()
        };
        assert!(r.validate().is_err());
        let r = ShelemRuleSet {
            bid_step: 0,
            ..ShelemRuleSet::default()
        };
        assert!(r.validate().is_err());
        let r = ShelemRuleSet {
            max_bid: Some(90), // below min_bid
            ..ShelemRuleSet::default()
        };
        assert!(r.validate().is_err());
        // Shelem must be worth at least the whole hand.
        let r = ShelemRuleSet {
            shelem_points: 100,
            ..ShelemRuleSet::default()
        };
        assert!(r.validate().is_err());
        let r = ShelemRuleSet {
            fail_penalty_multiplier: 0,
            ..ShelemRuleSet::default()
        };
        assert!(r.validate().is_err());
        let r = ShelemRuleSet {
            match_target_points: 0,
            ..ShelemRuleSet::default()
        };
        assert!(r.validate().is_err());
    }

    #[test]
    fn shelem_custom_point_values_change_total() {
        // Aces worth 15: total 185, shelem must rise accordingly.
        let r = ShelemRuleSet {
            ace_points: 15,
            shelem_points: 370,
            ..ShelemRuleSet::default()
        };
        assert_eq!(r.total_points(), 185);
        assert_eq!(r.max_allowed_bid(), 185);
        assert!(r.validate().is_ok());
    }

    #[test]
    fn shelem_ruleset_serde_round_trip() {
        let rules = ShelemRuleSet::quick();
        let json = serde_json::to_string(&rules).unwrap();
        let back: ShelemRuleSet = serde_json::from_str(&json).unwrap();
        assert_eq!(rules, back);
    }
}

#[cfg(test)]
mod two_player_tests {
    use super::*;

    #[test]
    fn player_count_must_be_two_or_four() {
        for bad in [0u8, 1, 3, 5] {
            assert!(HokmRuleSet {
                player_count: bad,
                ..Default::default()
            }
            .validate()
            .is_err());
            assert!(ShelemRuleSet {
                player_count: bad,
                ..Default::default()
            }
            .validate()
            .is_err());
            assert!(HaftVaChaharRuleSet {
                player_count: bad,
                ..Default::default()
            }
            .validate()
            .is_err());
        }
        assert!(HokmRuleSet {
            player_count: 2,
            ..Default::default()
        }
        .validate()
        .is_ok());
        assert!(HaftVaChaharRuleSet {
            player_count: 2,
            ..Default::default()
        }
        .validate()
        .is_ok());
        assert!(ShelemRuleSet::two_player().validate().is_ok());
    }

    #[test]
    fn old_rules_json_without_player_count_parses_as_four() {
        // Exactly the JSON shape written before 2-player mode existed.
        let hokm: HokmRuleSet = serde_json::from_str(
            r#"{"hakem_preview_cards":5,"tricks_to_win_round":7,"normal_win_points":1,
                "kot_points":2,"hakem_kot_points":3,"match_target_points":7}"#,
        )
        .unwrap();
        assert_eq!(hokm, HokmRuleSet::default());
        let shelem: ShelemRuleSet = serde_json::from_str(
            r#"{"cards_per_player":12,"widow_size":4,"ace_points":10,"ten_points":10,
                "five_points":5,"trick_points":5,"min_bid":100,"bid_step":5,
                "max_bid":null,"all_pass":"Redeal","shelem_points":330,
                "fail_penalty_multiplier":1,"make_bid_scoring":"PointsTaken",
                "discards_to_declarer":true,"match_target_points":1165}"#,
        )
        .unwrap();
        assert_eq!(shelem, ShelemRuleSet::default());
        let haft: HaftVaChaharRuleSet = serde_json::from_str(
            r#"{"cards_per_deal":4,"must_capture":true,"sur_points":5,
                "sur_not_with_jack":true,"sur_not_on_last_deal":false,
                "sur_cancels_opponent":false,"sur_max_match_score":null,"ace_points":1,
                "jack_points":1,"two_of_clubs_points":2,"ten_of_diamonds_points":3,
                "clubs_majority_points":7,"match_target_points":62}"#,
        )
        .unwrap();
        assert_eq!(haft, HaftVaChaharRuleSet::default());
    }

    #[test]
    fn shelem_two_player_totals_rescaled() {
        let rules = ShelemRuleSet::two_player();
        assert_eq!(rules.player_count, 2);
        // 28 of 52 cards in play: round(100 * 28/52) = 54 point cards
        // expected + 65 trick points = 119 nominal, and that caps bids.
        assert_eq!(rules.total_points(), 119);
        assert_eq!(rules.max_allowed_bid(), 119);
        assert_eq!(rules.min_bid, 65);
        assert_eq!(rules.shelem_points, 240);
        // 4-player totals are untouched.
        assert_eq!(ShelemRuleSet::default().total_points(), 165);
        assert_eq!(ShelemRuleSet::default().max_allowed_bid(), 165);
        // Flipping only player_count is legal (min 100 <= nominal 119).
        let flipped = ShelemRuleSet {
            player_count: 2,
            ..Default::default()
        };
        assert!(flipped.validate().is_ok());
        assert_eq!(flipped.total_points(), 119);
        // A 2-player deal shape that overruns the deck is rejected.
        let too_many = ShelemRuleSet {
            cards_per_player: 25,
            ..ShelemRuleSet::two_player()
        };
        assert!(too_many.validate().is_err());
    }
}
