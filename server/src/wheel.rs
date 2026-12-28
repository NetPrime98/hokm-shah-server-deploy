//! چرخ شانس روزانه (daily lucky wheel, owner 2026-12-28:
//! «بسازش» — to grow rewarded-ad views; same day: prizes must
//! ROTATE daily, not always شاهی/اشرفی). One free spin per
//! Tehran day, up to three more by watching a rewarded video.
//! The result is chosen HERE on the server with fixed weights;
//! the client only animates to the segment it is told.
//!
//! Rotation: the 8 segments are a deterministic function of the
//! Tehran day_key (hash of the date picks amounts/items, the day
//! ordinal rotates the pool order and the temp-item kind), so
//! every user sees the SAME wheel on a given day and a different
//! wheel the next day. Segment kinds: ashrafi, shahi, xp,
//! entry_ticket, temp_frame, temp_table, temp_deck, perm_frame,
//! jackpot.
//!
//! Economy (owner: «کسی از ما دیگه شاهی نمیخره»): mostly اشرفی /
//! XP / a 24h cosmetic / an entry ticket, a little شاهی, one
//! rare ۵۰۰ شاهی jackpot (weight 1 every day) and, only on
//! ~1 day in 7, a permanent frame at weight 1 instead of the
//! big اشرفی/شاهی slot. Expected شاهی per spin stays < 15 on
//! EVERY day variant (jackpot included; unit-tested over a
//! year of day_keys), so even four spins a day stay small next
//! to purchase/invite.

use serde::{Deserialize, Serialize};

pub const FREE_SPINS_PER_DAY: i64 = 1;
pub const AD_SPINS_PER_DAY: i64 = 3;
pub const MAX_SPINS_PER_DAY: i64 = FREE_SPINS_PER_DAY + AD_SPINS_PER_DAY;
/// Temp frame/table/deck prizes last this long from the spin.
pub const TEMP_DURATION_HOURS: i64 = 24;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WheelSegment {
    pub index: i64,
    /// ashrafi | shahi | xp | entry_ticket | temp_frame |
    /// temp_table | temp_deck | perm_frame | jackpot
    pub kind: String,
    pub label_fa: String,
    pub reward_shahi: i64,
    pub reward_ashrafi: i64,
    pub reward_xp: i64,
    /// Catalog item id for temp_*/perm_frame, else null. Real
    /// ids from the shop catalog seed (repo::DEFAULT_CATALOG /
    /// migrations 0011+0017) so inventory/shop rendering works.
    pub item_id: Option<String>,
    /// 24 for temp_* prizes, 0 otherwise.
    pub duration_hours: i64,
    /// Weight out of 100.
    pub weight: i64,
}

fn seg(
    kind: &str,
    label_fa: String,
    reward_shahi: i64,
    reward_ashrafi: i64,
    reward_xp: i64,
    item_id: Option<&str>,
    duration_hours: i64,
    weight: i64,
) -> WheelSegment {
    WheelSegment {
        index: 0, // assigned after rotation
        kind: kind.to_string(),
        label_fa,
        reward_shahi,
        reward_ashrafi,
        reward_xp,
        item_id: item_id.map(str::to_string),
        duration_hours,
        weight,
    }
}

/// Persian digits for labels (۵۰ اشرفی), like the rest of the app.
fn fa(n: i64) -> String {
    n.to_string()
        .chars()
        .map(|c| match c {
            '0'..='9' => char::from_u32('۰' as u32 + (c as u32 - '0' as u32)).unwrap(),
            _ => c,
        })
        .collect()
}

/// (item_id, name_fa) pools — ids/names copied from the catalog
/// seed (repo::DEFAULT_CATALOG, migrations 0011/0017).
const TEMP_FRAMES: [(&str, &str); 5] = [
    ("frame_gold", "قاب طلایی"),
    ("frame_jeweled", "قاب جواهرنشان"),
    ("frame_anim_wave", "قاب متحرک موج فیروزه"),
    ("frame_anim_gold", "قاب متحرک برق طلا"),
    ("frame_anim_fire", "قاب متحرک شعله آتش"),
];
const TEMP_TABLES: [(&str, &str); 5] = [
    ("table_isfahan_tile", "میز کاشی اصفهان"),
    ("table_red_carpet", "میز فرش قرمز"),
    ("table_royal_night", "میز شب سلطنتی"),
    ("table_hybrid_yalda", "میز یلدا"),
    ("table_hybrid_nowruz", "میز نوروز"),
];
const TEMP_DECKS: [(&str, &str); 5] = [
    ("deck_achaemenid", "دسته هخامنشی"),
    ("deck_sassanid", "دسته ساسانی"),
    ("deck_pahlavi", "دسته پهلوی"),
    ("deck_simorgh", "دسته سیمرغ و شب"),
    ("deck_kilim", "دسته گلیم قشقایی"),
];
const PERM_FRAMES: [(&str, &str); 4] = [
    ("frame_gold", "قاب طلایی"),
    ("frame_jeweled", "قاب جواهرنشان"),
    ("frame_anim_wave", "قاب متحرک موج فیروزه"),
    ("frame_anim_simorgh", "قاب متحرک بال سیمرغ"),
];

/// FNV-1a over the day_key, finished with splitmix64 so nearby
/// dates land far apart. Deterministic across processes/servers
/// (no RandomState), which is what makes the wheel identical
/// for every user and on both servers that day.
fn day_seed(day_key: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in day_key.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut z = h.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Day ordinal (days since epoch) parsed from "YYYY-MM-DD";
/// drives the guaranteed-daily rotation (order + temp kind).
/// Unparseable keys fall back to the hash so output stays sane.
fn day_ordinal(day_key: &str) -> i64 {
    let parts: Vec<i64> = day_key
        .split('-')
        .filter_map(|p| p.parse::<i64>().ok())
        .collect();
    if parts.len() != 3 {
        return (day_seed(day_key) % 100_000) as i64;
    }
    // days-from-civil (Howard Hinnant), inverse of tehran_day_key.
    let (y, m, d) = (parts[0], parts[1], parts[2]);
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9).rem_euclid(12);
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The 8 segments for one Tehran day, in wheel order (client
/// renders the same order). Weights always sum to 100.
///
/// Slots (pre-rotation): small اشرفی, medium اشرفی, XP, small
/// شاهی, temp cosmetic (frame/table/deck rotating), entry
/// ticket, big اشرفی-or-شاهی (or a permanent frame ~1 day in
/// 7), jackpot ۵۰۰ شاهی. The whole pool is then rotated by
/// day_ordinal % 8 so the layout visibly changes every day.
pub fn segments_for_day(day_key: &str) -> Vec<WheelSegment> {
    let seed = day_seed(day_key);
    let ordinal = day_ordinal(day_key);
    let pick = |shift: u32, n: u64| ((seed >> shift) % n) as usize;

    let ashrafi_med = [100, 150][pick(0, 2)];
    let xp = [20, 30, 50][pick(4, 3)];
    let shahi_small = [10, 15, 20][pick(8, 3)];
    // Temp cosmetic: kind rotates by day (frame -> table ->
    // deck), item by hash.
    let (temp_kind, (temp_id, temp_name)) = match ordinal.rem_euclid(3) {
        0 => ("temp_frame", TEMP_FRAMES[pick(12, TEMP_FRAMES.len() as u64)]),
        1 => ("temp_table", TEMP_TABLES[pick(12, TEMP_TABLES.len() as u64)]),
        _ => ("temp_deck", TEMP_DECKS[pick(12, TEMP_DECKS.len() as u64)]),
    };
    // Big slot: permanent frame only ~1 day in 7 (weight 1,
    // the freed weight goes to small اشرفی); otherwise big
    // اشرفی or ۵۰ شاهی alternating by hash.
    let perm_day = seed % 7 == 0;
    let (big, small_ashrafi_weight) = if perm_day {
        let (id, name) = PERM_FRAMES[pick(20, PERM_FRAMES.len() as u64)];
        (
            seg("perm_frame", format!("{name} دائمی"), 0, 0, 0, Some(id), 0, 1),
            36,
        )
    } else if seed & (1 << 20) == 0 {
        (
            seg("ashrafi", format!("{} اشرفی", fa(250)), 0, 250, 0, None, 0, 5),
            32,
        )
    } else {
        (
            seg("shahi", format!("{} شاهی", fa(50)), 50, 0, 0, None, 0, 5),
            32,
        )
    };

    let mut pool = vec![
        seg(
            "ashrafi",
            format!("{} اشرفی", fa(50)),
            0,
            50,
            0,
            None,
            0,
            small_ashrafi_weight,
        ),
        seg(
            "ashrafi",
            format!("{} اشرفی", fa(ashrafi_med)),
            0,
            ashrafi_med,
            0,
            None,
            0,
            21,
        ),
        seg("xp", format!("{} تجربه", fa(xp)), 0, 0, xp, None, 0, 15),
        seg(
            "shahi",
            format!("{} شاهی", fa(shahi_small)),
            shahi_small,
            0,
            0,
            None,
            0,
            12,
        ),
        seg(
            temp_kind,
            format!("{temp_name} ({} ساعت)", fa(TEMP_DURATION_HOURS)),
            0,
            0,
            0,
            Some(temp_id),
            TEMP_DURATION_HOURS,
            10,
        ),
        seg(
            "entry_ticket",
            "بلیط ورود رایگان".to_string(),
            0,
            0,
            0,
            None,
            0,
            4,
        ),
        big,
        seg(
            "jackpot",
            format!("جایزه بزرگ {} شاهی", fa(500)),
            500,
            0,
            0,
            None,
            0,
            1,
        ),
    ];
    pool.rotate_left(ordinal.rem_euclid(8) as usize);
    for (i, s) in pool.iter_mut().enumerate() {
        s.index = i as i64;
    }
    pool
}

/// Pick a segment of `day_key`'s wheel for a roll in 0..100
/// (server rolls; pure so the weights are unit-testable).
pub fn segment_for_roll(day_key: &str, roll: i64) -> WheelSegment {
    let segments = segments_for_day(day_key);
    let mut acc = 0;
    for seg in &segments {
        acc += seg.weight;
        if roll < acc {
            return seg.clone();
        }
    }
    segments[segments.len() - 1].clone()
}

pub fn roll_segment(day_key: &str) -> WheelSegment {
    use rand::Rng;
    segment_for_roll(day_key, rand::thread_rng().gen_range(0..100))
}

/// One recorded spin (server-authoritative claim). `kind` is the
/// spin kind ("free" | "ad"); the PRIZE is `prize_kind` etc.
/// Prize fields carry serde defaults so rows/records written by
/// the pre-rotation server (and old internal-sync payloads)
/// still deserialize; such a record is a plain شاهی/اشرفی prize.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WheelSpinRecord {
    pub user_id: uuid::Uuid,
    pub day: String,
    pub spin_index: i64,
    /// "free" | "ad"
    pub kind: String,
    pub segment: i64,
    pub reward_shahi: i64,
    pub reward_ashrafi: i64,
    /// Prize kind (see WheelSegment::kind); "" on old records.
    #[serde(default)]
    pub prize_kind: String,
    #[serde(default)]
    pub label_fa: String,
    #[serde(default)]
    pub reward_xp: i64,
    #[serde(default)]
    pub item_id: Option<String>,
    #[serde(default)]
    pub duration_hours: i64,
    /// Unix seconds when a temp_* prize expires (spin time +
    /// duration); fixed at record time so a retry returns the
    /// same expiry and never extends the grant.
    #[serde(default)]
    pub expires_at: Option<i64>,
    /// Idempotent reference: wheel:{day}:{request_id}
    pub reference: String,
    pub created_at: i64,
}

impl WheelSpinRecord {
    /// Effective prize kind, deriving it for pre-rotation rows.
    pub fn effective_prize_kind(&self) -> &str {
        if !self.prize_kind.is_empty() {
            &self.prize_kind
        } else if self.reward_shahi >= 500 {
            "jackpot"
        } else if self.reward_shahi > 0 {
            "shahi"
        } else {
            "ashrafi"
        }
    }
}

/// Display label for a recorded spin; pre-rotation records
/// have no stored label, so derive one from the amounts.
pub fn record_label(record: &WheelSpinRecord) -> String {
    if !record.label_fa.is_empty() {
        record.label_fa.clone()
    } else if record.reward_shahi > 0 {
        format!("{} شاهی", fa(record.reward_shahi))
    } else {
        format!("{} اشرفی", fa(record.reward_ashrafi))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WheelStateView {
    pub day: String,
    pub spins_used: i64,
    pub free_available: bool,
    pub ad_spins_left: i64,
    pub segments: Vec<WheelSegment>,
}

pub fn state_view(day: &str, spins: &[WheelSpinRecord]) -> WheelStateView {
    let used = spins.len() as i64;
    let ad_used = spins.iter().filter(|s| s.kind == "ad").count() as i64;
    WheelStateView {
        day: day.to_string(),
        spins_used: used,
        free_available: used < FREE_SPINS_PER_DAY,
        ad_spins_left: (AD_SPINS_PER_DAY - ad_used).max(0),
        segments: segments_for_day(day),
    }
}

/// What kind the next spin is, or None when today's spins are
/// used up. First spin is free; the rest need a rewarded video.
pub fn next_spin_kind(spins: &[WheelSpinRecord]) -> Option<&'static str> {
    let used = spins.len() as i64;
    if used >= MAX_SPINS_PER_DAY {
        None
    } else if used < FREE_SPINS_PER_DAY {
        Some("free")
    } else {
        Some("ad")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Day keys for `n` consecutive days starting 2026-12-28
    /// (civil-from-days, same algorithm as tehran_day_key).
    fn day_keys(n: i64) -> Vec<String> {
        let start = day_ordinal("2026-12-28");
        (0..n)
            .map(|i| {
                let z = start + i + 719_468;
                let era = z.div_euclid(146_097);
                let doe = z.rem_euclid(146_097);
                let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
                let y = yoe + era * 400;
                let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
                let mp = (5 * doy + 2) / 153;
                let d = doy - (153 * mp + 2) / 5 + 1;
                let m = if mp < 10 { mp + 3 } else { mp - 9 };
                let y = if m <= 2 { y + 1 } else { y };
                format!("{y:04}-{m:02}-{d:02}")
            })
            .collect()
    }

    #[test]
    fn rotation_deterministic_same_day_differs_next_day() {
        for day in day_keys(60) {
            // Same day_key -> identical wheel, every call/user.
            assert_eq!(segments_for_day(&day), segments_for_day(&day));
        }
        let days = day_keys(60);
        for pair in days.windows(2) {
            assert_ne!(
                segments_for_day(&pair[0]),
                segments_for_day(&pair[1]),
                "wheel must change {} -> {}",
                pair[0],
                pair[1]
            );
        }
        // Not just order: over a month the prize SET (kinds +
        // amounts + items) itself takes several distinct forms.
        let mut sets: Vec<String> = days[..30]
            .iter()
            .map(|d| {
                let mut parts: Vec<String> = segments_for_day(d)
                    .iter()
                    .map(|s| {
                        format!(
                            "{}:{}:{}:{}:{:?}",
                            s.kind, s.reward_shahi, s.reward_ashrafi, s.reward_xp, s.item_id
                        )
                    })
                    .collect();
                parts.sort();
                parts.join("|")
            })
            .collect();
        sets.sort();
        sets.dedup();
        assert!(sets.len() >= 10, "only {} distinct prize sets", sets.len());
    }

    #[test]
    fn weights_ev_and_rarity_every_day_of_a_year() {
        let mut perm_days = 0;
        let mut temp_kinds = std::collections::HashSet::new();
        for day in day_keys(365) {
            let segments = segments_for_day(&day);
            assert_eq!(segments.len(), 8, "{day}");
            assert_eq!(segments.iter().map(|s| s.weight).sum::<i64>(), 100, "{day}");
            for (i, s) in segments.iter().enumerate() {
                assert_eq!(s.index, i as i64);
            }
            // Jackpot ۵۰۰ every day at ~1%.
            let jackpot: Vec<_> = segments.iter().filter(|s| s.kind == "jackpot").collect();
            assert_eq!(jackpot.len(), 1, "{day}");
            assert_eq!(jackpot[0].reward_shahi, 500);
            assert_eq!(jackpot[0].weight, 1);
            // Perm frame: only some days, never above 1%.
            let perm: Vec<_> = segments.iter().filter(|s| s.kind == "perm_frame").collect();
            assert!(perm.len() <= 1, "{day}");
            if let Some(p) = perm.first() {
                perm_days += 1;
                assert!(p.weight <= 1, "{day}");
                assert!(p.item_id.as_deref().unwrap_or("").starts_with("frame_"));
            }
            // XP, ticket and a temp cosmetic are always in rotation.
            assert!(segments.iter().any(|s| s.kind == "xp" && s.reward_xp > 0), "{day}");
            assert!(segments.iter().any(|s| s.kind == "entry_ticket"), "{day}");
            let temp: Vec<_> = segments
                .iter()
                .filter(|s| s.kind.starts_with("temp_"))
                .collect();
            assert_eq!(temp.len(), 1, "{day}");
            assert_eq!(temp[0].duration_hours, TEMP_DURATION_HOURS);
            assert!(temp[0].item_id.is_some());
            temp_kinds.insert(temp[0].kind.clone());
            // Expected شاهی per spin (jackpot included) < 15.
            let ev_shahi: f64 = segments
                .iter()
                .map(|s| s.reward_shahi as f64 * s.weight as f64 / 100.0)
                .sum();
            assert!(ev_shahi > 3.0 && ev_shahi < 15.0, "{day} ev {ev_shahi}");
        }
        // Perm frame is occasional, temp kinds all rotate in.
        assert!(perm_days > 10 && perm_days < 120, "perm days {perm_days}");
        assert_eq!(temp_kinds.len(), 3, "{temp_kinds:?}");
    }

    #[test]
    fn temp_and_perm_items_are_real_catalog_ids() {
        // Every item the wheel can grant exists in the catalog
        // seed, with the kind matching the catalog type prefix.
        let catalog: Vec<String> = crate::repo::default_catalog()
            .into_iter()
            .map(|i| i.id)
            .collect();
        for day in day_keys(365) {
            for s in segments_for_day(&day) {
                if let Some(item) = &s.item_id {
                    assert!(catalog.contains(item), "{day} unknown item {item}");
                    let prefix = match s.kind.as_str() {
                        "temp_frame" | "perm_frame" => "frame_",
                        "temp_table" => "table_",
                        "temp_deck" => "deck_",
                        other => panic!("item on non-item kind {other}"),
                    };
                    assert!(item.starts_with(prefix), "{day} {item} for {}", s.kind);
                }
            }
        }
    }

    #[test]
    fn roll_boundaries_match_weights() {
        for day in day_keys(14) {
            let segments = segments_for_day(&day);
            for seg in &segments {
                let n = (0..100)
                    .filter(|r| segment_for_roll(&day, *r).index == seg.index)
                    .count();
                assert_eq!(n as i64, seg.weight, "{day} segment {}", seg.index);
            }
        }
    }

    #[test]
    fn old_record_json_still_deserializes() {
        // Pre-rotation row / old internal-sync payload: no prize
        // fields at all.
        let old = serde_json::json!({
            "user_id": uuid::Uuid::nil(), "day": "2026-12-28",
            "spin_index": 0, "kind": "free", "segment": 2,
            "reward_shahi": 10, "reward_ashrafi": 0,
            "reference": "wheel:2026-12-28:x", "created_at": 0,
        });
        let rec: WheelSpinRecord = serde_json::from_value(old).unwrap();
        assert_eq!(rec.prize_kind, "");
        assert_eq!(rec.reward_xp, 0);
        assert_eq!(rec.item_id, None);
        assert_eq!(rec.expires_at, None);
        assert_eq!(rec.effective_prize_kind(), "shahi");
    }

    fn spin(kind: &str, index: i64) -> WheelSpinRecord {
        WheelSpinRecord {
            user_id: uuid::Uuid::nil(),
            day: "2026-12-28".into(),
            spin_index: index,
            kind: kind.into(),
            segment: 0,
            reward_shahi: 0,
            reward_ashrafi: 50,
            prize_kind: "ashrafi".into(),
            label_fa: "۵۰ اشرفی".into(),
            reward_xp: 0,
            item_id: None,
            duration_hours: 0,
            expires_at: None,
            reference: format!("wheel:2026-12-28:{index}"),
            created_at: 0,
        }
    }

    #[test]
    fn daily_limits_free_then_three_ads() {
        let mut spins = vec![];
        assert_eq!(next_spin_kind(&spins), Some("free"));
        assert!(state_view("2026-12-28", &spins).free_available);
        spins.push(spin("free", 0));
        assert_eq!(next_spin_kind(&spins), Some("ad"));
        assert!(!state_view("2026-12-28", &spins).free_available);
        assert_eq!(state_view("2026-12-28", &spins).ad_spins_left, 3);
        for i in 1..4 {
            spins.push(spin("ad", i));
        }
        assert_eq!(next_spin_kind(&spins), None);
        assert_eq!(state_view("2026-12-28", &spins).ad_spins_left, 0);
        assert_eq!(state_view("2026-12-28", &spins).spins_used, 4);
        assert_eq!(state_view("2026-12-28", &spins).segments.len(), 8);
    }
}
