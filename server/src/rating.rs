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
        }
    }

    /// جایگاه (rank tier) name for the current points.
    pub fn tier_name(&self) -> &'static str {
        tier_name(self.points)
    }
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
    fn tiers() {
        assert_eq!(tier_name(1000), "بازیکن");
        assert_eq!(tier_name(1800), "افسانه");
        assert_eq!(tier_name(500), "تازه‌کار");
    }
}
