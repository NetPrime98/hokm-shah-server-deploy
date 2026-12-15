//! Fixed online-bot personas (owner 2026-12-16): ~50 recurring
//! players with a stable English username, avatar, level and
//! rating, so a real user who finds no humans online still feels
//! they are playing against regular online players. The same
//! personas appear across Hokm, Shelem and Haft va Chahar, in
//! 2- and 4-player rooms, in the public lobby chat and in the
//! half-filled seeded rooms. Personas are NOT accounts: they pay
//! no entry, win no شاهی, never change the real online count,
//! and a real human always takes precedence over a persona seat.

/// One recurring online player persona.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Persona {
    pub username: &'static str,
    pub avatar_id: i64,
    pub level: i64,
    pub rating: i64,
    /// Typical think time before playing a card (ms); jittered
    /// per move so it never looks metronomic.
    pub base_delay_ms: u64,
    /// Chance (per mille) of a small human mistake instead of
    /// the engine bot's best move; lower level = more mistakes.
    pub mistake_permille: u32,
    /// Chance (per mille) of کری‌خوانی after its own move.
    pub kri_permille: u32,
}

const fn p(
    username: &'static str,
    avatar_id: i64,
    level: i64,
    rating: i64,
    base_delay_ms: u64,
    mistake_permille: u32,
    kri_permille: u32,
) -> Persona {
    Persona {
        username,
        avatar_id,
        level,
        rating,
        base_delay_ms,
        mistake_permille,
        kri_permille,
    }
}

/// The fixed roster. Levels 1..=12, ratings around the human
/// scale (start 1000), avatar ids match the app's 12 avatars.
pub const PERSONAS: &[Persona] = &[
    p("reza_king", 3, 6, 1420, 1400, 40, 90),
    p("sara_shah", 2, 5, 1310, 1100, 60, 120),
    p("maryam_7", 6, 4, 1245, 1700, 90, 70),
    p("ali_hokm", 4, 7, 1510, 900, 30, 60),
    p("nima_pro", 9, 8, 1605, 800, 25, 110),
    p("zahra_m", 8, 3, 1160, 1900, 130, 50),
    p("amir_ace", 11, 9, 1715, 750, 18, 80),
    p("fatemeh_s", 10, 5, 1335, 1500, 55, 40),
    p("hossein77", 1, 4, 1210, 1300, 95, 130),
    p("negar_n", 2, 6, 1445, 1000, 45, 100),
    p("babak_b", 3, 2, 1095, 2100, 170, 60),
    p("elham_e", 6, 7, 1540, 950, 32, 75),
    p("milad_m2", 4, 3, 1180, 1600, 120, 45),
    p("shirin_sh", 8, 8, 1630, 850, 22, 95),
    p("omid_omid", 9, 5, 1290, 1800, 65, 55),
    p("parisa_p", 10, 4, 1225, 1200, 85, 140),
    p("kian_kian", 11, 10, 1810, 700, 12, 65),
    p("mona_mn", 2, 2, 1070, 2000, 180, 85),
    p("arash_a1", 1, 6, 1405, 1150, 50, 70),
    p("darya_d", 6, 9, 1735, 780, 16, 105),
    p("saman_s", 3, 5, 1355, 1450, 58, 35),
    p("tara_tara", 8, 3, 1145, 1750, 140, 115),
    p("vahid_v", 4, 7, 1490, 980, 35, 50),
    p("leila_l", 10, 6, 1460, 1050, 42, 90),
    p("peyman_p9", 9, 4, 1200, 1550, 100, 60),
    p("roya_r", 2, 8, 1585, 880, 28, 125),
    p("farhad_f", 11, 5, 1320, 1650, 62, 40),
    p("anahita_a", 6, 10, 1845, 720, 10, 70),
    p("behnam_b7", 1, 3, 1125, 1850, 150, 95),
    p("setareh_s", 8, 5, 1365, 1250, 52, 80),
    p("pouria_p", 3, 6, 1430, 1080, 48, 55),
    p("golsa_g", 10, 4, 1235, 1480, 88, 110),
    p("shayan_sh", 4, 8, 1615, 830, 24, 65),
    p("mahsa_m3", 2, 7, 1525, 920, 33, 85),
    p("erfan_e", 9, 2, 1055, 2200, 190, 45),
    p("niloufar_n", 6, 6, 1410, 1180, 46, 100),
    p("rasool_r", 11, 5, 1305, 1380, 66, 30),
    p("yasaman_y", 8, 9, 1690, 760, 20, 90),
    p("tirdad_t", 1, 4, 1195, 1520, 98, 70),
    p("sogand_s", 10, 3, 1155, 1680, 135, 120),
    p("mehrdad_m", 3, 7, 1505, 940, 36, 50),
    p("ava_ava", 2, 5, 1345, 1120, 57, 105),
    p("soroush_s8", 4, 9, 1755, 740, 15, 60),
    p("kimia_k", 6, 4, 1215, 1420, 92, 75),
    p("navid_n", 9, 6, 1450, 1020, 44, 85),
    p("hasti_h", 8, 2, 1085, 2050, 175, 65),
    p("bardia_b", 11, 8, 1640, 860, 26, 45),
    p("melika_m", 10, 7, 1555, 960, 31, 95),
    p("aryan_ar", 1, 5, 1280, 1580, 68, 55),
    p("donya_d2", 2, 11, 1910, 680, 8, 80),
];

pub fn persona(index: usize) -> &'static Persona {
    &PERSONAS[index % PERSONAS.len()]
}

/// Stable pseudo user id for a persona (lobby chat/invites).
/// Derived from the username so it is the same across restarts;
/// never collides with a real account id in practice and is
/// never inserted into the online-users registry, so the real
/// online count stays truthful.
pub fn persona_user_id(index: usize) -> uuid::Uuid {
    let name = persona(index).username.as_bytes();
    let mut bytes = [0u8; 16];
    let mut h: u64 = 0xcbf29ce484222325;
    for (i, slot) in bytes.iter_mut().enumerate() {
        for b in name {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^= i as u64;
        h = h.wrapping_mul(0x100000001b3);
        *slot = (h >> 32) as u8;
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes)
}

fn hash64(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51afd7ed558ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ceb9fe1a85ec53);
    x ^ (x >> 33)
}

/// Picks `count` distinct personas near `target_level`
/// (same-level feel), deterministic for a given seed so a room
/// keeps its players, rotating across rooms by seed.
pub fn pick_personas(seed: u64, count: usize, target_level: i64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..PERSONAS.len()).collect();
    let now = now_unix();
    order.sort_by_key(|&i| {
        let level_gap = (PERSONAS[i].level - target_level).abs() as u64;
        // Currently-online personas first (rotating presence),
        // then near-level, seed-shuffled inside the band.
        (
            !is_online(i, now),
            level_gap.min(2),
            hash64(seed ^ (i as u64).wrapping_mul(0x9e3779b97f4a7c15)),
        )
    });
    order.truncate(count.min(PERSONAS.len()));
    order
}

/// Human think time for one move: persona base speed jittered
/// 0.6x..1.9x, occasionally a longer "thinking" pause.
pub fn think_delay_ms(index: usize, move_no: u64) -> u64 {
    let base = persona(index).base_delay_ms;
    let h = hash64((index as u64) << 32 | move_no.wrapping_mul(0x2545f4914f6cdd1d));
    let pct = 60 + (h % 130); // 60..=189 %
    let mut delay = base * pct / 100;
    if h % 17 == 0 {
        delay += 1800 + (h % 2200); // rare long think
    }
    delay.clamp(450, 6500)
}

/// Deterministic per-move roll for mistakes / کری.
pub fn roll_permille(index: usize, move_no: u64, salt: u64) -> u32 {
    (hash64(((index as u64) << 40) ^ move_no.wrapping_mul(0x9e3779b97f4a7c15) ^ salt) % 1000)
        as u32
}

/// Natural lobby lines personas occasionally post (colloquial,
/// profanity-free; still passed through the chat filter).
pub const LOBBY_LINES: &[&str] = &[
    "سلام بچه‌ها، کی حکم می‌زنه؟",
    "یه دست شلم بزنیم؟",
    "من هستم، میز بسازید بیام",
    "دیروز یه حاکم‌کوت زدم، هنوز دارم کیف می‌کنم 😎",
    "کی هفت‌وچهار بلده؟ بیاد بازی",
    "تازه اومدم، یه میز خالی هست؟",
    "حکم چهارنفره کی میاد؟",
    "یار خوب می‌خوام، کسی هست؟",
    "این دست آخری خیلی نزدیک بود 😅",
    "سلام، بازی سریع کی می‌زنه؟",
    "من نیم ساعت هستم، هرکی خواست دعوت بفرسته",
    "شلم‌بازا کجان؟",
    "آس حکم دست کی بود؟ قایمش کرده بود 😂",
    "یکی بیاد یارم بشه، تنهایی نمی‌شه",
    "سور زدم دست قبل، دلم خنک شد",
    "حاکم شدم ولی حکمم ضعیف بود، کوت شدیم 😅",
    "کیا اهل شلمن؟ اعلام بالا می‌خوام",
    "دست آخر رو باختم، جبران می‌کنم",
    "بچه‌ها میز ۵۰تایی بزنیم یا ۲۰۰تایی؟",
    "من تازه سطحم رفت بالا، بیاید ببینم کی حریفمه 😏",
    "هفت‌وچهار سوراش خیلی حال می‌ده",
    "کسی هست دو نفره حکم بزنیم؟",
    "یارم آسش رو نگه داشت تا آخر، آفرین بهش 👏",
    "سلام سلام، چه خبرا؟ بازی هست؟",
    "امروز شانس ندارم، هر دستی می‌بازم",
    "یه میز ساختم، بیاید دیگه منتظرم",
    "حکم رو باید برید، وگرنه دست می‌ره",
    "شلم اعلام کردم ۱۳۰، دعا کنید بگیرمش 😬",
    "کی میاد یه دست سریع بزنیم بریم؟",
    "دست قبل حاکم‌کوت خوردیم، هنوز داغم",
    "بازیکنای قدیمی کجان؟ دلم تنگ شده برا یه دست حسابی",
    "من اومدم، کی دعوت می‌فرسته؟",
    "سور پشت سور، امروز روز منه 🔥",
    "اگه یارم خوب بازی کنه این دست مال ماست",
    "چرا هیچ‌کس شلم نمی‌زنه؟ ترسیدید؟ 😂",
    "یه دست حکم بزنیم، بعدش می‌رم",
];

/// Short natural reply to a real user's lobby message, matched
/// to what they said (owner 2026-12-16). Colloquial Persian,
/// game terms, varied so it never sounds canned.
pub fn reply_for(text: &str, seed: u64) -> &'static str {
    let pick = |options: &[&'static str]| options[(seed as usize) % options.len()];
    if text.contains("سلام") || text.contains("درود") {
        pick(&["سلام! بیا یه دست بزنیم", "سلام رفیق، بازی هست؟", "سلام! من هستم، میز بساز"])
    } else if text.contains("شلم") {
        pick(&["شلم؟ من هستم، دعوت بفرست", "بیا شلم بزنیم، اعلامت چنده؟ 😏", "شلم‌بازم، بیا"])
    } else if text.contains("هفت") || text.contains("سور") {
        pick(&["هفت‌وچهار منم میام", "سور می‌زنم حواست باشه 😎", "بیا هفت‌وچهار، میز بساز"])
    } else if text.contains("حکم") || text.contains("حاکم") || text.contains("کوت") {
        pick(&["حکم من هستم، بیا", "حاکم‌کوتت می‌کنم صبر کن 😂", "بیا حکم بزنیم، یارم شو"])
    } else if text.contains("یار") || text.contains("دعوت") || text.contains("میز") || text.contains("بازی") {
        pick(&["من هستم، دعوت بفرست بیام", "بیا من یارتم", "میز بساز، اومدم"])
    } else if text.contains("بردم") || text.contains("برنده") {
        pick(&["آفرین 👏 دست بعدی من می‌برم", "شانس آوردی، بیا دوباره", "ایول، حریفت منم"])
    } else if text.contains("باختم") || text.contains("باخت") {
        pick(&["اشکال نداره، دست بعدی جبران می‌کنی", "بیا با من بازی کن، می‌بریم", "منم امروز همش می‌بازم 😅"])
    } else {
        pick(&["آره موافقم", "بیا یه دست بزنیم ببینیم", "من هستم، بازی کنیم؟", "حله، دعوت بفرست"])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn roster_is_fifty_unique_english_usernames() {
        assert_eq!(PERSONAS.len(), 50);
        let names: HashSet<_> = PERSONAS.iter().map(|p| p.username).collect();
        assert_eq!(names.len(), 50);
        for p in PERSONAS {
            assert!(p.username.len() >= 3 && p.username.len() <= 20);
            assert!(p
                .username
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
            assert!((1..=12).contains(&p.avatar_id));
            assert!(p.level >= 1 && p.rating >= 1000);
        }
    }

    #[test]
    fn picks_are_distinct_and_near_level() {
        let picked = pick_personas(42, 3, 5);
        assert_eq!(picked.len(), 3);
        let uniq: HashSet<_> = picked.iter().collect();
        assert_eq!(uniq.len(), 3);
        for i in picked {
            assert!((PERSONAS[i].level - 5).abs() <= 2);
        }
        // Same seed, same players (a room keeps its people).
        assert_eq!(pick_personas(42, 3, 5), pick_personas(42, 3, 5));
    }

    #[test]
    fn think_delay_varies_and_stays_human() {
        let delays: HashSet<_> = (0..40).map(|m| think_delay_ms(3, m)).collect();
        assert!(delays.len() > 20, "delay must not be metronomic");
        assert!(delays.iter().all(|d| (450..=6500).contains(d)));
    }
}

/// Rotating presence (owner 2026-12-16): every persona has its
/// own online hours, comes and goes during the day, and the 50
/// are never all online at once. Deterministic from the clock
/// so every server agrees who is around right now.
pub fn is_online(index: usize, unix: i64) -> bool {
    // Two daily windows per persona, start/length from its hash.
    let day = unix.div_euclid(86_400);
    let minute = unix.rem_euclid(86_400) / 60;
    for window in 0..2u64 {
        let h = hash64(
            (index as u64).wrapping_mul(0x9e3779b97f4a7c15)
                ^ (day as u64).wrapping_mul(0x2545f4914f6cdd1d)
                ^ window.wrapping_mul(0x165667919e3779f9),
        );
        let start = (h % 1320) as i64; // 00:00..22:00
        let len = 80 + (h >> 16) % 130; // 1.3h..3.5h
        if minute >= start && minute < start + len as i64 {
            return true;
        }
    }
    false
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Personas present right now (typically a believable handful,
/// never the whole roster).
pub fn online_personas(unix: i64) -> Vec<usize> {
    (0..PERSONAS.len()).filter(|&i| is_online(i, unix)).collect()
}

#[cfg(test)]
mod presence_tests {
    use super::*;

    #[test]
    fn presence_rotates_and_is_never_everyone() {
        let mut counts = Vec::new();
        for hour in 0..24 {
            let unix = 1_797_000_000 + hour * 3600;
            counts.push(online_personas(unix).len());
        }
        assert!(counts.iter().all(|c| *c >= 2 && *c <= 22), "{counts:?}");
        assert!(counts.iter().max() != counts.iter().min(), "count must move: {counts:?}");
        // A given persona is offline at some hour of the day.
        assert!((0..24).any(|h| !is_online(0, 1_797_000_000 + h * 3600)));
        assert!((0..24).any(|h| is_online(0, 1_797_000_000 + h * 3600)));
    }
}

/// League progression (owner 2026-12-16): a persona's rating
/// drifts slowly and naturally with its (bot-vs-bot) results —
/// a bounded random walk in 6-hour steps, stronger personas
/// trending a little higher. No sudden jumps, nobody parked at
/// the top forever, and a real player who keeps winning passes
/// them. Deterministic from the clock, same on both servers.
pub fn rating_now(index: usize, unix: i64) -> i64 {
    let base = persona(index).rating;
    let step = unix.div_euclid(6 * 3600);
    // Smooth walk: sum of the last few step nudges, each -14..+14
    // with a slight upward bias for higher-level personas.
    let mut drift = 0i64;
    for back in 0..8i64 {
        let h = hash64(
            (index as u64).wrapping_mul(0x9e3779b97f4a7c15)
                ^ ((step - back) as u64).wrapping_mul(0x2545f4914f6cdd1d),
        );
        drift += (h % 29) as i64 - 14 + (persona(index).level - 5) / 2;
    }
    (base + drift).clamp(950, 2050)
}

/// Plausible win/loss record that grows slowly with time and
/// fits the persona's level (stronger = better ratio).
pub fn record_now(index: usize, unix: i64) -> (i64, i64) {
    let p = persona(index);
    let days = (unix.div_euclid(86_400) % 365).max(0);
    let games = 120 + p.level * 37 + days * (2 + p.level / 3);
    let win_pct = 44 + p.level * 2; // 46%..66%
    let wins = games * win_pct / 100;
    (wins, games - wins)
}

#[cfg(test)]
mod league_tests {
    use super::*;

    #[test]
    fn rating_drifts_slowly_without_jumps() {
        for idx in [0usize, 7, 25, 49] {
            let mut prev = rating_now(idx, 1_797_000_000);
            for step in 1..40 {
                let now = rating_now(idx, 1_797_000_000 + step * 6 * 3600);
                assert!((now - prev).abs() <= 40, "jump {prev}->{now}");
                prev = now;
            }
        }
        // Not everyone at the top: spread stays wide.
        let ratings: Vec<_> = (0..50).map(|i| rating_now(i, 1_797_000_000)).collect();
        assert!(ratings.iter().max().unwrap() - ratings.iter().min().unwrap() > 400);
    }
}
