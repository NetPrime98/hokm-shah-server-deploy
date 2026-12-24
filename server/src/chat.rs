//! In-game table chat: free text (length-capped, profanity-filtered),
//! preset quick phrases/emoji, mute + report hooks.
//!
//! Chat carries no game state and is relayed verbatim (after filtering)
//! to the other seats. Design: `docs/server-design.md`, protocol:
//! `docs/protocol.md`.

/// Max free-text chat length, in chars.
pub const MAX_CHAT_CHARS: usize = 200;

/// Preset quick phrases: (id, Persian text). Clients send the id;
/// the server relays the canonical text so phrases cannot be spoofed.
pub const QUICK_PHRASES: &[(&str, &str)] = &[
    ("cut_me", "حکم رو ببر ببینم! 😏"),
    ("mine", "این دست مال منه! 🔥"),
    ("kot_you", "کوتت می‌کنم، صبر کن! 😎"),
    ("ace_kept", "آس رو نگه داشتی؟ معلومه! 👀"),
    ("partner_where", "یارت هم نجاتت نمی‌ده! 😤"),
    ("learn_first", "بازی رو یاد بگیر بعد بیا! 😂"),
    ("shelem_you", "شلمت می‌کنم! 🎉"),
    ("next_hand", "دست بعدی جبران می‌کنم! 💪"),
    ("no_chance", "شانس نداری رفیق! 🃏"),
    ("trump_gone", "حکمات تموم شد؟ 😏"),
    ("nice_try", "تلاش خوبی بود، ولی نه! 😎"),
    ("hurry", "زود باش دیگه، خوابم برد! ⏰"),
    ("hurry_move", "زود باش، حرکتتو بزن! ⏰"),
    ("big_talk", "حرف بزرگ می‌زنی، کارت کو؟ 🤔"),
    ("watch_this", "حالا اینو ببین! 🔥"),
    ("partner_save", "دو نفری هم حریفم نمی‌شید! 😎"),
    ("easy", "همین بود؟ خیلی آسون بود! 😌"),
    ("rematch", "یه دست دیگه می‌زنیم؟ 🔁"),
    ("kot", "کوت شدی! 😎"),
    ("hakem_kot", "حاکم‌کوت! 🔥"),
    ("shelem", "شلم! 🎉"),
    ("emoji_cool", "😎"),
    ("emoji_laugh", "🤣"),
    ("emoji_crown", "👑"),
    ("emoji_bomb", "💣"),
    ("emoji_fire", "🔥"),
    ("emoji_smirk", "😏"),
    ("emoji_eyeroll", "🙄"),
    ("emoji_yawn", "🥱"),
];

/// Looks up a preset phrase by id.
pub fn quick_phrase(id: &str) -> Option<&'static str> {
    QUICK_PHRASES
        .iter()
        .find(|(phrase_id, _)| *phrase_id == id)
        .map(|(_, text)| *text)
}

/// Basic list-based profanity filter (Persian + English). This is a
/// hook: the list can grow / move to config without protocol changes.
/// Matching is substring-based; Persian entries also match with ZWNJ
/// removed. Matches are replaced with `***`.
const PROFANITY: &[&str] = &[
    // English
    "fuck",
    "shit",
    "bitch",
    "asshole",
    "bastard",
    "dick",
    "pussy",
    // Persian (transliterated forms users type in Latin script)
    "kir",
    "kos",
    "kooni",
    "jakesh",
    "haramzade",
    "pedarsag",
    // Persian script
    "کیر",
    "کونی",
    "جاکش",
    "حرامزاده",
    "پدرسگ",
    "کون", "گایید", "جنده", "قحبه", "حرومزاده", "مادرجنده",
    "خواهرجنده", "کص", "کثافت", "گوه", "ریدم", "شاش", "خایه",
    "سکس", "پورن", "بی‌ناموس", "بیناموس", "دیوث", "پدرسوخته",
    "مادرسگ", "لاشی", "بی‌شعور", "بیشعور", "porn",
];

/// Normalized profanity check (ZWNJ/spaces/Arabic letters folded),
/// used to reject custom phrases outright.
pub fn contains_profanity(text: &str) -> bool {
    let normalized: String = text.to_lowercase()
        .replace('ي', "ی").replace('ك', "ک").replace('ة', "ه")
        .chars().filter(|c| c.is_alphanumeric()).collect();
    PROFANITY.iter().any(|word| {
        let w: String = word.chars().filter(|c| c.is_alphanumeric()).collect();
        !w.is_empty() && normalized.contains(&w)
    })
}

/// Filters profanity from a chat message, replacing matches with `***`.
pub fn filter_profanity(text: &str) -> String {
    let mut out = text.to_string();
    for word in PROFANITY {
        out = replace_case_insensitive(&out, word);
        // Persian words are often typed with ZWNJ (نیم‌فاصله) inside.
        let zwnj_variant: String = word
            .chars()
            .flat_map(|c| [c, '\u{200c}'])
            .collect::<String>()
            .trim_end_matches('\u{200c}')
            .to_string();
        if zwnj_variant != *word {
            out = replace_case_insensitive(&out, &zwnj_variant);
        }
    }
    out
}

fn replace_case_insensitive(text: &str, needle: &str) -> String {
    if needle.is_empty() {
        return text.to_string();
    }
    let haystack = text.to_lowercase();
    let needle_lower = needle.to_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut rest_lower = haystack.as_str();
    while let Some(pos) = rest_lower.find(&needle_lower) {
        // `pos` is a byte offset into the lowercased string; lowercasing
        // preserves byte length for our alphabets (Latin + Persian), so
        // it is also valid in the original.
        out.push_str(&rest[..pos]);
        out.push_str("***");
        let skip = pos + needle_lower.len();
        rest = &rest[skip..];
        rest_lower = &rest_lower[skip..];
    }
    out.push_str(rest);
    out
}

/// Validates + sanitizes free-text chat. Returns the filtered text.
pub fn sanitize_chat(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_CHAT_CHARS {
        return None;
    }
    if trimmed.chars().any(|c| c.is_control() && c != '\n') {
        return None;
    }
    Some(filter_profanity(trimmed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_english_and_persian() {
        assert_eq!(filter_profanity("what the fuck"), "what the ***");
        assert_eq!(filter_profanity("FUCK off"), "*** off");
        assert_eq!(filter_profanity("ای کیر"), "ای ***");
        assert_eq!(
            filter_profanity("سلام یار، خوب بازی کردی"),
            "سلام یار، خوب بازی کردی"
        );
    }

    #[test]
    fn sanitize_enforces_length_and_emptiness() {
        assert_eq!(sanitize_chat("  سلام  ").as_deref(), Some("سلام"));
        assert_eq!(sanitize_chat("   "), None);
        assert_eq!(sanitize_chat(&"a".repeat(MAX_CHAT_CHARS + 1)), None);
        assert!(sanitize_chat(&"a".repeat(MAX_CHAT_CHARS)).is_some());
    }

    #[test]
    fn quick_phrases_resolve() {
        assert_eq!(quick_phrase("cut_me"), Some("حکم رو ببر ببینم! 😏"));
        assert_eq!(quick_phrase("kot"), Some("کوت شدی! 😎"));
        assert_eq!(quick_phrase("nope"), None);
    }
}
