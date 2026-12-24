//! Adaptive bot learning (owner 2026-12-24): bots learn each
//! user's public playing patterns across matches and adjust
//! their strength to the user. A brand-new user starts at
//! NORMAL strength; as the user wins / plays strongly the bots
//! get more professional and counter the user's habits, and if
//! the user keeps losing they ease off. Only PUBLIC information
//! is ever recorded (cards actually played, bids made, match
//! result) — never hidden cards.

use serde::{Deserialize, Serialize};

/// Learned profile of one user in one game. Persisted offline
/// on the phone and online on the server (per account+game).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BotProfile {
    /// Estimated user strength 0..=100. 50 = normal (new user).
    pub strength: i32,
    /// Finished matches learned from.
    pub games: u32,
    /// Public cards the user played.
    pub cards_played: u32,
    /// Of those, trump cards (حکم/شلم).
    pub trump_played: u32,
    /// High cards (A/K/Q) thrown in the first half of a hand.
    pub high_early: u32,
    /// Leads by suit index (Spades, Hearts, Diamonds, Clubs).
    pub leads_by_suit: [u32; 4],
    /// Shelem bids made / their total (bid aggression).
    pub bids: u32,
    pub bid_total: u32,
    /// Haft-va-chahar captures taken / cards played there.
    pub captures: u32,
}

impl Default for BotProfile {
    fn default() -> Self {
        Self::new()
    }
}

impl BotProfile {
    /// New user: normal strength, no habits known yet.
    pub fn new() -> Self {
        BotProfile {
            strength: 50,
            games: 0,
            cards_played: 0,
            trump_played: 0,
            high_early: 0,
            leads_by_suit: [0; 4],
            bids: 0,
            bid_total: 0,
            captures: 0,
        }
    }

    pub fn clamped(mut self) -> Self {
        self.strength = self.strength.clamp(0, 100);
        self
    }

    /// FFI difficulty level: 0 easy, 1 normal, 2 professional.
    /// A new user (50) is normal; strong users face the full
    /// professional bot, struggling users get relief.
    pub fn difficulty_level(&self) -> u8 {
        match self.strength {
            i32::MIN..=37 => 0,
            38..=67 => 1,
            _ => 2,
        }
    }

    /// Scale a persona's base mistake rate (per mille) to the
    /// user: normal user = unchanged, strong user = far fewer
    /// bot mistakes, weak user = more human mistakes.
    pub fn mistake_permille(&self, base: u32) -> u32 {
        // strength 50 -> 100%, 100 -> 25%, 0 -> 300% (capped).
        let s = self.strength.clamp(0, 100);
        let pct = if s <= 50 { 300 - 4 * s } else { 100 - 3 * (s - 50) / 2 } as u32;
        (base * pct / 100).min(600)
    }

    /// Record one finished match. `user_won` from the user's
    /// team perspective; `margin` 0..=1 how decisive it was.
    /// Elo-like: beating strong bots moves strength more than
    /// beating weak ones; learning rate decays with experience
    /// but never fully stops.
    pub fn record_result(&mut self, user_won: bool, margin: f64) {
        let margin = margin.clamp(0.0, 1.0);
        let expected = self.strength as f64 / 100.0;
        let score = if user_won { 0.5 + 0.5 * margin } else { 0.5 - 0.5 * margin };
        let k = (24.0 / (1.0 + self.games as f64 / 12.0)).max(6.0);
        let delta = (k * (score - expected)).round() as i32;
        self.strength = (self.strength + delta).clamp(0, 100);
        self.games += 1;
    }

    /// Observe one PUBLIC card the user played.
    pub fn observe_card(
        &mut self,
        suit_idx: usize,
        is_trump: bool,
        is_high: bool,
        early: bool,
        is_lead: bool,
        captured: bool,
    ) {
        self.cards_played += 1;
        if is_trump {
            self.trump_played += 1;
        }
        if is_high && early {
            self.high_early += 1;
        }
        if is_lead && suit_idx < 4 {
            self.leads_by_suit[suit_idx] += 1;
        }
        if captured {
            self.captures += 1;
        }
    }

    pub fn observe_bid(&mut self, bid: u32) {
        self.bids += 1;
        self.bid_total += bid;
    }

    /// User cuts with trump a lot -> bots lead side suits to
    /// drain trumps and avoid feeding the user's trump suit.
    pub fn trump_happy(&self) -> bool {
        self.cards_played >= 40 && self.trump_played * 4 > self.cards_played
    }

    /// User throws high cards early -> bots keep masters back
    /// and let the user's honours waste.
    pub fn high_early_habit(&self) -> bool {
        self.cards_played >= 40 && self.high_early * 6 > self.cards_played
    }

    /// Suit the user leads most, if clearly dominant.
    pub fn favourite_lead_suit(&self) -> Option<usize> {
        let total: u32 = self.leads_by_suit.iter().sum();
        if total < 24 {
            return None;
        }
        let (idx, &count) = self.leads_by_suit.iter().enumerate().max_by_key(|(_, c)| *c)?;
        if count * 5 > total * 2 {
            Some(idx)
        } else {
            None
        }
    }

    /// Shelem: user bids aggressively (avg bid >= 130).
    pub fn aggressive_bidder(&self) -> bool {
        self.bids >= 6 && self.bid_total >= self.bids * 130
    }

    /// Haft-va-chahar: user captures greedily.
    pub fn greedy_capturer(&self) -> bool {
        self.cards_played >= 40 && self.captures * 3 > self.cards_played
    }

    /// Merge another profile (account merge / offline+online).
    pub fn merged(&self, other: &BotProfile) -> BotProfile {
        let games = self.games + other.games;
        let strength = if games == 0 {
            50
        } else {
            (self.strength * self.games.max(1) as i32
                + other.strength * other.games.max(1) as i32)
                / (self.games.max(1) + other.games.max(1)) as i32
        };
        BotProfile {
            strength: strength.clamp(0, 100),
            games,
            cards_played: self.cards_played + other.cards_played,
            trump_played: self.trump_played + other.trump_played,
            high_early: self.high_early + other.high_early,
            leads_by_suit: std::array::from_fn(|i| {
                self.leads_by_suit[i] + other.leads_by_suit[i]
            }),
            bids: self.bids + other.bids,
            bid_total: self.bid_total + other.bid_total,
            captures: self.captures + other.captures,
        }
    }
}

/// Average profile of several humans (online table with more
/// than one human): bots adapt to the table as a whole.
pub fn average_profile(profiles: &[BotProfile]) -> BotProfile {
    if profiles.is_empty() {
        return BotProfile::new();
    }
    let mut acc = BotProfile::new();
    acc.strength = 0;
    for p in profiles {
        acc = acc.merged(p);
    }
    // merged() weights by games; a table of new users must stay
    // exactly normal.
    if profiles.iter().all(|p| p.games == 0) {
        acc.strength = 50;
    }
    acc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_user_is_normal() {
        let p = BotProfile::new();
        assert_eq!(p.difficulty_level(), 1);
        assert_eq!(p.mistake_permille(100), 100); // 100% of base
        assert!(!p.trump_happy());
    }

    #[test]
    fn winning_makes_bots_stronger_losing_eases_off() {
        let mut p = BotProfile::new();
        for _ in 0..10 {
            p.record_result(true, 0.8);
        }
        assert!(p.strength > 67, "strength {}", p.strength);
        assert_eq!(p.difficulty_level(), 2);
        assert!(p.mistake_permille(100) < 60);

        let mut q = BotProfile::new();
        for _ in 0..10 {
            q.record_result(false, 0.8);
        }
        assert!(q.strength < 38, "strength {}", q.strength);
        assert_eq!(q.difficulty_level(), 0);
        assert!(q.mistake_permille(100) > 150);
    }

    #[test]
    fn habits_are_detected_from_public_cards_only() {
        let mut p = BotProfile::new();
        for _ in 0..30 {
            p.observe_card(0, true, false, false, true, false);
        }
        for _ in 0..20 {
            p.observe_card(1, false, true, true, false, true);
        }
        assert!(p.trump_happy());
        assert!(p.high_early_habit());
        assert_eq!(p.favourite_lead_suit(), Some(0));
        assert!(p.greedy_capturer());
        for _ in 0..6 {
            p.observe_bid(140);
        }
        assert!(p.aggressive_bidder());
    }

    #[test]
    fn average_of_new_users_stays_normal() {
        let avg = average_profile(&[BotProfile::new(), BotProfile::new()]);
        assert_eq!(avg.strength, 50);
        assert_eq!(avg.difficulty_level(), 1);
    }
}
