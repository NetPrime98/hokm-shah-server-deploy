//! ماموریت روزانه (daily missions, owner 2026-12-27: «ماموریت
//! روزانه بساز»). Retention loop: three daily missions + one
//! weekly, resetting at Tehran midnight. Progress and rewards are
//! server-authoritative: progress is recorded from finished online
//! matches (never trusted from the client) and the reward is
//! credited once through the شاهی ledger with an idempotent
//! reference (`mission:{day}:{id}` / `mission_week:{week}:{id}`).
//!
//! Reward mix (owner 2026-12-28: «ترکیبی از اشرفی و شاهی باشه»,
//! after «اینطوری که کسی از ما دیگه شاهی نمیخره»): mostly اشرفی
//! (offline/phone currency) with a little شاهی. Free شاهی from
//! missions is capped at ۴۵/day including the ۲۰ حضور mission; شاهی mainly comes from purchase
//! and invite. The اشرفی part is applied by the client once per
//! claim reference (server records the claim; see Stores.kt).
//!
//! Mission set rotates deterministically by Tehran day number, so
//! every player sees the same missions on the same day and the
//! client only renders what the server sends.

use serde::{Deserialize, Serialize};

/// One day's counters for one user (online matches only; Blackjack
/// has no server room yet, so it joins when it goes server-side).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MissionCounters {
    pub played: i64,
    pub won: i64,
    pub won_hokm: i64,
    pub won_shelem: i64,
    pub won_haft: i64,
    /// Referral rewards credited that day (derived from the ledger
    /// by the handler, not stored in the progress table).
    pub referrals: i64,
}

impl MissionCounters {
    pub fn add(&mut self, other: &MissionCounters) {
        self.played += other.played;
        self.won += other.won;
        self.won_hokm += other.won_hokm;
        self.won_shelem += other.won_shelem;
        self.won_haft += other.won_haft;
        self.referrals += other.referrals;
    }
    fn get(&self, metric: Metric) -> i64 {
        match metric {
            Metric::Played => self.played,
            Metric::Won => self.won,
            Metric::WonHokm => self.won_hokm,
            Metric::WonShelem => self.won_shelem,
            Metric::WonHaft => self.won_haft,
            Metric::Referrals => self.referrals,
            Metric::CheckIn => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Played,
    Won,
    WonHokm,
    WonShelem,
    WonHaft,
    Referrals,
    /// Daily حضور: opening the missions page that day is the
    /// presence; claim is manual (owner 2026-12-29, replaces the
    /// automatic ۵۰ daily login reward with ۲۰ in missions).
    CheckIn,
}

#[derive(Debug, Clone, Serialize)]
pub struct MissionDef {
    pub id: &'static str,
    pub title_fa: &'static str,
    pub target: i64,
    pub reward_shahi: i64,
    pub reward_ashrafi: i64,
    #[serde(skip)]
    pub metric: Metric,
    /// true = weekly mission (progress sums the Tehran week).
    pub weekly: bool,
}

/// Tehran day number (days since epoch in Asia/Tehran, UTC+03:30
/// year-round). Same offset rule as `tehran_day_key` in app.rs.
pub fn tehran_day_number(unix_seconds: i64) -> i64 {
    (unix_seconds + 3 * 3600 + 30 * 60).div_euclid(86_400)
}

/// Tehran week key: weeks start Saturday. 1970-01-01 was a
/// Thursday; day_number % 7 == 2 is Saturday, so the week index is
/// (day_number - 2) / 7.
pub fn tehran_week_number(day_number: i64) -> i64 {
    (day_number - 2).div_euclid(7)
}

/// Day numbers (Tehran) belonging to the same week as `day_number`,
/// Saturday..Friday, for summing weekly progress.
pub fn week_day_numbers(day_number: i64) -> Vec<i64> {
    let start = tehran_week_number(day_number) * 7 + 2;
    (start..start + 7).collect()
}

/// The daily missions (حضور + three rotating) for a Tehran day number. Rotation:
/// play mission alternates 3/5 matches, win mission alternates
/// 2/3 wins, special mission cycles game wins + invite.
pub fn daily_missions(day_number: i64) -> Vec<MissionDef> {
    let play = if day_number.rem_euclid(2) == 0 {
        MissionDef { id: "play3", title_fa: "۳ دست آنلاین بازی کن", target: 3, reward_shahi: 5, reward_ashrafi: 50, metric: Metric::Played, weekly: false }
    } else {
        MissionDef { id: "play5", title_fa: "۵ دست آنلاین بازی کن", target: 5, reward_shahi: 5, reward_ashrafi: 80, metric: Metric::Played, weekly: false }
    };
    let win = if day_number.rem_euclid(2) == 0 {
        MissionDef { id: "win2", title_fa: "۲ دست آنلاین ببر", target: 2, reward_shahi: 10, reward_ashrafi: 80, metric: Metric::Won, weekly: false }
    } else {
        MissionDef { id: "win3", title_fa: "۳ دست آنلاین ببر", target: 3, reward_shahi: 10, reward_ashrafi: 100, metric: Metric::Won, weekly: false }
    };
    let special = match day_number.rem_euclid(4) {
        0 => MissionDef { id: "win_hokm", title_fa: "یه دست حکم آنلاین ببر", target: 1, reward_shahi: 10, reward_ashrafi: 80, metric: Metric::WonHokm, weekly: false },
        1 => MissionDef { id: "win_shelem", title_fa: "یه دست شِلِم آنلاین ببر", target: 1, reward_shahi: 10, reward_ashrafi: 80, metric: Metric::WonShelem, weekly: false },
        2 => MissionDef { id: "win_haft", title_fa: "یه دست هفت‌وچهار آنلاین ببر", target: 1, reward_shahi: 10, reward_ashrafi: 80, metric: Metric::WonHaft, weekly: false },
        _ => MissionDef { id: "invite1", title_fa: "یه دوستت رو بیار تو بازی", target: 1, reward_shahi: 10, reward_ashrafi: 100, metric: Metric::Referrals, weekly: false },
    };
    let checkin = MissionDef { id: "checkin", title_fa: "حضور روزانه؛ امروز اومدی تو بازی", target: 1, reward_shahi: 20, reward_ashrafi: 0, metric: Metric::CheckIn, weekly: false };
    vec![checkin, play, win, special]
}

/// The weekly mission (same every week for now).
pub fn weekly_mission() -> MissionDef {
    MissionDef { id: "week_play15", title_fa: "۱۵ دست این هفته بازی کن", target: 15, reward_shahi: 50, reward_ashrafi: 300, metric: Metric::Played, weekly: true }
}

/// All missions visible on a day: 3 daily + 1 weekly.
pub fn missions_for_day(day_number: i64) -> Vec<MissionDef> {
    let mut v = daily_missions(day_number);
    v.push(weekly_mission());
    v
}

pub fn find_mission(day_number: i64, id: &str) -> Option<MissionDef> {
    missions_for_day(day_number).into_iter().find(|m| m.id == id)
}

/// Idempotent ledger reference for a claim; claiming twice credits
/// once because the wallet dedupes on (reason, reference).
pub fn claim_reference(day_key: &str, week_number: i64, mission: &MissionDef) -> String {
    if mission.weekly {
        format!("mission_week:{week_number}:{}", mission.id)
    } else {
        format!("mission:{day_key}:{}", mission.id)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MissionView {
    pub id: &'static str,
    pub title_fa: &'static str,
    pub target: i64,
    pub progress: i64,
    pub reward_shahi: i64,
    pub reward_ashrafi: i64,
    pub weekly: bool,
    pub done: bool,
    pub claimed: bool,
}

pub fn mission_view(
    mission: &MissionDef,
    daily: &MissionCounters,
    weekly: &MissionCounters,
    claimed: bool,
) -> MissionView {
    let counters = if mission.weekly { weekly } else { daily };
    let progress = counters.get(mission.metric).min(mission.target);
    MissionView {
        id: mission.id,
        title_fa: mission.title_fa,
        target: mission.target,
        progress,
        reward_shahi: mission.reward_shahi,
        reward_ashrafi: mission.reward_ashrafi,
        weekly: mission.weekly,
        done: progress >= mission.target,
        claimed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkin_plus_three_daily_plus_weekly_and_rotation() {
        for day in 20_000..20_014 {
            let ms = missions_for_day(day);
            assert_eq!(ms.len(), 5);
            assert_eq!(ms.iter().filter(|m| !m.weekly).count(), 4);
            assert!(ms[4].weekly);
        }
        // Special mission cycles through all four kinds.
        let specials: Vec<&str> = (0..4).map(|d| daily_missions(20_000 + d)[3].id).collect();
        assert_eq!(specials.len(), 4);
        assert!(specials.contains(&"invite1"));
    }

    #[test]
    fn reward_mix_mostly_ashrafi_shahi_capped() {
        // Owner 2026-12-28: mixed اشرفی+شاهی, free شاهی/day small
        // so شاهی sales are not killed.
        for day in 20_000..20_014 {
            let daily = daily_missions(day);
            let shahi: i64 = daily.iter().map(|m| m.reward_shahi).sum();
            let ashrafi: i64 = daily.iter().map(|m| m.reward_ashrafi).sum();
            assert!(shahi <= 45, "day {day}: {shahi} free shahi");
            assert_eq!(daily[0].id, "checkin");
            assert_eq!(daily[0].reward_shahi, 20);
            assert!(ashrafi >= 200, "day {day}: {ashrafi} ashrafi");
            assert!(daily[1..].iter().all(|m| m.reward_ashrafi > m.reward_shahi));
        }
        let weekly = weekly_mission();
        assert_eq!(weekly.reward_ashrafi, 300);
        assert_eq!(weekly.reward_shahi, 50);
    }

    #[test]
    fn tehran_day_and_week_boundaries() {
        // Unix for 2026-12-27T20:30:00Z = 2026-12-28 00:00 Tehran.
        let ts = 1_798_403_400;
        assert_eq!(tehran_day_number(ts), tehran_day_number(ts - 1) + 1);
        let day = tehran_day_number(ts);
        let week = week_day_numbers(day);
        assert_eq!(week.len(), 7);
        assert!(week.contains(&day));
        assert_eq!(tehran_week_number(week[0]), tehran_week_number(week[6]));
        assert_ne!(tehran_week_number(week[6] + 1), tehran_week_number(day));
    }

    #[test]
    fn progress_caps_at_target_and_claim_refs_differ() {
        let day = 20_001;
        let ms = missions_for_day(day);
        let daily = MissionCounters { played: 99, won: 1, ..Default::default() };
        let weekly = MissionCounters { played: 9, ..Default::default() };
        let v = mission_view(&ms[0], &daily, &weekly, false);
        assert!(v.done);
        assert_eq!(v.progress, v.target);
        let w = mission_view(&ms[4], &daily, &weekly, false);
        assert_eq!(w.progress, 9);
        assert!(!w.done);
        assert_ne!(
            claim_reference("2026-12-28", 100, &ms[0]),
            claim_reference("2026-12-29", 100, &ms[0])
        );
        assert_eq!(
            claim_reference("2026-12-28", 100, &ms[4]),
            claim_reference("2027-01-01", 100, &ms[4])
        );
    }
}
