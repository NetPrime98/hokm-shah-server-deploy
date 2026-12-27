//! شمار بازیکن (player rating) — owner 2026-12-13, online track.
//!
//! Elo-style, same formula as the Android client
//! (`data/Rating.kt`, docs/rating-system.md): everyone starts at
//! [`START`], K = [`K`]. The server is authoritative for online
//! rating: after a finished match each human player's rating moves
//! against the opposing team's average rating (bots count as
//! [`START`]). Clients never report rating changes.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const START: i64 = 1000;
pub const FLOOR: i64 = 100;
pub const K: f64 = 32.0;

/// One player's online rating row (leaderboard-ready).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RatingRecord {
    pub user_id: Uuid,
    pub points: i64,
    pub wins: i64,
    pub losses: i64,
    pub streak: i64,
    pub best_streak: i64,
    pub last_delta: i64,
    pub updated_at: i64,
    /// تجربه (XP, owner 2026-12-27): never decreases; drives the
    /// displayed player level. Old rows deserialize as 0 and get
    /// retroactive XP from recorded wins/losses (see xp()).
    #[serde(default)]
    pub xp: i64,
}

impl RatingRecord {
    pub fn new(user_id: Uuid) -> Self {
        Self {
            user_id,
            points: START,
            wins: 0,
            losses: 0,
            streak: 0,
            best_streak: 0,
            last_delta: 0,
            updated_at: 0,
            xp: 0,
        }
    }

    /// جایگاه (rank tier) name for the current points.
    pub fn tier_name(&self) -> &'static str {
        tier_name(self.points)
    }

    /// Effective XP: stored XP, but never below the retroactive
    /// conversion of recorded online wins/losses, so existing
    /// users keep their progress when the XP model lands.
    pub fn xp(&self) -> i64 {
        self.xp.max(self.wins * XP_WIN + self.losses * XP_LOSS)
    }

    /// سطح بازیکن (displayed level, owner 2026-12-27 XP model):
    /// XP-based, never decreases. Matchmaking keeps its own
    /// rating bracket internally (level_for) for fairness; the
    /// user only ever sees this XP level.
    pub fn level(&self) -> i64 {
        xp_level(self.xp())
    }

    pub fn xp_to_next(&self) -> i64 {
        xp_to_next(self.xp())
    }
}

/// سطح بازیکن (player level, owner 2026-12-14: «هر سطح کاربر با
/// همان سطح رقابت کند» + «برد/باخت و فعالیت بازی روی سطح اثر
/// بگذارد، ولی هم‌سطح‌سازی عادلانه بماند»): skill (rating
/// points from wins/losses) is the main driver — level 1 at the
/// start points, +1 level per 100 points above start, cap 20.
/// Activity adds a small capped bonus (+1 effective point per
/// finished online match, max +50 = half a level), so an active
/// player levels a little faster but can never be matched a
/// whole level above their skill. Online quick-match only
/// seats players of the same level together.
pub fn level_for(points: i64, matches: i64) -> i64 {
    let activity_bonus = matches.clamp(0, 50);
    let effective = points + activity_bonus;
    (1 + (effective - START).max(0) / 100).min(20)
}

/// XP per finished online match (owner 2026-12-27).
pub const XP_WIN: i64 = 30;
pub const XP_LOSS: i64 = 12;
pub const XP_LEVEL_CAP: i64 = 100;

/// XP needed to go from level L to L+1: 100 + (L-1)*50.
/// Cumulative: level 2 at 100 XP, 3 at 250, 4 at 450, 5 at 700.
pub fn xp_for_level(level: i64) -> i64 {
    let l = level.clamp(1, XP_LEVEL_CAP);
    (l - 1) * 100 + 25 * (l - 1) * (l - 2)
}

pub fn xp_level(xp: i64) -> i64 {
    let xp = xp.max(0);
    let mut level = 1;
    while level < XP_LEVEL_CAP && xp >= xp_for_level(level + 1) {
        level += 1;
    }
    level
}

pub fn xp_to_next(xp: i64) -> i64 {
    let level = xp_level(xp);
    if level >= XP_LEVEL_CAP { 0 } else { xp_for_level(level + 1) - xp.max(0) }
}

pub fn tier_name(points: i64) -> &'static str {
    match points {
        p if p >= 1800 => "افسانه",
        p if p >= 1600 => "شاه‌نشان",
        p if p >= 1400 => "استاد",
        p if p >= 1200 => "ماهر",
        p if p >= 1000 => "بازیکن",
        p if p >= 800 => "نوآموز",
        _ => "تازه‌کار",
    }
}

pub fn expected(points: i64, opponent: i64) -> f64 {
    1.0 / (1.0 + 10f64.powf((opponent - points) as f64 / 400.0))
}

/// Signed change after one match (win ≥ +1, loss ≤ −1, floor-aware).
pub fn delta(points: i64, opponent: i64, won: bool) -> i64 {
    let raw = (K * ((if won { 1.0 } else { 0.0 }) - expected(points, opponent))).round() as i64;
    let guarded = if won { raw.max(1) } else { raw.min(-1) };
    if !won && points + guarded < FLOOR {
        FLOOR - points
    } else {
        guarded
    }
}

/// Applies one finished match to a record; returns the change.
pub fn apply(record: &mut RatingRecord, opponent_avg: i64, won: bool, now: i64) -> i64 {
    // Capture XP before wins/losses move, or the retroactive
    // conversion would double-count this match.
    let base_xp = record.xp();
    let change = delta(record.points, opponent_avg, won);
    record.points += change;
    if won {
        record.wins += 1;
        record.streak += 1;
        record.best_streak = record.best_streak.max(record.streak);
    } else {
        record.losses += 1;
        record.streak = 0;
    }
    record.xp = base_xp + if won { XP_WIN } else { XP_LOSS };
    record.last_delta = change;
    record.updated_at = now;
    change
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equals_move_sixteen() {
        assert_eq!(delta(1000, 1000, true), 16);
        assert_eq!(delta(1000, 1000, false), -16);
    }

    #[test]
    fn beating_stronger_earns_more() {
        assert!(delta(1000, 1200, true) > delta(1000, 800, true));
        assert!(delta(1000, 800, false) < delta(1000, 1200, false));
    }

    #[test]
    fn floor_holds() {
        assert_eq!(delta(FLOOR, 1800, false), 0);
        let mut r = RatingRecord::new(Uuid::new_v4());
        r.points = FLOOR + 1;
        apply(&mut r, 1000, false, 1);
        assert_eq!(r.points, FLOOR);
    }

    #[test]
    fn levels() {
        assert_eq!(level_for(500, 0), 1);
        assert_eq!(level_for(1000, 0), 1);
        assert_eq!(level_for(1099, 0), 1);
        assert_eq!(level_for(1100, 0), 2);
        assert_eq!(level_for(1800, 0), 9);
        assert_eq!(level_for(99999, 0), 20);
        // Activity: +1/match capped at +50 (half a level), so it
        // can tip a borderline player up one level but never
        // lifts a beginner into a stronger bracket alone.
        assert_eq!(level_for(1060, 50), 2);
        assert_eq!(level_for(1000, 10_000), 1);
        assert_eq!(level_for(1049, 50), 1);
    }

    #[test]
    fn xp_curve_boundaries() {
        assert_eq!(xp_for_level(1), 0);
        assert_eq!(xp_for_level(2), 100);
        assert_eq!(xp_for_level(3), 250);
        assert_eq!(xp_for_level(4), 450);
        assert_eq!(xp_for_level(5), 700);
        assert_eq!(xp_level(0), 1);
        assert_eq!(xp_level(99), 1);
        assert_eq!(xp_level(100), 2);
        assert_eq!(xp_level(249), 2);
        assert_eq!(xp_level(250), 3);
        assert_eq!(xp_level(10_000_000), XP_LEVEL_CAP);
        assert_eq!(xp_to_next(0), 100);
        assert_eq!(xp_to_next(100), 150);
        assert_eq!(xp_to_next(10_000_000), 0);
    }

    #[test]
    fn xp_accrues_and_never_decreases() {
        let mut r = RatingRecord::new(Uuid::new_v4());
        apply(&mut r, 1000, true, 1);
        assert_eq!(r.xp(), XP_WIN);
        apply(&mut r, 1000, false, 2);
        assert_eq!(r.xp(), XP_WIN + XP_LOSS);
        // 4 wins = 120 XP -> level 2 (chat gate).
        let mut r2 = RatingRecord::new(Uuid::new_v4());
        for i in 0..4 { apply(&mut r2, 1000, true, i); }
        assert_eq!(r2.level(), 2);
    }

    #[test]
    fn xp_retroactive_from_record() {
        // Pre-XP row: xp stored 0, wins/losses recorded.
        let mut r = RatingRecord::new(Uuid::new_v4());
        r.wins = 3; r.losses = 1;
        assert_eq!(r.xp(), 3 * XP_WIN + XP_LOSS);
        assert_eq!(r.level(), 2);
        // Stored XP above retroactive wins (never loses progress).
        r.xp = 500;
        assert_eq!(r.xp(), 500);
    }

    #[test]
    fn tiers() {
        assert_eq!(tier_name(1000), "بازیکن");
        assert_eq!(tier_name(1800), "افسانه");
        assert_eq!(tier_name(500), "تازه‌کار");
    }
}
