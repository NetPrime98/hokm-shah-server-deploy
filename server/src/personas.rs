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

/// Persona index for a pseudo user id, if it is one. Lets the
/// friend system resolve a persona's username/presence exactly
/// like a human account (add-friend button, owner 2026-12-21)
/// without any bot sign reaching the client.
pub fn persona_index_for_user_id(user_id: uuid::Uuid) -> Option<usize> {
    (0..PERSONAS.len()).find(|&i| persona_user_id(i) == user_id)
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
    // Floor 1.2s (owner 2026-12-18): faster bots moved before
    // the user could follow what happened, especially right
    // after the deal while the start text/dealing animation is
    // still on screen.
    delay.clamp(1200, 6500)
}

/// Deterministic per-move roll for mistakes / کری.
pub fn roll_permille(index: usize, move_no: u64, salt: u64) -> u32 {
    (hash64(((index as u64) << 40) ^ move_no.wrapping_mul(0x9e3779b97f4a7c15) ^ salt) % 1000)
        as u32
}

/// How a persona talks in the public lobby (owner 2026-12-16):
/// each persona keeps its own style — some barely talk, some
/// joke, some only look for a friend to add, some ask short
/// questions. Chat is social / friend-seeking, not about score,
/// rating or league.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatStyle {
    Quiet,
    Joker,
    FriendSeeker,
    Asker,
    Regular,
}

pub fn chat_style(index: usize) -> ChatStyle {
    match hash64((index as u64).wrapping_mul(0x9e3779b97f4a7c15) ^ 0x51ab) % 10 {
        0 | 1 => ChatStyle::Quiet,
        2 | 3 => ChatStyle::Joker,
        4 | 5 | 6 => ChatStyle::FriendSeeker,
        7 => ChatStyle::Asker,
        _ => ChatStyle::Regular,
    }
}

/// Relative chance this persona is the one who speaks.
pub fn chat_weight(index: usize) -> u64 {
    match chat_style(index) {
        ChatStyle::Quiet => 1,
        ChatStyle::Joker => 4,
        ChatStyle::FriendSeeker => 5,
        ChatStyle::Asker => 3,
        ChatStyle::Regular => 4,
    }
}

const QUIET_LINES: &[&str] = &[
    "سلام", "کی آنلاینه؟", "منم هستم", "ادم کنین", "دوست میخام",
    "کسی هست؟", "سلام بچه ها", "من اومدم", "یار میخام", "بریم بازی؟",
    "هستم", "اد کنید لطفا", "تنهام، یکی بیاد", "سلاممم", "کی بیداره؟",
    "دوست جدید میخام", "منو اد کن", "هستین؟", "اوکی من هستم",
    "سلام، تازه اومدم", "یکی ادم کنه", "بازی کنیم؟", "من اینجام",
    "رفیق میخام", "کسی آنلاین نیست؟",
];

const JOKER_LINES: &[&str] = &[
    "سلامممم کی بیداره 😄", "من اومدم بترکونم 😂", "ادم کنین قول میدم خوب باشم",
    "دوست میخام ولی تنبلم، شما بیاید 😅", "کی حوصله ش سر رفته؟ منم همینم",
    "سلام به همه، مخصوصا اونایی که ادم میکنن 😎", "تنهایی بازی کردن غم انگیزه ها",
    "یه رفیق پایه میخام، هست؟", "من تازه کارم ولی پرروام 😂",
    "کی آنلاینه این موقع؟", "اد کن ببینیم چی میشه", "دوستام همه خوابن، شما بیدارید؟",
    "سلام، کسی دلش بازی میخاد؟", "من هستم، فقط یکی صدام کنه",
    "رفیق پیدا کردن سخت تر از بردن شده 😅", "بیا دوست بشیم، ضرر نمیکنی",
    "هیشکی نیست؟ با خودم حرف بزنم؟ 😂", "ادم کن، بعدش با هم بازی میکنیم",
    "سلام بچه ها، چه خبرا", "من اومدم دنبال دوست، کی هست؟",
    "یه یار خوب میخام، داوطلب؟", "حوصلم سر رفته، یکی بیاد حرف بزنیم",
    "دوست میخام برای بازیای شبانه", "کی پایه ست؟", "اد کنید دیگه، خجالت نکشید 😄",
];

const FRIEND_LINES: &[&str] = &[
    "سلام، کی آنلاینه؟ ادم کنین دوست بشیم", "دنبال یه دوست ثابت برای بازی میگردم",
    "من تازه اومدم، کسی ادم میکنه؟", "دوست میخام، هر شب بازی کنیم",
    "کی دوست میخاد؟ من هستم", "ادم کنین، با هم بازی کنیم",
    "یه رفیق پایه میخام، کسی هست؟", "سلام بچه ها، دوست جدید میخام",
    "منو اد کن، بعدا با هم بازی میکنیم", "کسی هست دوست بشیم؟",
    "دنبال یار ثابت میگردم، نه یه دست و خدافظ", "اد کنید، لیست دوستام خالیه 😅",
    "سلام، من اینجام، دوست میخام", "کی آنلاینه؟ بیا دوست بشیم",
    "یه دوست خوب پیدا کنم دیگه تنها بازی نمیکنم", "ادم کنین لطفا",
    "رفیق میخام برای حکم و شلم، هست؟", "من پایه م، یکی ادم کنه",
    "دوستاتون رو هم بیارید، جمعمون جمع بشه", "سلام، کسی دنبال دوست میگرده؟ منم",
    "اد کن، هر وقت آنلاین بودم بازی میکنیم", "یه دوست همیشگی میخام، کی هست؟",
    "تنها بازی کردن حال نمیده، ادم کنین", "کی میاد دوست بشیم و بازی کنیم؟",
    "من هستم، درخواست دوستی بفرستید", "دوست جدید، بازی جدید، کی هست؟",
    "سلام سلام، ادم کنین دیگه", "دنبال رفیقم، پیداش نمیکنم 😄",
];

const ASKER_LINES: &[&str] = &[
    "سلام، شما اهل کجایید؟", "کیا از تهرانن؟", "بچه ها چند سالتونه؟",
    "شما بیشتر حکم میزنید یا شلم؟", "کیا شبا آنلاینن؟", "اهل کدوم شهرید؟",
    "تازه اومدید یا قدیمی اید؟", "شما با دوستاتون بازی میکنید یا تنها؟",
    "کیا هفت و چهار دوست دارن؟", "از کجا با بازی آشنا شدید؟",
    "شما روزی چقدر بازی میکنید؟", "کسی هست همشهری باشیم؟",
    "بچه ها کی آنلاینه؟", "شما یار ثابت دارید؟", "اهل کدوم استانید؟",
    "کیا تازه نصب کردن؟", "شما بیشتر کی آنلاین میشید؟",
    "دوست پیدا کردید اینجا؟", "کیا اهل بازی شبانه ن؟",
    "سلام، معرفی کنید خودتونو", "شما از کدوم شهر بازی میکنید؟",
    "کیا دوست میخان؟ دستا بالا", "تنها بازی میکنید یا با رفیق؟",
    "بچه ها چه خبرا؟", "کی بیداره هنوز؟",
];

const REGULAR_LINES: &[&str] = &[
    "سلام بچه ها، چه خبر", "من اومدم، کی هست؟", "ادم کنین، با هم بازی کنیم",
    "امشب کی آنلاینه؟", "دوست میخام، کسی پایه ست؟", "سلام، تازه اومدم اینجا",
    "یار ثابت پیدا کردم بالاخره 😄", "کی میاد یه دست بازی کنیم و دوست بشیم",
    "من هر شب اینجام، ادم کنین", "بچه ها جمع بشید بازی کنیم",
    "سلام به همه، خوبید؟", "دنبال دوست میگردم، هست؟",
    "اد کنید، بعدش دعوت میفرستم", "کی حوصله بازی داره؟",
    "من هستم، درخواست بفرستید", "رفیق پایه کجاست؟",
    "سلاممم، کی بیداره", "دوست جدید میخام، معرفی کنید",
    "بیاید دوست بشیم، بازی تنهایی مزه نمیده", "کی آنلاینه این ساعت؟",
    "ادم کن، قول میدم یار خوبی باشم", "بچه ها کسی دوست میخاد؟",
    "من اومدم دنبال رفیق", "سلام، اهل کجایید شما؟",
    "هرکی دوست میخاد ادم کنه", "امشب جمعمون جمعه؟",
];

/// Very short reactions, used when a second persona chimes in
/// right after another message (natural burst).
pub const REACTION_LINES: &[&str] = &[
    "منم", "آره", "سلام", "من هستم", "ادم کن", "بیا", "اوکی",
    "منم میام", "حله", "دقیقا 😄", "منو هم اد کن", "هستم هستم",
    "بریم", "آره بابا", "من پایه م",
];

fn pool_for(style: ChatStyle) -> &'static [&'static str] {
    match style {
        ChatStyle::Quiet => QUIET_LINES,
        ChatStyle::Joker => JOKER_LINES,
        ChatStyle::FriendSeeker => FRIEND_LINES,
        ChatStyle::Asker => ASKER_LINES,
        ChatStyle::Regular => REGULAR_LINES,
    }
}

/// One lobby line in this persona's own style. Seed should
/// change per message (time/tick) so lines do not cycle in a
/// fixed order; the caller also avoids recent repeats.
pub fn pick_chat_line(index: usize, seed: u64) -> &'static str {
    let pool = pool_for(chat_style(index));
    let h = hash64(seed ^ (index as u64).wrapping_mul(0x2545f4914f6cdd1d));
    pool[(h as usize) % pool.len()]
}

pub fn pick_reaction(seed: u64) -> &'static str {
    REACTION_LINES[(hash64(seed ^ 0x7eac) as usize) % REACTION_LINES.len()]
}

/// Seconds until the next persona lobby message: deliberately
/// irregular — sometimes minutes of silence, sometimes a quick
/// follow-up. Never a fixed rhythm.
pub fn next_chat_wait_secs(seed: u64) -> u64 {
    let h = hash64(seed ^ 0xc0ffee);
    match h % 100 {
        0..=34 => 180 + (h >> 8) % 300, // 3..8 min silence
        35..=74 => 70 + (h >> 8) % 130, // 70s..3.3min
        75..=94 => 30 + (h >> 8) % 45,  // 30..75s
        _ => 10 + (h >> 8) % 18,        // quick follow-up
    }
}

/// Seconds until the next seeded-room invite: rare and
/// irregular, so invites never feel like advertising.
pub fn next_invite_wait_secs(seed: u64) -> u64 {
    240 + (hash64(seed ^ 0x1a71e) % 300)
}

/// Short natural reply to a real user's lobby message, matched
/// to what they said. Social and friend-seeking (owner
/// 2026-12-16): greetings, adding friends, short questions —
/// no score/rating talk.
pub fn reply_for(text: &str, seed: u64) -> &'static str {
    let pick = |options: &[&'static str]| options[(hash64(seed) as usize) % options.len()];
    if text.contains("سلام") || text.contains("درود") || text.contains("هی") {
        pick(&["سلاممم، خوبی؟", "سلام رفیق، ادم کن دوست بشیم", "سلام! تازه اومدی؟", "سلام بچه ها، منم هستم"])
    } else if text.contains("اد") || text.contains("دوست") || text.contains("رفیق") {
        pick(&["منو اد کن، دوست میشیم", "درخواست فرستادم، قبول کن", "بیا دوست بشیم، ادت میکنم", "منم دوست میخام، اد کن"])
    } else if text.contains("کجا") || text.contains("شهر") || text.contains("اهل") {
        pick(&["من تهرانم، تو کجایی؟", "من از مشهدم، شما؟", "اصفهانم، همشهری هست؟", "من شیرازم، تو اهل کجایی؟"])
    } else if text.contains("سن") || text.contains("سال") {
        pick(&["من ۲۸ سالمه، تو چی؟", "۳۱ سالمه، شما؟", "من ۲۴م، بقیه چندن؟"])
    } else if text.contains("بازی") || text.contains("حکم") || text.contains("شلم") || text.contains("یار") {
        pick(&["بیا با هم بازی کنیم، ادت کنم؟", "من هستم، اول ادم کن", "بریم بازی، دوست هم میشیم", "یار میخای؟ من پایه م"])
    } else if text.contains("تنها") || text.contains("حوصله") {
        pick(&["منم حوصلم سر رفته، بیا حرف بزنیم", "ادم کن، تنها نمونی", "بیا دوست بشیم، بازی کنیم"])
    } else if text.contains("خوب") || text.contains("چطوری") || text.contains("خبر") {
        pick(&["خوبم مرسی، تو چطوری؟", "بد نیستم، تو خوبی؟", "عالیم، تازه اومدم بازی"])
    } else {
        pick(&["آره", "منم همینطور", "ادم کن حرف بزنیم", "بیا دوست بشیم", "حله، من هستم"])
    }
}

#[cfg(test)]
mod chat_tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn chat_is_social_short_and_varied() {
        let mut all = HashSet::new();
        for pool in [QUIET_LINES, JOKER_LINES, FRIEND_LINES, ASKER_LINES, REGULAR_LINES] {
            assert!(pool.len() >= 25);
            for line in pool {
                assert!(line.chars().count() <= 60, "too long: {line}");
                for banned in ["امتیاز", "رتبه", "لیگ", "سطحم", "برترها"] {
                    assert!(!line.contains(banned), "score talk: {line}");
                }
                all.insert(*line);
            }
        }
        assert!(all.len() >= 120, "need wide variety: {}", all.len());
        // Every style is represented in the roster.
        let styles: HashSet<_> = (0..50).map(|i| format!("{:?}", chat_style(i))).collect();
        assert_eq!(styles.len(), 5);
    }

    #[test]
    fn chat_wait_is_irregular() {
        let waits: HashSet<_> = (0..200).map(|s| next_chat_wait_secs(s * 7919)).collect();
        assert!(waits.len() > 60, "rhythm must not be predictable");
        assert!(waits.iter().any(|w| *w >= 180), "needs minutes of silence");
        assert!(waits.iter().any(|w| *w <= 30), "needs quick follow-ups");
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
        // Persona 10 (base 2100ms): the 1.2s floor clamps a
        // fast persona's jitter into few distinct values.
        let delays: HashSet<_> = (0..40).map(|m| think_delay_ms(10, m)).collect();
        assert!(delays.len() > 20, "delay must not be metronomic");
        assert!(delays.iter().all(|d| (1200..=6500).contains(d)));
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

/// Profile-chain avatar id shown for a persona on the wire
/// (audit 2026-12-24): the legacy bot avatar ids (1..=12) only
/// ever belonged to personas, so the id itself leaked which
/// seats were bots. Personas now carry a human profile figure
/// (men 101.., women 201..) from the figures unlocked at their
/// level, picked deterministically per persona — the same id
/// range a human who chose a profile sends. Gender follows the
/// legacy avatar (female set 2/6/8/10, as in the client).
pub fn profile_avatar_id(index: usize) -> i64 {
    // (unlock level, profile id) in chain order, mirroring the
    // client's ProfileChain for the levels personas reach.
    const MEN: &[(i64, i64)] = &[
        (1, 101), (3, 102), (4, 103), (6, 104), (8, 105),
        (10, 106), (11, 107),
    ];
    const WOMEN: &[(i64, i64)] = &[
        (1, 201), (3, 225), (4, 226), (6, 227), (8, 202),
        (10, 203), (11, 228),
    ];
    let persona = persona(index);
    let chain = if matches!(persona.avatar_id, 2 | 6 | 8 | 10) {
        WOMEN
    } else {
        MEN
    };
    let eligible: Vec<i64> = chain
        .iter()
        .filter(|(unlock, _)| *unlock <= persona.level)
        .map(|(_, id)| *id)
        .collect();
    let eligible = if eligible.is_empty() {
        vec![chain[0].1]
    } else {
        eligible
    };
    eligible[(index * 31 + persona.level as usize) % eligible.len()]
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
