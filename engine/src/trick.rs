//! Trick (دست) resolution and follow-suit legality, shared by Hokm and Shelem.

use crate::card::{Card, Suit};
use crate::seat::Seat;
use serde::{Deserialize, Serialize};

/// One card played into the current trick, with who played it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayedCard {
    pub seat: Seat,
    pub card: Card,
}

/// The suit that must be followed, if the trick has been led.
pub fn led_suit(trick: &[PlayedCard]) -> Option<Suit> {
    trick.first().map(|p| p.card.suit)
}

/// Cards from `hand` that may legally be played into `trick`:
/// follow the led suit if able, otherwise anything.
pub fn legal_cards(hand: &[Card], trick: &[PlayedCard]) -> Vec<Card> {
    match led_suit(trick) {
        None => hand.to_vec(),
        Some(suit) => {
            let follow: Vec<Card> = hand.iter().copied().filter(|c| c.suit == suit).collect();
            if follow.is_empty() {
                hand.to_vec()
            } else {
                follow
            }
        }
    }
}

/// Whether `card` from `hand` is a legal play into `trick`.
pub fn is_legal(hand: &[Card], trick: &[PlayedCard], card: Card) -> bool {
    hand.contains(&card) && legal_cards(hand, trick).contains(&card)
}

/// Index (into `trick`) of the currently winning card, or `None` if empty.
/// Highest trump (حکم) wins; if no trump was played, highest of the led suit.
pub fn winning_index(trick: &[PlayedCard], trump: Suit) -> Option<usize> {
    let led = led_suit(trick)?;
    let mut best = 0usize;
    for (i, played) in trick.iter().enumerate().skip(1) {
        if beats(played.card, trick[best].card, led, trump) {
            best = i;
        }
    }
    Some(best)
}

/// Seat currently winning the trick, or `None` if empty.
pub fn trick_winner(trick: &[PlayedCard], trump: Suit) -> Option<Seat> {
    winning_index(trick, trump).map(|i| trick[i].seat)
}

/// Does `challenger` beat `current` given the led suit and trump?
fn beats(challenger: Card, current: Card, led: Suit, trump: Suit) -> bool {
    let challenger_trump = challenger.suit == trump;
    let current_trump = current.suit == trump;
    match (challenger_trump, current_trump) {
        (true, false) => true,
        (false, true) => false,
        (true, true) => challenger.rank > current.rank,
        (false, false) => {
            challenger.suit == led && (current.suit != led || challenger.rank > current.rank)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card::Rank;

    fn pc(seat: u8, suit: Suit, rank: Rank) -> PlayedCard {
        PlayedCard {
            seat: Seat(seat),
            card: Card::new(suit, rank),
        }
    }

    #[test]
    fn highest_of_led_suit_wins_without_trump() {
        let trick = vec![
            pc(0, Suit::Hearts, Rank::King),
            pc(3, Suit::Hearts, Rank::Ace),
            pc(2, Suit::Hearts, Rank::Queen),
            pc(1, Suit::Diamonds, Rank::Ace), // off-suit ace does not win
        ];
        assert_eq!(trick_winner(&trick, Suit::Spades), Some(Seat(3)));
    }

    #[test]
    fn trump_beats_led_suit_and_higher_trump_wins() {
        let trick = vec![
            pc(0, Suit::Hearts, Rank::Ace),
            pc(3, Suit::Spades, Rank::Two), // low trump beats led ace
            pc(2, Suit::Spades, Rank::Five),
            pc(1, Suit::Hearts, Rank::King),
        ];
        assert_eq!(trick_winner(&trick, Suit::Spades), Some(Seat(2)));
    }

    #[test]
    fn led_trump_highest_wins() {
        let trick = vec![
            pc(1, Suit::Clubs, Rank::Queen),
            pc(0, Suit::Clubs, Rank::King),
            pc(3, Suit::Hearts, Rank::Ace),
            pc(2, Suit::Clubs, Rank::Jack),
        ];
        assert_eq!(trick_winner(&trick, Suit::Clubs), Some(Seat(0)));
    }

    #[test]
    fn follow_suit_legality() {
        let hand = vec![
            Card::new(Suit::Hearts, Rank::Two),
            Card::new(Suit::Spades, Rank::Ace),
        ];
        let trick = vec![pc(1, Suit::Hearts, Rank::King)];
        assert_eq!(
            legal_cards(&hand, &trick),
            vec![Card::new(Suit::Hearts, Rank::Two)]
        );
        assert!(!is_legal(&hand, &trick, Card::new(Suit::Spades, Rank::Ace)));
        // Void in led suit: anything goes.
        let trick2 = vec![pc(1, Suit::Clubs, Rank::King)];
        assert_eq!(legal_cards(&hand, &trick2).len(), 2);
        // Leading: anything goes.
        assert_eq!(legal_cards(&hand, &[]).len(), 2);
    }
}
