//! Seats, teams (یار = partner, sitting opposite), and turn order.
//!
//! 4-player: seats 0 & 2 form one team, seats 1 & 3 the other. Play
//! proceeds counter-clockwise: the next player after seat `s` is
//! `(s + 3) % 4` (assumption recorded in `docs/rules.md`).
//! 2-player: only seats 0 (team A) and 1 (team B) are active, no یار;
//! seats 2 and 3 never hold cards or take a turn.

use serde::{Deserialize, Serialize};

/// One of the four seats at the table (0..=3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Seat(pub u8);

impl Seat {
    pub const ALL: [Seat; 4] = [Seat(0), Seat(1), Seat(2), Seat(3)];

    /// Active seats in a 2-player game: seat 0 (team A) vs seat 1 (team B).
    pub const ALL_TWO: [Seat; 2] = [Seat(0), Seat(1)];

    /// The active seats for a game of `player_count` (2 or 4) players.
    pub fn active(player_count: u8) -> &'static [Seat] {
        if player_count == 2 {
            &Seat::ALL_TWO
        } else {
            &Seat::ALL
        }
    }

    /// Creates a seat, or `None` if `n` is not in 0..=3.
    pub fn new(n: u8) -> Option<Seat> {
        if n < 4 {
            Some(Seat(n))
        } else {
            None
        }
    }

    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// The team this seat belongs to (0&2 vs 1&3).
    pub fn team(self) -> Team {
        if self.0.is_multiple_of(2) {
            Team::A
        } else {
            Team::B
        }
    }

    /// Partner (یار), sitting opposite. 4-player only; in a 2-player game
    /// there is no partner (see [`Seat::partner_for`]).
    pub fn partner(self) -> Seat {
        Seat(self.0 ^ 2)
    }

    /// Partner (یار) for the given player count: `None` in 2-player games.
    pub fn partner_for(self, player_count: u8) -> Option<Seat> {
        if player_count == 2 {
            None
        } else {
            Some(self.partner())
        }
    }

    /// Next player counter-clockwise (4-player turn order).
    pub fn next_ccw(self) -> Seat {
        Seat((self.0 + 3) % 4)
    }

    /// Next player to act in a game of `player_count` (2 or 4) players.
    /// 4-player is exactly [`Seat::next_ccw`]; 2-player alternates 0 <-> 1.
    pub fn next_for(self, player_count: u8) -> Seat {
        if player_count == 2 {
            Seat(1 - self.0)
        } else {
            self.next_ccw()
        }
    }
}

/// One of the two teams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Team {
    /// Seats 0 and 2.
    A,
    /// Seats 1 and 3.
    B,
}

impl Team {
    pub fn index(self) -> usize {
        match self {
            Team::A => 0,
            Team::B => 1,
        }
    }

    pub fn other(self) -> Team {
        match self {
            Team::A => Team::B,
            Team::B => Team::A,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partnerships_and_teams() {
        assert_eq!(Seat(0).partner(), Seat(2));
        assert_eq!(Seat(1).partner(), Seat(3));
        assert_eq!(Seat(0).team(), Team::A);
        assert_eq!(Seat(2).team(), Team::A);
        assert_eq!(Seat(1).team(), Team::B);
        assert_eq!(Seat(3).team(), Team::B);
        assert_eq!(Team::A.other(), Team::B);
    }

    #[test]
    fn counter_clockwise_order_cycles_all_seats() {
        let mut seen = Vec::new();
        let mut s = Seat(0);
        for _ in 0..4 {
            seen.push(s);
            s = s.next_ccw();
        }
        assert_eq!(seen, vec![Seat(0), Seat(3), Seat(2), Seat(1)]);
        assert_eq!(s, Seat(0));
    }

    #[test]
    fn two_player_turn_order_and_no_partner() {
        assert_eq!(Seat(0).next_for(2), Seat(1));
        assert_eq!(Seat(1).next_for(2), Seat(0));
        assert_eq!(Seat::active(2), &[Seat(0), Seat(1)]);
        assert_eq!(Seat(0).partner_for(2), None);
        assert_eq!(Seat(0).partner_for(4), Some(Seat(2)));
        // 4-player order is unchanged.
        for seat in Seat::ALL {
            assert_eq!(seat.next_for(4), seat.next_ccw());
        }
        assert_eq!(Seat::active(4), &Seat::ALL);
        assert_eq!(Seat(0).team(), Team::A);
        assert_eq!(Seat(1).team(), Team::B);
    }

    #[test]
    fn invalid_seat_rejected() {
        assert_eq!(Seat::new(4), None);
        assert_eq!(Seat::new(3), Some(Seat(3)));
    }
}
