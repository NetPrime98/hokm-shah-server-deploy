//! Cards: suits (خال‌ها: پیک، دل، خشت، گشنیز), ranks (آس، شاه، بی‌بی، سرباز …),
//! and the standard 52-card deck with a seeded shuffle.

use rand::seq::SliceRandom;
use rand::SeedableRng;
use rand_chacha::ChaCha20Rng;
use serde::{Deserialize, Serialize};

/// A suit. Persian names (UI): Spades = پیک, Hearts = دل,
/// Diamonds = خشت, Clubs = گشنیز.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Suit {
    Spades,
    Hearts,
    Diamonds,
    Clubs,
}

impl Suit {
    pub const ALL: [Suit; 4] = [Suit::Spades, Suit::Hearts, Suit::Diamonds, Suit::Clubs];
}

/// A rank, ordered low to high: Two < … < Ten < Jack (سرباز) < Queen (بی‌بی)
/// < King (شاه) < Ace (آس).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Rank {
    Two,
    Three,
    Four,
    Five,
    Six,
    Seven,
    Eight,
    Nine,
    Ten,
    Jack,
    Queen,
    King,
    Ace,
}

impl Rank {
    pub const ALL: [Rank; 13] = [
        Rank::Two,
        Rank::Three,
        Rank::Four,
        Rank::Five,
        Rank::Six,
        Rank::Seven,
        Rank::Eight,
        Rank::Nine,
        Rank::Ten,
        Rank::Jack,
        Rank::Queen,
        Rank::King,
        Rank::Ace,
    ];

    /// Numeric strength for trick resolution (2..=14, Ace high).
    pub fn strength(self) -> u8 {
        self as u8 + 2
    }
}

/// A single card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Card {
    pub suit: Suit,
    pub rank: Rank,
}

impl Card {
    pub fn new(suit: Suit, rank: Rank) -> Self {
        Self { suit, rank }
    }
}

/// The full 52-card deck in canonical (unshuffled) order.
pub fn full_deck() -> Vec<Card> {
    let mut deck = Vec::with_capacity(52);
    for suit in Suit::ALL {
        for rank in Rank::ALL {
            deck.push(Card::new(suit, rank));
        }
    }
    deck
}

/// Deterministically shuffled deck from a 32-byte seed (ChaCha20).
/// The same seed always yields the same order — this is what makes
/// seed + action-log replay and audit possible.
pub fn shuffled_deck(seed: &[u8; 32]) -> Vec<Card> {
    let mut deck = full_deck();
    let mut rng = ChaCha20Rng::from_seed(*seed);
    deck.shuffle(&mut rng);
    deck
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn deck_has_52_unique_cards() {
        let deck = full_deck();
        assert_eq!(deck.len(), 52);
        let set: HashSet<_> = deck.iter().collect();
        assert_eq!(set.len(), 52);
    }

    #[test]
    fn shuffle_is_deterministic_per_seed() {
        let seed = [7u8; 32];
        assert_eq!(shuffled_deck(&seed), shuffled_deck(&seed));
        assert_ne!(shuffled_deck(&seed), shuffled_deck(&[8u8; 32]));
        // Still a permutation of the full deck.
        let mut shuffled = shuffled_deck(&seed);
        shuffled.sort();
        let mut canonical = full_deck();
        canonical.sort();
        assert_eq!(shuffled, canonical);
    }

    #[test]
    fn rank_strength_ace_high() {
        assert!(Rank::Ace.strength() > Rank::King.strength());
        assert!(Rank::King.strength() > Rank::Queen.strength());
        assert!(Rank::Queen.strength() > Rank::Jack.strength());
        assert!(Rank::Jack.strength() > Rank::Ten.strength());
        assert_eq!(Rank::Two.strength(), 2);
        assert_eq!(Rank::Ace.strength(), 14);
    }
}
