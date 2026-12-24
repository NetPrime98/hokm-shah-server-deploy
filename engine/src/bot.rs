//! Professional heuristic bot. It acts ONLY on a [`PlayerView`] — the same
//! information a human client gets — so it cannot cheat. The view carries
//! every card played in completed tricks (`played_cards`, public), so the
//! bot counts cards like a strong human player:
//!
//! * tracks remaining trumps/aces and which of its cards are masters
//!   (highest still unseen in their suit),
//! * infers voids: a player who did not follow a led suit is void there,
//! * partner-aware: returns یار's suit, leads into یار's void so یار can
//!   trump, never trumps یار's winning trick or wastes a side ace,
//! * when void against an opponent's winning card it cuts with the
//!   lowest sufficient trump instead of throwing a side ace/point card,
//! * Shelem: point-aware — feeds points to یار's safe winning trick,
//!   protects ۱۰/آس, ducks under an ace, fights for point tricks.
//!
//! 2-player games (seats 0 vs 1, no یار): partner logic is disabled,
//! completed tricks are groups of two, the second player is last to act
//! (so covering/cutting decisions change), and the Shelem bidding
//! estimate drops the یار baseline. Everything still reads only the
//! per-seat view (`player_count` included).

use crate::card::{full_deck, Card, Rank, Suit};
use crate::hokm::Action;
use crate::projection::{PlayerView, ShelemPlayerView, ShelemViewPhase, ViewPhase};
use crate::ruleset::AllPassRule;
use crate::seat::Seat;
use crate::shelem::Action as ShelemAction;
use crate::trick::{legal_cards, trick_winner, PlayedCard};

// ---------------------------------------------------------------- memory

/// What the bot remembers from public play: seen cards, inferred voids,
/// and suits where یار has shown strength.
struct Memory {
    player_count: u8,
    seen: [[bool; 13]; 4],
    /// voids[seat][suit] — seat failed to follow that suit, so is void.
    voids: [[bool; 4]; 4],
    /// Suits (non-trump) where partner played an ace/king or led and won.
    partner_strong: [bool; 4],
    /// Suits partner led (any) — returning them is usually safe.
    partner_led: [bool; 4],
}

fn suit_idx(suit: Suit) -> usize {
    suit as usize
}

impl Memory {
    fn new(
        played: &[PlayedCard],
        current: &[PlayedCard],
        hand: &[Card],
        me: Seat,
        trump: Suit,
        player_count: u8,
    ) -> Self {
        let mut seen = [[false; 13]; 4];
        for c in hand
            .iter()
            .copied()
            .chain(played.iter().map(|p| p.card))
            .chain(current.iter().map(|p| p.card))
        {
            seen[suit_idx(c.suit)][c.rank as usize] = true;
        }
        let mut voids = [[false; 4]; 4];
        let mut partner_strong = [false; 4];
        let mut partner_led = [false; 4];
        // Completed tricks are groups of `player_count` in play order.
        let group = player_count as usize;
        for trick in played.chunks(group) {
            if trick.len() < group {
                break;
            }
            Self::observe(
                trick,
                me,
                trump,
                player_count,
                &mut voids,
                &mut partner_strong,
                &mut partner_led,
            );
            if player_count == 4 {
                if let Some(winner) = trick_winner(trick, trump) {
                    if winner == me.partner() && trick[0].seat == winner {
                        partner_strong[suit_idx(trick[0].card.suit)] = true;
                    }
                }
            }
        }
        if !current.is_empty() {
            Self::observe(
                current,
                me,
                trump,
                player_count,
                &mut voids,
                &mut partner_strong,
                &mut partner_led,
            );
        }
        Self {
            player_count,
            seen,
            voids,
            partner_strong,
            partner_led,
        }
    }

    fn observe(
        trick: &[PlayedCard],
        me: Seat,
        trump: Suit,
        player_count: u8,
        voids: &mut [[bool; 4]; 4],
        partner_strong: &mut [bool; 4],
        partner_led: &mut [bool; 4],
    ) {
        let led = trick[0].card.suit;
        for played in trick {
            if played.card.suit != led {
                voids[played.seat.index()][suit_idx(led)] = true;
            }
            if player_count == 4
                && played.seat == me.partner()
                && played.card.suit != trump
                && matches!(played.card.rank, Rank::Ace | Rank::King)
            {
                partner_strong[suit_idx(played.card.suit)] = true;
            }
        }
        if player_count == 4 && trick[0].seat == me.partner() {
            partner_led[suit_idx(led)] = true;
        }
    }

    fn mark_seen(&mut self, cards: &[Card]) {
        for c in cards {
            self.seen[suit_idx(c.suit)][c.rank as usize] = true;
        }
    }

    /// Cards of `suit` still unseen (in other hands / widow / discards).
    fn unseen_in_suit(&self, suit: Suit) -> usize {
        self.seen[suit_idx(suit)].iter().filter(|s| !**s).count()
    }

    /// Is `card` the highest still-live card of its suit?
    fn is_master(&self, card: Card) -> bool {
        self.seen[suit_idx(card.suit)][(card.rank as usize) + 1..]
            .iter()
            .all(|s| *s)
    }

    fn is_void(&self, seat: Seat, suit: Suit) -> bool {
        self.voids[seat.index()][suit_idx(suit)]
    }

    /// Either opponent is known void in `suit` (they can trump our lead).
    fn opponent_void(&self, me: Seat, suit: Suit) -> bool {
        Seat::active(self.player_count)
            .iter()
            .filter(|s| s.team() != me.team())
            .any(|s| self.is_void(*s, suit))
    }

    /// Is `seat` my یار? Never in a 2-player game.
    fn is_partner(&self, me: Seat, seat: Seat) -> bool {
        self.player_count == 4 && seat == me.partner()
    }
}

// ---------------------------------------------------------------- helpers

fn lowest(cards: &[Card]) -> Card {
    *cards.iter().min_by_key(|c| c.rank.strength()).unwrap()
}

fn suit_len(hand: &[Card], suit: Suit) -> usize {
    hand.iter().filter(|c| c.suit == suit).count()
}

/// How painful it is to throw `card` away in Hokm (no card points):
/// aces/kings are future tricks, low cards from short suits are free
/// (discarding them creates a void we can trump later).
fn hokm_discard_cost(card: Card, hand: &[Card], trump: Suit, mem: &Memory) -> i32 {
    // Owner 2026-12-18: «برای رد دادن شاه و بی‌بی می‌ده» — honours are
    // future tricks and must NEVER be shed while a plain low card
    // exists. Tiers are wide enough that suit-length shaping can
    // never make a queen cheaper than a low card.
    let mut cost = card.rank.strength() as i32;
    match card.rank {
        Rank::Ace => cost += 400,
        Rank::King => cost += if mem.is_master(card) { 340 } else { 300 },
        Rank::Queen => cost += if mem.is_master(card) { 260 } else { 220 },
        Rank::Jack => cost += 110,
        _ => {}
    }
    if card.suit == trump {
        cost += 90;
    } else {
        // Prefer shedding from short suits (void creation) — a small
        // nudge only, never enough to jump a tier.
        cost += suit_len(hand, card.suit) as i32 * 2;
    }
    cost
}

fn cheapest_discard(cards: &[Card], hand: &[Card], trump: Suit, mem: &Memory) -> Card {
    *cards
        .iter()
        .min_by_key(|c| hokm_discard_cost(**c, hand, trump, mem))
        .unwrap()
}

/// Duck under یار's winning trick: lowest useless card first.
/// Non-trump beats trump, plain low cards beat honours; only when
/// nothing else exists do we spend a high card / trump.
fn partner_duck_hokm(pool: &[Card], hand: &[Card], trump: Suit) -> Card {
    let non_trump: Vec<Card> = pool.iter().copied().filter(|c| c.suit != trump).collect();
    let pool: &[Card] = if non_trump.is_empty() { pool } else { &non_trump };
    let low: Vec<Card> = pool
        .iter()
        .copied()
        .filter(|c| c.rank.strength() < Rank::Queen.strength())
        .collect();
    let pool: &[Card] = if low.is_empty() { pool } else { &low };
    *pool
        .iter()
        .min_by_key(|c| (c.rank.strength(), suit_len(hand, c.suit)))
        .unwrap()
}

/// Cards in `legal` that would make `seat` the current trick winner.
fn winning_cards(legal: &[Card], trick: &[PlayedCard], seat: Seat, trump: Suit) -> Vec<Card> {
    legal
        .iter()
        .copied()
        .filter(|card| {
            let mut trial = trick.to_vec();
            trial.push(PlayedCard { seat, card: *card });
            trick_winner(&trial, trump) == Some(seat)
        })
        .collect()
}

/// Legal cards that keep `winner` winning the trick.
fn keeps_winner(
    legal: &[Card],
    trick: &[PlayedCard],
    seat: Seat,
    winner: Seat,
    trump: Suit,
) -> Vec<Card> {
    legal
        .iter()
        .copied()
        .filter(|card| {
            let mut trial = trick.to_vec();
            trial.push(PlayedCard { seat, card: *card });
            trick_winner(&trial, trump) == Some(winner)
        })
        .collect()
}

// ------------------------------------------------------------------- Hokm

/// Heuristic-only variant (pre-search bot), kept for A/B simulation.
pub fn choose_action_heuristic(view: &PlayerView) -> Option<Action> {
    match &view.phase {
        ViewPhase::Playing {
            trump,
            turn,
            tricks_won,
            ..
        } if *turn == view.seat && !view.own_hand.is_empty() => Some(Action::PlayCard {
            seat: view.seat,
            card: choose_card_heuristic(view, *trump, *tricks_won),
        }),
        _ => choose_action(view),
    }
}

/// Chooses the bot's next action, or `None` if it is not the bot's move.
pub fn choose_action(view: &PlayerView) -> Option<Action> {
    match &view.phase {
        ViewPhase::TrumpSelection => {
            if view.seat == view.hakem {
                Some(Action::ChooseTrump {
                    seat: view.seat,
                    suit: best_trump(&view.own_hand),
                })
            } else {
                None
            }
        }
        ViewPhase::Playing {
            trump,
            turn,
            tricks_won,
            ..
        } => {
            if *turn != view.seat || view.own_hand.is_empty() {
                return None;
            }
            let card = choose_card(view, *trump, *tricks_won);
            Some(Action::PlayCard {
                seat: view.seat,
                card,
            })
        }
        ViewPhase::MatchEnd { .. } => None,
    }
}

/// Trump choice from the preview: length first, then top honours, then a
/// side ace to cash. A suit with the ace is worth much more than length
/// alone because it controls the trump suit.
fn best_trump(preview: &[Card]) -> Suit {
    let mut best = Suit::Spades;
    let mut best_score = i32::MIN;
    for suit in Suit::ALL {
        let cards: Vec<&Card> = preview.iter().filter(|c| c.suit == suit).collect();
        let mut score = cards.len() as i32 * 12;
        for card in &cards {
            score += match card.rank {
                Rank::Ace => 14,
                Rank::King => 9,
                Rank::Queen => 5,
                Rank::Jack => 3,
                _ => card.rank.strength() as i32 / 4,
            };
        }
        // Side aces make any trump choice stronger.
        score += preview
            .iter()
            .filter(|c| c.suit != suit && c.rank == Rank::Ace)
            .count() as i32
            * 3;
        // A void side suit can be trumped from trick one.
        score += Suit::ALL
            .iter()
            .filter(|s| **s != suit && !preview.iter().any(|c| c.suit == **s))
            .count() as i32
            * 4;
        if score > best_score {
            best_score = score;
            best = suit;
        }
    }
    best
}

fn choose_card_heuristic(view: &PlayerView, trump: Suit, tricks_won: [u8; 2]) -> Card {
    let hand = &view.own_hand;
    let legal = legal_cards(hand, &view.current_trick);
    let mem = Memory::new(
        &view.played_cards,
        &view.current_trick,
        hand,
        view.seat,
        trump,
        view.player_count,
    );
    if view.current_trick.is_empty() {
        return lead_card(view, trump, tricks_won, &mem);
    }

    let trick = &view.current_trick;
    let position = trick.len(); // 1 = second to play … player_count-1 = last
    let last = position + 1 == view.player_count as usize;
    let led = trick[0].card.suit;
    let void_in_led = !hand.iter().any(|c| c.suit == led);
    let winner = trick_winner(trick, trump).expect("trick not empty");
    let winning_card = trick.iter().find(|p| p.seat == winner).unwrap().card;

    if mem.is_partner(view.seat, winner) {
        // یار is already winning (owner 2026-12-13: «ربات‌ها برای
        // رد دادن ورق سر یار خودی چرا از ورق‌های بالا استفاده
        // می‌کنن؟»): duck with the lowest useless card. Never
        // "secure" یار's trick with a master/ace/king or a trump —
        // those are future tricks; trust یار and keep them.
        let pool = keeps_winner(&legal, trick, view.seat, winner, trump);
        let pool = if pool.is_empty() { &legal } else { &pool };
        return partner_duck_hokm(pool, hand, trump);
    }

    // An opponent is winning.
    let winning = winning_cards(&legal, trick, view.seat, trump);
    let non_trump_wins: Vec<Card> = winning
        .iter()
        .copied()
        .filter(|c| c.suit != trump)
        .collect();
    let trump_wins: Vec<Card> = winning
        .iter()
        .copied()
        .filter(|c| c.suit == trump)
        .collect();

    if !void_in_led {
        // Following suit.
        if !non_trump_wins.is_empty() {
            let cheapest = lowest(&non_trump_wins);
            // Owner 2026-12-18: «میتونه ببره ولی نمیبره» — cover
            // whenever the covering card is a queen or lower, the
            // winner is an honour, we are third/last, or the trick
            // is decisive (we reach 7, or opponents would). Only
            // duck a low lead second-hand when covering would spend
            // our king/ace and یار still plays last.
            let my_tricks = tricks_won[view.seat.team().index()];
            let opp_tricks = tricks_won[view.seat.team().other().index()];
            let decisive = my_tricks + 1 >= view.rules.tricks_to_win_round || opp_tricks + 1 >= view.rules.tricks_to_win_round;
            let cover_worth = winning_card.rank.strength() >= Rank::Ten.strength()
                || cheapest.rank.strength() <= Rank::Queen.strength()
                || mem.is_master(cheapest)
                || position >= 2
                || last
                || decisive;
            if cover_worth {
                return cheapest;
            }
            return cheapest_discard(&legal, hand, trump, &mem);
        }
        // Cannot win in suit (e.g. ace already played): duck low,
        // preserve king/queen — they are masters next time.
        return cheapest_discard(&legal, hand, trump, &mem);
    }

    // Void in the led suit: CUT with the lowest sufficient trump
    // rather than throwing a side ace away. Owner 2026-12-18: a
    // queen-or-lower trump always cuts — never watch a winnable
    // trick go by. Only a king/ace trump is saved for a worthless
    // trick while یار can still win it.
    if !trump_wins.is_empty() {
        let cut = lowest(&trump_wins);
        let worthless_discard = legal
            .iter()
            .copied()
            .filter(|c| c.suit != trump && c.rank.strength() <= Rank::Nine.strength())
            .min_by_key(|c| hokm_discard_cost(*c, hand, trump, &mem));
        let trick_worthless =
            winning_card.suit != trump && winning_card.rank.strength() <= Rank::Ten.strength();
        let my_tricks = tricks_won[view.seat.team().index()];
        let opp_tricks = tricks_won[view.seat.team().other().index()];
        let decisive = my_tricks + 1 >= view.rules.tricks_to_win_round || opp_tricks + 1 >= view.rules.tricks_to_win_round;
        let cut_too_expensive = cut.rank.strength() >= Rank::King.strength()
            && trick_worthless
            && !last
            && !decisive;
        if cut_too_expensive {
            if let Some(discard) = worthless_discard {
                return discard;
            }
        }
        return cut;
    }

    // Cannot win: shed the cheapest card (short-suit low, never an ace
    // while anything else exists).
    cheapest_discard(&legal, hand, trump, &mem)
}

fn lead_card(view: &PlayerView, trump: Suit, tricks_won: [u8; 2], mem: &Memory) -> Card {
    let hand = &view.own_hand;
    let me = view.seat;
    let my_tricks = tricks_won[me.team().index()] as i32;
    let opp_tricks = tricks_won[me.team().other().index()] as i32;
    let opp_cards: usize = Seat::active(view.player_count)
        .iter()
        .filter(|s| s.team() != me.team())
        .map(|s| view.hand_counts[s.index()] as usize)
        .sum();
    let all_opp_void_trump = Seat::active(view.player_count)
        .iter()
        .filter(|s| s.team() != me.team())
        .all(|s| mem.is_void(*s, trump));
    let unseen_trumps = if all_opp_void_trump {
        0
    } else if view.player_count == 2 {
        // 26 undealt cards are not opponent-held.
        mem.unseen_in_suit(trump).min(opp_cards)
    } else {
        mem.unseen_in_suit(trump)
    };
    let my_trumps: Vec<Card> = hand.iter().copied().filter(|c| c.suit == trump).collect();

    // Endgame: if we need one trick and hold a master, cash it. If the
    // opponents need one and we hold the trump ace, lead it to stop a
    // run (and protect against کوت when we have none yet).
    let masters: Vec<Card> = hand.iter().copied().filter(|c| mem.is_master(*c)).collect();
    if my_tricks + 1 >= view.rules.tricks_to_win_round as i32 || opp_tricks + 1 >= view.rules.tricks_to_win_round as i32 {
        if let Some(card) = masters
            .iter()
            .copied()
            .filter(|c| c.suit == trump || !mem.opponent_void(me, c.suit) || unseen_trumps == 0)
            .max_by_key(|c| c.rank.strength())
        {
            return card;
        }
    }

    // Draw trump when we control it: master trump + length, or we are
    // the hakem team with a strong trump suit. Pulling opponents'
    // trumps protects our side aces.
    let i_am_hakem_team = view.hakem.team() == me.team();
    if unseen_trumps >= 2
        && my_trumps.len() >= 4
        && my_trumps.iter().any(|c| mem.is_master(*c))
        && (i_am_hakem_team || my_trumps.len() >= 5)
    {
        // Lead the master trump (ace/king) to draw, keep small trumps.
        if let Some(card) = my_trumps
            .iter()
            .copied()
            .filter(|c| mem.is_master(*c))
            .max_by_key(|c| c.rank.strength())
        {
            return card;
        }
    }

    // Cash a side master (ace, or king after the ace fell) — unless an
    // opponent is known void there and still may hold trump.
    let mut side_masters: Vec<Card> = masters
        .iter()
        .copied()
        .filter(|c| c.suit != trump)
        .filter(|c| !mem.opponent_void(me, c.suit) || unseen_trumps == 0)
        .collect();
    side_masters.sort_by_key(|c| std::cmp::Reverse(c.rank.strength()));
    if let Some(card) = side_masters.first() {
        return *card;
    }

    // Lead into یار's void: a low card there lets یار trump the trick.
    if view.player_count == 4 && unseen_trumps > 0 && !mem.is_void(me.partner(), trump) {
        let into_partner_void: Vec<Card> = hand
            .iter()
            .copied()
            .filter(|c| {
                c.suit != trump
                    && mem.is_void(me.partner(), c.suit)
                    && c.rank.strength() <= Rank::Jack.strength()
            })
            .collect();
        if let Some(card) = into_partner_void
            .iter()
            .min_by_key(|c| hokm_discard_cost(**c, hand, trump, mem))
        {
            return *card;
        }
    }

    // Return یار's suit: lead low toward the strength یار showed.
    for suit in Suit::ALL {
        if suit == trump {
            continue;
        }
        if mem.partner_strong[suit_idx(suit)] || mem.partner_led[suit_idx(suit)] {
            let cards: Vec<Card> = hand
                .iter()
                .copied()
                .filter(|c| c.suit == suit && c.rank.strength() <= Rank::Queen.strength())
                .collect();
            if let Some(card) = cards.iter().min_by_key(|c| c.rank.strength()) {
                if !mem.opponent_void(me, suit) || unseen_trumps == 0 {
                    return *card;
                }
            }
        }
    }

    // Otherwise lead low from our longest side suit (establish it),
    // avoiding suits an opponent is void in and avoiding leading away
    // from a king/queen honour when a plain suit exists.
    let mut candidates: Vec<Card> = hand.iter().copied().filter(|c| c.suit != trump).collect();
    if candidates.is_empty() {
        // Only trump left: lead the master if held, else low.
        if let Some(card) = my_trumps
            .iter()
            .copied()
            .filter(|c| mem.is_master(*c))
            .max_by_key(|c| c.rank.strength())
        {
            return card;
        }
        return lowest(hand);
    }
    candidates.sort_by_key(|c| {
        let mut score = 0i32;
        score -= suit_len(hand, c.suit) as i32 * 6; // longest suit first
        score += c.rank.strength() as i32; // low card
        if mem.opponent_void(me, c.suit) && unseen_trumps > 0 {
            score += 40; // they will trump it
        }
        if matches!(c.rank, Rank::King | Rank::Queen) {
            score += 25; // don't lead an honour into the ace
        }
        // Leading low from ace/king suits is fine; from queen suits less.
        if hand.iter().any(|o| o.suit == c.suit && o.rank == Rank::Ace) {
            score -= 4;
        }
        score
    });
    candidates[0]
}

// ----------------------------------------------------------------- Shelem

/// Heuristic-only Shelem variant, kept for A/B simulation.
pub fn choose_shelem_action_heuristic(view: &ShelemPlayerView) -> Option<ShelemAction> {
    if let ShelemViewPhase::Playing {
        trump: Some(trump),
        turn,
        declarer,
        bid,
        points_taken,
        ..
    } = &view.phase
    {
        if *turn == view.seat && !view.own_hand.is_empty() {
            return Some(ShelemAction::PlayCard {
                seat: view.seat,
                card: choose_shelem_card_heuristic(view, *trump, *declarer, *bid, *points_taken),
            });
        }
    }
    choose_shelem_action(view)
}

/// Chooses the bot's next Shelem action, or `None` if it is not the bot's
/// move. Acts only on the [`ShelemPlayerView`], like a human client.
pub fn choose_shelem_action(view: &ShelemPlayerView) -> Option<ShelemAction> {
    match &view.phase {
        ShelemViewPhase::Bidding {
            turn,
            current_bid,
            passed,
            ..
        } => {
            if *turn != view.seat {
                return None;
            }
            let rules = &view.rules;
            let must_bid = current_bid.is_none()
                && passed.iter().filter(|&&p| p).count() == rules.player_count as usize - 1
                && rules.all_pass == AllPassRule::ForcedMinBid;
            if must_bid {
                return Some(ShelemAction::Bid {
                    seat: view.seat,
                    amount: rules.min_bid,
                });
            }
            let next_amount = match current_bid {
                None => rules.min_bid,
                Some((_, amount)) => amount + rules.bid_step,
            };
            // Don't raise یار (partner) without a clearly stronger hand.
            let partner_bidding = rules.player_count == 4
                && matches!(current_bid, Some((seat, _)) if *seat == view.seat.partner());
            let threshold = if partner_bidding {
                next_amount + 3 * rules.bid_step
            } else {
                next_amount
            };
            if next_amount <= rules.max_allowed_bid() && estimate_team_points(view) >= threshold {
                Some(ShelemAction::Bid {
                    seat: view.seat,
                    amount: next_amount,
                })
            } else {
                Some(ShelemAction::Pass { seat: view.seat })
            }
        }
        ShelemViewPhase::Discard { declarer, .. } => {
            if *declarer != view.seat {
                return None;
            }
            Some(ShelemAction::Discard {
                seat: view.seat,
                cards: choose_discards(view),
            })
        }
        ShelemViewPhase::Playing {
            trump,
            turn,
            declarer,
            bid,
            points_taken,
            ..
        } => {
            if *turn != view.seat || view.own_hand.is_empty() {
                return None;
            }
            let card = match trump {
                // Declarer's first lead sets حکم: lead from the best suit.
                None => lead_to_set_trump(&view.own_hand),
                Some(trump) => choose_shelem_card(view, *trump, *declarer, *bid, *points_taken),
            };
            Some(ShelemAction::PlayCard {
                seat: view.seat,
                card,
            })
        }
        ShelemViewPhase::MatchEnd { .. } => None,
    }
}

/// Estimate of the points this bot's team would take as declarer:
/// trump quality/length, side aces and protected point cards, voids
/// (future trump tricks), plus یار + زمین baseline. Calibrated by
/// bot-vs-bot simulation (see audit_sim).
fn estimate_team_points(view: &ShelemPlayerView) -> u32 {
    let rules = &view.rules;
    let hand = &view.own_hand;
    let trump = best_trump(hand);
    let trump_cards: Vec<&Card> = hand.iter().filter(|c| c.suit == trump).collect();
    // یار + widow baseline (sim-calibrated). 2-player has no یار and 24
    // cards (with their points) stay undealt, but the solo declarer's
    // widow/trump/lead edge is large: bot-vs-bot the declarer takes
    // ~90 of the ~119 nominal points, so the baseline stays high.
    let mut estimate: i32 = if rules.player_count == 2 { 40 } else { 66 };
    estimate += trump_cards.len() as i32 * 5;
    for card in &trump_cards {
        estimate += match card.rank {
            Rank::Ace => 9,
            Rank::King => 6,
            Rank::Queen => 3,
            _ => 0,
        };
        estimate += rules.card_points(card.rank) as i32 / 2;
    }
    for suit in Suit::ALL {
        if suit == trump {
            continue;
        }
        let cards: Vec<&Card> = hand.iter().filter(|c| c.suit == suit).collect();
        if cards.is_empty() {
            estimate += 6; // void: trump their leads
            continue;
        }
        let has_ace = cards.iter().any(|c| c.rank == Rank::Ace);
        let has_king = cards.iter().any(|c| c.rank == Rank::King);
        if has_ace {
            estimate += 11; // ace trick + its points + control
        } else if has_king && cards.len() >= 3 {
            estimate += 5;
        }
        for card in &cards {
            let pts = rules.card_points(card.rank) as i32;
            if pts > 0 && card.rank != Rank::Ace {
                // Protected point cards (ace/king in suit) usually score;
                // naked ۱۰/۵ often fall to opponents.
                estimate += if has_ace || has_king {
                    pts * 2 / 3
                } else {
                    pts / 4
                };
            }
        }
        if cards.len() == 1 && !has_ace {
            estimate += 2; // near-void: trump after one round
        }
    }
    estimate.clamp(0, rules.total_points() as i32) as u32
}

/// Discard choice from the declarer's 16 cards: keep trump and aces,
/// void short side suits, and BURY point cards that would likely be
/// lost (naked ۱۰/۵ in a short suit) — buried points count for the
/// declarer's team for certain.
fn choose_discards(view: &ShelemPlayerView) -> Vec<Card> {
    let rules = &view.rules;
    let hand = &view.own_hand;
    let trump = best_trump(hand);
    let keep_value = |card: &Card| -> i32 {
        let len = suit_len(hand, card.suit);
        let has_ace = hand
            .iter()
            .any(|c| c.suit == card.suit && c.rank == Rank::Ace);
        let has_king = hand
            .iter()
            .any(|c| c.suit == card.suit && c.rank == Rank::King);
        let mut value = card.rank.strength() as i32;
        if card.suit == trump {
            value += 30 + rules.card_points(card.rank) as i32;
        } else if card.rank == Rank::Ace {
            value += 40; // side ace is a sure trick + points
        } else if rules.card_points(card.rank) > 0 {
            // Point card: keep only if protected; otherwise bury it.
            value += if has_ace || has_king { 18 } else { -12 };
        } else if matches!(card.rank, Rank::King | Rank::Queen) && len >= 3 {
            value += 10;
        }
        if card.suit != trump && len <= 2 {
            value -= 14; // voiding a short side suit
        }
        value
    };
    let mut ranked: Vec<Card> = hand.clone();
    ranked.sort_by_key(|c| (keep_value(c), c.rank.strength()));
    ranked.truncate(rules.widow_size as usize);
    ranked
}

/// First lead as declarer: the suit led becomes حکم, so lead from the
/// best suit — its ace if held (draws trump, banks points), else low.
fn lead_to_set_trump(hand: &[Card]) -> Card {
    let trump = best_trump(hand);
    let suit_cards: Vec<Card> = hand.iter().copied().filter(|c| c.suit == trump).collect();
    if let Some(ace) = suit_cards.iter().find(|c| c.rank == Rank::Ace) {
        return *ace;
    }
    lowest(&suit_cards)
}

/// Shelem discard cost: point cards (آس/۱۰/۵) are precious, trump too;
/// worthless low cards from short suits go first.
fn shelem_discard_cost(
    card: Card,
    hand: &[Card],
    trump: Suit,
    rules: &crate::ruleset::ShelemRuleSet,
    mem: &Memory,
) -> i32 {
    // Owner 2026-12-18: same hard rule as Hokm — آس/شاه/بی‌بی are
    // never shed while a plain low card exists; ۱۰/۵ points too.
    let mut cost = card.rank.strength() as i32;
    cost += rules.card_points(card.rank) as i32 * 8;
    match card.rank {
        Rank::Ace => cost += 400,
        Rank::King => cost += if mem.is_master(card) { 340 } else { 300 },
        Rank::Queen => cost += 220,
        Rank::Jack => cost += 110,
        _ => {}
    }
    if card.suit == trump {
        cost += 90;
    } else {
        cost += suit_len(hand, card.suit) as i32 * 2;
    }
    cost
}

/// Duck under یار's winning Shelem trick: lowest worthless card —
/// non-trump, no points, no honour — whenever one exists.
fn partner_duck_shelem(
    pool: &[Card],
    hand: &[Card],
    trump: Suit,
    rules: &crate::ruleset::ShelemRuleSet,
) -> Card {
    let tiers: [Vec<Card>; 3] = [
        pool.iter()
            .copied()
            .filter(|c| {
                c.suit != trump
                    && rules.card_points(c.rank) == 0
                    && c.rank.strength() < Rank::Queen.strength()
            })
            .collect(),
        pool.iter()
            .copied()
            .filter(|c| c.suit != trump && c.rank != Rank::Ace)
            .collect(),
        pool.iter().copied().filter(|c| c.suit != trump).collect(),
    ];
    for tier in &tiers {
        if !tier.is_empty() {
            return *tier
                .iter()
                .min_by_key(|c| {
                    (
                        rules.card_points(c.rank),
                        c.rank.strength(),
                        suit_len(hand, c.suit),
                    )
                })
                .unwrap();
        }
    }
    lowest(pool)
}

fn choose_shelem_card_heuristic(
    view: &ShelemPlayerView,
    trump: Suit,
    declarer: Seat,
    bid: u32,
    points_taken: [u32; 2],
) -> Card {
    let rules = &view.rules;
    let hand = &view.own_hand;
    let legal = legal_cards(hand, &view.current_trick);
    let mut mem = Memory::new(
        &view.played_cards,
        &view.current_trick,
        hand,
        view.seat,
        trump,
        view.player_count,
    );
    mem.mark_seen(&view.own_discards);
    let points = |card: &Card| rules.card_points(card.rank);
    // Points still needed: declarer team chasing the bid fights harder;
    // defenders fight hardest when declarer is close to making it.
    let declarer_points = points_taken[declarer.team().index()];
    let bid_pressure = declarer_points + 25 >= bid;

    if view.current_trick.is_empty() {
        return lead_shelem_card(view, trump, declarer, &mem);
    }

    let trick = &view.current_trick;
    let position = trick.len();
    let last = position + 1 == view.player_count as usize;
    let led = trick[0].card.suit;
    let void_in_led = !hand.iter().any(|c| c.suit == led);
    let winner = trick_winner(trick, trump).expect("trick not empty");
    let winning_card = trick.iter().find(|p| p.seat == winner).unwrap().card;
    let trick_points: u32 = trick.iter().map(|pc| points(&pc.card)).sum();

    if mem.is_partner(view.seat, winner) {
        // یار is already winning (owner 2026-12-13): never waste
        // آس/شاه/حکم ducking under یار. Feed points only when the
        // trick is SAFE (last to play, or یار's card is a master /
        // trump nobody can beat) and only with ۱۰/۵ — never the
        // ace, which wins its own trick later. Otherwise duck
        // with the lowest worthless card.
        let safe = last
            || (winning_card.suit == trump && mem.is_master(winning_card))
            || (winning_card.suit == led
                && led != trump
                && mem.is_master(winning_card)
                && !Seat::active(view.player_count).iter().any(|s| {
                    s.team() != view.seat.team()
                        && !trick.iter().any(|p| p.seat == *s)
                        && mem.is_void(*s, led)
                }));
        let pool = keeps_winner(&legal, trick, view.seat, winner, trump);
        let pool = if pool.is_empty() { legal.clone() } else { pool };
        if safe {
            let feed: Vec<Card> = pool
                .iter()
                .copied()
                .filter(|c| {
                    c.suit != trump
                        && matches!(c.rank, Rank::Ten | Rank::Five)
                })
                .collect();
            if let Some(card) = feed.iter().max_by_key(|c| points(c)) {
                return *card;
            }
        }
        return partner_duck_shelem(&pool, hand, trump, rules);
    }

    // Opponent winning.
    let winning = winning_cards(&legal, trick, view.seat, trump);
    let non_trump_wins: Vec<Card> = winning
        .iter()
        .copied()
        .filter(|c| c.suit != trump)
        .collect();
    let trump_wins: Vec<Card> = winning
        .iter()
        .copied()
        .filter(|c| c.suit == trump)
        .collect();
    // How much this trick matters: points already in it, plus the
    // trick itself, plus bid pressure late in the hand.
    let trick_value = trick_points + rules.trick_points;

    if !void_in_led {
        if !non_trump_wins.is_empty() {
            let cheapest = lowest(&non_trump_wins);
            // Cover a point card / honour; duck small leads second-hand
            // when یار plays last and covering would spend our ace.
            // Owner 2026-12-18: cover with queen-or-lower always;
            // only an ace cover of a worthless lead second-hand
            // (یار last) is ducked.
            let cover = trick_points >= 10
                || winning_card.rank.strength() >= Rank::Ten.strength()
                || cheapest.rank.strength() <= Rank::Queen.strength()
                || mem.is_master(cheapest)
                || position >= 2
                || last
                || bid_pressure;
            if cover {
                return cheapest;
            }
            return *legal
                .iter()
                .min_by_key(|c| shelem_discard_cost(**c, hand, trump, rules, &mem))
                .unwrap();
        }
        // Cannot win in suit: duck with a worthless card, protect
        // ۱۰/۵/شاه (they score or win later).
        return *legal
            .iter()
            .min_by_key(|c| shelem_discard_cost(**c, hand, trump, rules, &mem))
            .unwrap();
    }

    // Void: cut for point tricks; never throw آس/۱۰ away instead.
    if !trump_wins.is_empty() {
        let cut = lowest(&trump_wins);
        let worthless_discard = legal
            .iter()
            .copied()
            .filter(|c| c.suit != trump && points(c) == 0)
            .min_by_key(|c| shelem_discard_cost(*c, hand, trump, rules, &mem));
        // Owner 2026-12-18: a queen-or-lower trump always cuts;
        // last to play always takes the trick (its ۵ points count);
        // only a king/ace trump is saved on a worthless trick.
        let reaches_bid = declarer.team() == view.seat.team()
            && declarer_points + trick_points + rules.trick_points >= bid;
        let fight = trick_points >= 10
            || last
            || cut.rank.strength() <= Rank::Queen.strength()
            || winning_card.rank.strength() >= Rank::King.strength()
            || (bid_pressure && trick_points > 0)
            || reaches_bid
            || worthless_discard.is_none();
        if fight {
            if cut.rank.strength() >= Rank::King.strength()
                && trick_value <= rules.trick_points + 5
                && !last
                && !bid_pressure
                && !reaches_bid
            {
                if let Some(discard) = worthless_discard {
                    return discard;
                }
            }
            return cut;
        }
        if let Some(discard) = worthless_discard {
            return discard;
        }
        return cut;
    }

    // Cannot win: shed worthless, never آس/۱۰ while an alternative exists.
    *legal
        .iter()
        .min_by_key(|c| shelem_discard_cost(**c, hand, trump, rules, &mem))
        .unwrap()
}

fn lead_shelem_card(view: &ShelemPlayerView, trump: Suit, declarer: Seat, mem: &Memory) -> Card {
    let hand = &view.own_hand;
    let me = view.seat;
    let unseen_trumps = mem.unseen_in_suit(trump);
    let my_trumps: Vec<Card> = hand.iter().copied().filter(|c| c.suit == trump).collect();
    let i_am_declarer = declarer == me;
    let i_am_declarer_team = declarer.team() == me.team();

    // Declarer with trump control draws trump to protect point cards.
    if i_am_declarer
        && unseen_trumps >= 2
        && my_trumps.len() >= 4
        && my_trumps.iter().any(|c| mem.is_master(*c))
    {
        if let Some(card) = my_trumps
            .iter()
            .copied()
            .filter(|c| mem.is_master(*c))
            .max_by_key(|c| c.rank.strength())
        {
            return card;
        }
    }

    // Cash a side master (ace / king after ace fell) unless an opponent
    // is void there and may trump it — losing an ace to a small trump
    // also loses its ۱۰ points.
    let mut side_masters: Vec<Card> = hand
        .iter()
        .copied()
        .filter(|c| c.suit != trump && mem.is_master(*c))
        .filter(|c| !mem.opponent_void(me, c.suit) || unseen_trumps == 0)
        .collect();
    side_masters.sort_by_key(|c| std::cmp::Reverse(c.rank.strength()));
    if let Some(card) = side_masters.first() {
        return *card;
    }

    // Lead into یار's void with a worthless card so یار can trump and
    // collect points; defenders especially want this before declarer
    // draws trump.
    if view.player_count == 4 && unseen_trumps > 0 && !mem.is_void(me.partner(), trump) {
        let into_void: Vec<Card> = hand
            .iter()
            .copied()
            .filter(|c| {
                c.suit != trump
                    && mem.is_void(me.partner(), c.suit)
                    && view.rules.card_points(c.rank) == 0
            })
            .collect();
        if let Some(card) = into_void
            .iter()
            .min_by_key(|c| shelem_discard_cost(**c, hand, trump, &view.rules, mem))
        {
            return *card;
        }
    }

    // Return یار's suit low.
    for suit in Suit::ALL {
        if suit == trump {
            continue;
        }
        if mem.partner_strong[suit_idx(suit)] || mem.partner_led[suit_idx(suit)] {
            let cards: Vec<Card> = hand
                .iter()
                .copied()
                .filter(|c| c.suit == suit && view.rules.card_points(c.rank) == 0)
                .collect();
            if let Some(card) = cards.iter().min_by_key(|c| c.rank.strength()) {
                if !mem.opponent_void(me, suit) || unseen_trumps == 0 {
                    return *card;
                }
            }
        }
    }

    // Defenders: lead from a suit declarer is NOT void in, low, hoping
    // یار wins and points come home. Declarer team: lead low toward
    // یار's possible ace, avoid naked point-card leads (۱۰/۵ first is
    // usually lost to an ace).
    let mut candidates: Vec<Card> = hand.iter().copied().filter(|c| c.suit != trump).collect();
    if candidates.is_empty() {
        if let Some(ace) = my_trumps.iter().find(|c| c.rank == Rank::Ace) {
            return *ace;
        }
        return lowest(hand);
    }
    candidates.sort_by_key(|c| {
        let mut score = 0i32;
        score -= suit_len(hand, c.suit) as i32 * 5;
        score += c.rank.strength() as i32;
        score += view.rules.card_points(c.rank) as i32 * 4; // don't lead points away
        if mem.opponent_void(me, c.suit) && unseen_trumps > 0 {
            score += 40;
        }
        if !i_am_declarer_team && mem.is_void(declarer, c.suit) && unseen_trumps > 0 {
            score += 25; // declarer trumps it and banks the trick
        }
        if matches!(c.rank, Rank::King | Rank::Queen) {
            score += 20;
        }
        score
    });
    candidates[0]
}

// ------------------------------------------------------- casual (easy)

/// Legal cards a casual player might plausibly pick: everything except
/// absurd plays (throwing a side ace/point card into an opponent's
/// trick while a sane alternative exists, or trumping یار's winning
/// trick). Easy/medium difficulty randomises inside this set, so even
/// easy bots never waste an ace for no reason.
pub fn casual_hokm_cards(view: &PlayerView, trump: Suit) -> Vec<Card> {
    let legal = legal_cards(&view.own_hand, &view.current_trick);
    if view.current_trick.is_empty() {
        // Casual lead: cashing an ace is fine; leading king/queen
        // into the ace or the trump ace away is not, while a plain
        // low card exists (owner 2026-12-18).
        let has_low = legal.iter().any(|c| c.rank.strength() < Rank::Queen.strength());
        let sane: Vec<Card> = legal
            .iter()
            .copied()
            .filter(|c| {
                !(c.suit == trump && c.rank == Rank::Ace)
                    && !(has_low && matches!(c.rank, Rank::King | Rank::Queen))
            })
            .collect();
        return if sane.is_empty() { legal } else { sane };
    }
    let winner = trick_winner(&view.current_trick, trump).expect("trick not empty");
    let last = view.current_trick.len() + 1 == view.player_count as usize;
    let partner_winning = view.player_count == 4 && winner == view.seat.partner();
    let wins_with = |card: Card| {
        let mut trial = view.current_trick.clone();
        trial.push(PlayedCard {
            seat: view.seat,
            card,
        });
        trick_winner(&trial, trump) == Some(view.seat)
    };
    let has_low_duck = legal
        .iter()
        .any(|c| c.suit != trump && c.rank.strength() < Rank::Queen.strength());
    let can_win_cheap = legal
        .iter()
        .any(|c| wins_with(*c) && c.rank.strength() <= Rank::Queen.strength());
    let sane: Vec<Card> = legal
        .iter()
        .copied()
        .filter(|card| {
            let wins = wins_with(*card);
            if partner_winning {
                // Never overtake یار when a non-winning card exists,
                // even trump-led where every legal card is trump
                // (audit 2026-12-19).
                if wins && legal.iter().any(|c| !wins_with(*c)) {
                    return false;
                }
                if has_low_duck
                    && (card.suit == trump || card.rank.strength() >= Rank::Queen.strength())
                {
                    return false;
                }
                if card.suit == trump && view.current_trick[0].card.suit != trump {
                    return false;
                }
                return !(card.rank == Rank::Ace && !wins);
            }
            // Opponent winning: last to play must take the trick;
            // a cheap (queen-or-lower) win must be taken; honours
            // and trump are never shed while a low card exists.
            if last && legal.iter().any(|c| wins_with(*c)) && !wins {
                return false;
            }
            if can_win_cheap && !wins {
                return false;
            }
            if !wins && has_low_duck && card.rank.strength() >= Rank::Queen.strength() {
                return false;
            }
            if !wins && has_low_duck && card.suit == trump {
                return false;
            }
            true
        })
        .collect();
    if sane.is_empty() {
        legal
    } else {
        sane
    }
}

/// Shelem version of [`casual_hokm_cards`]: never feed آس/۱۰ to an
/// opponent's trick or trump یار's winner when an alternative exists.
pub fn casual_shelem_cards(view: &ShelemPlayerView, trump: Suit) -> Vec<Card> {
    let legal = legal_cards(&view.own_hand, &view.current_trick);
    if view.current_trick.is_empty() {
        let has_low = legal.iter().any(|c| {
            c.rank.strength() < Rank::Queen.strength()
                && view.rules.card_points(c.rank) == 0
        });
        let sane: Vec<Card> = legal
            .iter()
            .copied()
            .filter(|c| {
                !(has_low
                    && (matches!(c.rank, Rank::King | Rank::Queen)
                        || view.rules.card_points(c.rank) >= 10))
            })
            .collect();
        return if sane.is_empty() { legal } else { sane };
    }
    let winner = trick_winner(&view.current_trick, trump).expect("trick not empty");
    let last = view.current_trick.len() + 1 == view.player_count as usize;
    let partner_winning = view.player_count == 4 && winner == view.seat.partner();
    let wins_with = |card: Card| {
        let mut trial = view.current_trick.clone();
        trial.push(PlayedCard {
            seat: view.seat,
            card,
        });
        trick_winner(&trial, trump) == Some(view.seat)
    };
    let has_low_duck = legal.iter().any(|c| {
        c.suit != trump
            && view.rules.card_points(c.rank) == 0
            && c.rank.strength() < Rank::Queen.strength()
    });
    let can_win_cheap = legal
        .iter()
        .any(|c| wins_with(*c) && c.rank.strength() <= Rank::Queen.strength());
    let sane: Vec<Card> = legal
        .iter()
        .copied()
        .filter(|card| {
            let wins = wins_with(*card);
            let is_feed =
                matches!(card.rank, Rank::Ten | Rank::Five) && card.suit != trump;
            if partner_winning {
                // Persona mistakes must never overtake یار's winning
                // card when any non-winning legal card exists. This
                // includes trump-led tricks (where every legal card
                // is trump) and a point card that would feed points
                // only by taking the trick away from یار.
                if wins && legal.iter().any(|c| !wins_with(*c)) {
                    return false;
                }
                if has_low_duck && !(last && is_feed) {
                    if card.suit == trump
                        || view.rules.card_points(card.rank) > 0
                        || card.rank.strength() >= Rank::Queen.strength()
                    {
                        return false;
                    }
                }
                if card.suit == trump && view.current_trick[0].card.suit != trump {
                    return false;
                }
                return !(card.rank == Rank::Ace && !wins);
            }
            if last && legal.iter().any(|c| wins_with(*c)) && !wins {
                return false;
            }
            if can_win_cheap && !wins {
                return false;
            }
            if !wins && has_low_duck {
                if card.rank.strength() >= Rank::Queen.strength()
                    || view.rules.card_points(card.rank) > 0
                    || card.suit == trump
                {
                    return false;
                }
            }
            true
        })
        .collect();
    if sane.is_empty() {
        legal
    } else {
        sane
    }
}

// ------------------------------------------------- search (PIMC lookahead)
//
// Determinized Monte Carlo: sample the hidden hands many times,
// consistent with everything public (cards seen, hand counts, inferred
// voids), play each candidate card out to the end of the hand with the
// heuristic policy for every seat, and pick the card with the best
// average outcome. All candidates share the same sampled deals
// (common random numbers), which sharply reduces comparison noise.
// Deterministic: the sampler is seeded from the public view, so the
// same position always yields the same move. Endgames get many more
// samples, approaching exact solving.

struct XorShift(u64);
impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            let j = (self.next() % (i as u64 + 1)) as usize;
            v.swap(i, j);
        }
    }
}

fn view_seed(hand: &[Card], played: &[PlayedCard], trick: &[PlayedCard], seat: Seat) -> u64 {
    let mut h = 0xcbf29ce484222325u64 ^ (seat.0 as u64 + 1);
    let mut mix = |c: Card| {
        h ^= (c.suit as u64) * 16 + c.rank.strength() as u64;
        h = h.wrapping_mul(0x100000001b3);
    };
    hand.iter().for_each(|c| mix(*c));
    played.iter().for_each(|p| mix(p.card));
    trick.iter().for_each(|p| mix(p.card));
    if h == 0 {
        0x9E3779B97F4A7C15
    } else {
        h
    }
}

/// Sample hidden hands consistent with counts and inferred voids.
/// Returns hands for all seats (own hand as given) or None if the
/// constraints could not be satisfied after retries.
fn sample_hands(
    rng: &mut XorShift,
    me: Seat,
    own_hand: &[Card],
    hand_counts: [u8; 4],
    seen: &[[bool; 13]; 4],
    voids: &[[bool; 4]; 4],
    player_count: u8,
) -> Option<[Vec<Card>; 4]> {
    let unseen: Vec<Card> = full_deck()
        .into_iter()
        .filter(|c| !seen[suit_idx(c.suit)][c.rank as usize])
        .collect();
    // Unseen cards include undealt ones in 2-player games; only the
    // active opponents' hand counts are sampled out of that pool.
    let need: usize = Seat::active(player_count)
        .iter()
        .filter(|s| **s != me)
        .map(|s| hand_counts[s.index()] as usize)
        .sum();
    if unseen.len() < need {
        return None;
    }
    for _ in 0..64 {
        let mut pool = unseen.clone();
        rng.shuffle(&mut pool);
        let mut hands: [Vec<Card>; 4] = Default::default();
        hands[me.index()] = own_hand.to_vec();
        // Most-constrained seats first: fill seats with known voids by
        // picking only allowed suits; simple greedy with restarts.
        let mut ok = true;
        let mut seats: Vec<Seat> = Seat::active(player_count)
            .iter()
            .copied()
            .filter(|s| *s != me)
            .collect();
        seats.sort_by_key(|s| std::cmp::Reverse(voids[s.index()].iter().filter(|v| **v).count()));
        for seat in seats {
            let n = hand_counts[seat.index()] as usize;
            let mut taken = 0;
            let mut i = 0;
            while taken < n && i < pool.len() {
                if !voids[seat.index()][suit_idx(pool[i].suit)] {
                    hands[seat.index()].push(pool.remove(i));
                    taken += 1;
                } else {
                    i += 1;
                }
            }
            if taken < n {
                ok = false;
                break;
            }
        }
        if ok {
            return Some(hands);
        }
    }
    None
}

/// Candidate cards worth evaluating: heuristic pick plus, per suit,
/// lowest/highest and honours — equivalent low cards need one slot.
fn candidates(legal: &[Card], heuristic: Card) -> Vec<Card> {
    let mut out: Vec<Card> = vec![heuristic];
    for suit in Suit::ALL {
        let mut in_suit: Vec<Card> = legal.iter().copied().filter(|c| c.suit == suit).collect();
        in_suit.sort_by_key(|c| c.rank.strength());
        if let (Some(lo), Some(hi)) = (in_suit.first(), in_suit.last()) {
            for c in [*lo, *hi] {
                if !out.contains(&c) {
                    out.push(c);
                }
            }
        }
        for c in in_suit {
            if c.rank.strength() >= Rank::Queen.strength() && !out.contains(&c) {
                out.push(c);
            }
        }
    }
    out.truncate(6);
    if !out.contains(&heuristic) {
        out.push(heuristic);
    }
    out
}

fn samples_for(hand_len: usize) -> usize {
    match hand_len {
        0..=3 => 128,
        4..=5 => 64,
        6..=8 => 36,
        _ => 20,
    }
}

/// Owner 2026-12-18 hard rule: sampling noise must never talk the
/// bot out of an obvious win. If the heuristic card currently wins
/// the trick against an opponent and is queen-or-lower (or we are
/// last to play, so the win is guaranteed), play it — no search.
fn obvious_win(
    trick: &[PlayedCard],
    seat: Seat,
    player_count: u8,
    trump: Suit,
    heuristic: Card,
) -> bool {
    if trick.is_empty() {
        return false;
    }
    let winner = trick_winner(trick, trump);
    if winner == Some(seat) || (player_count == 4 && winner == Some(seat.partner())) {
        return false;
    }
    let mut trial = trick.to_vec();
    trial.push(PlayedCard {
        seat,
        card: heuristic,
    });
    trick_winner(&trial, trump) == Some(seat)
        && (heuristic.rank.strength() <= Rank::Queen.strength()
            || trick.len() + 1 == player_count as usize)
}

fn choose_card(view: &PlayerView, trump: Suit, tricks_won: [u8; 2]) -> Card {
    let heuristic = choose_card_heuristic(view, trump, tricks_won);
    // یار already winning: the duck is a hard rule, not a search
    // decision — sampling noise must never talk the bot into
    // wasting a high card over یار (owner 2026-12-13).
    if view.player_count == 4
        && trick_winner(&view.current_trick, trump) == Some(view.seat.partner())
    {
        return heuristic;
    }
    if obvious_win(&view.current_trick, view.seat, view.player_count, trump, heuristic) {
        return heuristic;
    }
    let legal = legal_cards(&view.own_hand, &view.current_trick);
    if legal.len() <= 1 {
        return heuristic;
    }
    let mem = Memory::new(
        &view.played_cards,
        &view.current_trick,
        &view.own_hand,
        view.seat,
        trump,
        view.player_count,
    );
    let cands = candidates(&legal, heuristic);
    let mut rng = XorShift(view_seed(
        &view.own_hand,
        &view.played_cards,
        &view.current_trick,
        view.seat,
    ));
    let mut totals = vec![0f64; cands.len()];
    let mut used = 0usize;
    for _ in 0..samples_for(view.own_hand.len()) {
        let Some(hands) = sample_hands(
            &mut rng,
            view.seat,
            &view.own_hand,
            view.hand_counts,
            &mem.seen,
            &mem.voids,
            view.player_count,
        ) else {
            continue;
        };
        used += 1;
        for (i, cand) in cands.iter().enumerate() {
            totals[i] += simulate_hokm(view, trump, tricks_won, hands.clone(), *cand);
        }
    }
    if used == 0 {
        return heuristic;
    }
    // Small prior for the heuristic pick breaks near-ties toward the
    // human-like move and guards against sampling noise.
    let best = cands
        .iter()
        .enumerate()
        .max_by(|a, b| {
            let va = totals[a.0] / used as f64 + if *a.1 == heuristic { 0.02 } else { 0.0 };
            let vb = totals[b.0] / used as f64 + if *b.1 == heuristic { 0.02 } else { 0.0 };
            va.partial_cmp(&vb).unwrap()
        })
        .map(|(_, c)| *c)
        .unwrap();
    best
}

/// Play out the rest of the round; value from `view.seat`'s team:
/// round points (kot/hakem-kot aware) dominate, trick margin breaks ties.
fn simulate_hokm(
    view: &PlayerView,
    trump: Suit,
    tricks_won: [u8; 2],
    mut hands: [Vec<Card>; 4],
    first: Card,
) -> f64 {
    let me = view.seat;
    let mut tricks = tricks_won;
    let mut played = view.played_cards.clone();
    let mut trick = view.current_trick.clone();
    let mut turn = me;
    let mut pending = Some(first);
    loop {
        if trick.len() == view.player_count as usize {
            let winner = trick_winner(&trick, trump).unwrap();
            tricks[winner.team().index()] += 1;
            played.append(&mut trick);
            if tricks[0] >= view.rules.tricks_to_win_round || tricks[1] >= view.rules.tricks_to_win_round || hands.iter().all(|h| h.is_empty()) {
                break;
            }
            turn = winner;
            continue;
        }
        if hands[turn.index()].is_empty() {
            break;
        }
        let card = if turn == me {
            if let Some(c) = pending.take() {
                c
            } else {
                let v = sim_hokm_view(view, trump, tricks, &hands, &trick, &played, turn);
                choose_card_heuristic(&v, trump, tricks)
            }
        } else {
            let v = sim_hokm_view(view, trump, tricks, &hands, &trick, &played, turn);
            choose_card_heuristic(&v, trump, tricks)
        };
        hands[turn.index()].retain(|c| *c != card);
        trick.push(PlayedCard { seat: turn, card });
        turn = turn.next_for(view.player_count);
    }
    let my = tricks[me.team().index()] as f64;
    let opp = tricks[me.team().other().index()] as f64;
    let hakem_team = view.hakem.team();
    let need = view.rules.tricks_to_win_round as f64;
    let round_points = |team_tricks: f64, other: f64, is_hakem: bool| -> f64 {
        if team_tricks >= need {
            if other == 0.0 {
                if is_hakem {
                    view.rules.kot_points as f64
                } else {
                    view.rules.hakem_kot_points as f64
                }
            } else {
                view.rules.normal_win_points as f64
            }
        } else if other >= need && team_tricks == 0.0 && is_hakem {
            -(view.rules.hakem_kot_points as f64)
        } else if other >= need && team_tricks == 0.0 {
            -(view.rules.kot_points as f64)
        } else if other >= need {
            -(view.rules.normal_win_points as f64)
        } else {
            0.0
        }
    };
    let pts = round_points(my, opp, hakem_team == me.team());
    // Kot threat: keeping opponents at 0 / avoiding being shut out.
    let kot_pressure = if opp == 0.0 {
        0.15
    } else if my == 0.0 {
        -0.15
    } else {
        0.0
    };
    // Match score matters (audit 2026-12-19): at match point a
    // safe normal win beats a risky kot line, and conceding the
    // round loses the match.
    let target = view.rules.match_target_points as f64;
    let my_score = view.scores[me.team().index()] as f64;
    let opp_score = view.scores[me.team().other().index()] as f64;
    if pts > 0.0 && my_score + pts >= target {
        return 100.0 + (my - opp) * 0.1;
    }
    if pts < 0.0 && opp_score - pts >= target {
        return -100.0 + (my - opp) * 0.1;
    }
    pts * 4.0 + (my - opp) + kot_pressure
}

fn sim_hokm_view(
    base: &PlayerView,
    trump: Suit,
    tricks: [u8; 2],
    hands: &[Vec<Card>; 4],
    trick: &[PlayedCard],
    played: &[PlayedCard],
    seat: Seat,
) -> PlayerView {
    PlayerView {
        seat,
        rules: base.rules.clone(),
        player_count: base.player_count,
        round: base.round,
        hakem: base.hakem,
        scores: base.scores,
        phase: ViewPhase::Playing {
            trump,
            leader: trick.first().map(|p| p.seat).unwrap_or(seat),
            turn: seat,
            tricks_won: tricks,
        },
        hand_counts: [
            hands[0].len() as u8,
            hands[1].len() as u8,
            hands[2].len() as u8,
            hands[3].len() as u8,
        ],
        own_hand: hands[seat.index()].clone(),
        current_trick: trick.to_vec(),
        last_trick: None,
        played_cards: played.to_vec(),
    }
}

fn choose_shelem_card(
    view: &ShelemPlayerView,
    trump: Suit,
    declarer: Seat,
    bid: u32,
    points_taken: [u32; 2],
) -> Card {
    let heuristic = choose_shelem_card_heuristic(view, trump, declarer, bid, points_taken);
    // Same hard rule as Hokm: یار winning -> heuristic duck/feed,
    // no Monte Carlo override wasting آس/شاه/حکم.
    if view.player_count == 4
        && trick_winner(&view.current_trick, trump) == Some(view.seat.partner())
    {
        return heuristic;
    }
    if obvious_win(&view.current_trick, view.seat, view.player_count, trump, heuristic) {
        return heuristic;
    }
    let legal = legal_cards(&view.own_hand, &view.current_trick);
    if legal.len() <= 1 {
        return heuristic;
    }
    let mut mem = Memory::new(
        &view.played_cards,
        &view.current_trick,
        &view.own_hand,
        view.seat,
        trump,
        view.player_count,
    );
    mem.mark_seen(&view.own_discards);
    let cands = candidates(&legal, heuristic);
    let mut rng = XorShift(view_seed(
        &view.own_hand,
        &view.played_cards,
        &view.current_trick,
        view.seat,
    ));
    let mut totals = vec![0f64; cands.len()];
    let mut used = 0usize;
    for _ in 0..samples_for(view.own_hand.len()) {
        let Some(hands) = sample_hands(
            &mut rng,
            view.seat,
            &view.own_hand,
            view.hand_counts,
            &mem.seen,
            &mem.voids,
            view.player_count,
        ) else {
            continue;
        };
        used += 1;
        for (i, cand) in cands.iter().enumerate() {
            totals[i] += simulate_shelem(
                view,
                trump,
                declarer,
                bid,
                points_taken,
                hands.clone(),
                *cand,
            );
        }
    }
    if used == 0 {
        return heuristic;
    }
    cands
        .iter()
        .enumerate()
        .max_by(|a, b| {
            let va = totals[a.0] / used as f64 + if *a.1 == heuristic { 0.3 } else { 0.0 };
            let vb = totals[b.0] / used as f64 + if *b.1 == heuristic { 0.3 } else { 0.0 };
            va.partial_cmp(&vb).unwrap()
        })
        .map(|(_, c)| *c)
        .unwrap()
}

/// Play out the hand; value = point margin for my team plus a large
/// term for making/failing the bid (and shelem).
fn simulate_shelem(
    view: &ShelemPlayerView,
    trump: Suit,
    declarer: Seat,
    bid: u32,
    points_taken: [u32; 2],
    mut hands: [Vec<Card>; 4],
    first: Card,
) -> f64 {
    let me = view.seat;
    let rules = &view.rules;
    let mut points = points_taken;
    // Declarer knows their buried discards (own_discards): count
    // their value toward the bid margin instead of guessing.
    if me == declarer && rules.discards_to_declarer && !view.own_discards.is_empty() {
        points[declarer.team().index()] += rules.trick_points
            + view
                .own_discards
                .iter()
                .map(|c| rules.card_points(c.rank))
                .sum::<u32>();
    }
    let mut tricks = [0u8; 2];
    if let ShelemViewPhase::Playing { tricks_won, .. } = &view.phase {
        tricks = *tricks_won;
    }
    let mut played = view.played_cards.clone();
    let mut trick = view.current_trick.clone();
    let mut turn = me;
    let mut pending = Some(first);
    loop {
        if trick.len() == view.player_count as usize {
            let winner = trick_winner(&trick, trump).unwrap();
            tricks[winner.team().index()] += 1;
            let pts: u32 = trick.iter().map(|p| rules.card_points(p.card.rank)).sum();
            points[winner.team().index()] += pts + rules.trick_points;
            played.append(&mut trick);
            if hands.iter().all(|h| h.is_empty()) {
                break;
            }
            turn = winner;
            continue;
        }
        if hands[turn.index()].is_empty() {
            break;
        }
        let card = if turn == me {
            pending.take().unwrap_or_else(|| {
                let v = sim_shelem_view(
                    view, trump, declarer, bid, points, tricks, &hands, &trick, &played, turn,
                );
                choose_shelem_card_heuristic(&v, trump, declarer, bid, points)
            })
        } else {
            let v = sim_shelem_view(
                view, trump, declarer, bid, points, tricks, &hands, &trick, &played, turn,
            );
            choose_shelem_card_heuristic(&v, trump, declarer, bid, points)
        };
        hands[turn.index()].retain(|c| *c != card);
        trick.push(PlayedCard { seat: turn, card });
        turn = turn.next_for(view.player_count);
    }
    let my = points[me.team().index()] as f64;
    let opp = points[me.team().other().index()] as f64;
    let decl_pts = points[declarer.team().index()] as f64;
    let decl_tricks = tricks[declarer.team().index()];
    let mut value = my - opp;
    // Bid outcome dominates raw margin near the threshold.
    let margin = decl_pts - bid as f64;
    let bid_term = if decl_tricks >= rules.cards_per_player {
        120.0 // shelem
    } else if margin >= 0.0 {
        40.0 + margin.min(30.0)
    } else {
        -40.0 + margin.max(-30.0)
    };
    if declarer.team() == me.team() {
        value += bid_term;
    } else {
        value -= bid_term;
    }
    value
}

#[allow(clippy::too_many_arguments)]
fn sim_shelem_view(
    base: &ShelemPlayerView,
    trump: Suit,
    declarer: Seat,
    bid: u32,
    points: [u32; 2],
    tricks: [u8; 2],
    hands: &[Vec<Card>; 4],
    trick: &[PlayedCard],
    played: &[PlayedCard],
    seat: Seat,
) -> ShelemPlayerView {
    ShelemPlayerView {
        seat,
        player_count: base.player_count,
        hand: base.hand,
        dealer: base.dealer,
        scores: base.scores,
        rules: base.rules.clone(),
        phase: ShelemViewPhase::Playing {
            declarer,
            bid,
            trump: Some(trump),
            leader: trick.first().map(|p| p.seat).unwrap_or(seat),
            turn: seat,
            tricks_won: tricks,
            points_taken: points,
        },
        hand_counts: [
            hands[0].len() as u8,
            hands[1].len() as u8,
            hands[2].len() as u8,
            hands[3].len() as u8,
        ],
        own_hand: hands[seat.index()].clone(),
        widow_count: 0,
        current_trick: trick.to_vec(),
        last_trick: None,
        played_cards: played.to_vec(),
        own_discards: if seat == declarer {
            base.own_discards.clone()
        } else {
            Vec::new()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hokm::{apply_with_events, new_match};
    use crate::projection::project;
    use crate::ruleset::{HokmRuleSet, ShelemRuleSet};
    use crate::seat::Team;

    fn pc(seat: u8, suit: Suit, rank: Rank) -> PlayedCard {
        PlayedCard {
            seat: Seat(seat),
            card: Card::new(suit, rank),
        }
    }

    fn hokm_view(hand: Vec<Card>, trick: Vec<PlayedCard>, played: Vec<PlayedCard>) -> PlayerView {
        PlayerView {
            seat: Seat(0),
            rules: HokmRuleSet::default(),
            player_count: 4,
            round: 1,
            hakem: Seat(0),
            scores: [0, 0],
            phase: ViewPhase::Playing {
                trump: Suit::Spades,
                leader: trick.first().map(|p| p.seat).unwrap_or(Seat(0)),
                turn: Seat(0),
                tricks_won: [0, 0],
            },
            hand_counts: [hand.len() as u8, 0, 0, 0],
            own_hand: hand,
            current_trick: trick,
            last_trick: None,
            played_cards: played,
        }
    }

    /// Owner's example: void in led suit, opponent led the king — the
    /// bot must CUT with a small trump, not throw its side ace.
    #[test]
    fn void_bot_cuts_instead_of_wasting_side_ace_hokm() {
        let view = hokm_view(
            vec![
                Card::new(Suit::Diamonds, Rank::Ace),
                Card::new(Suit::Spades, Rank::Three),
                Card::new(Suit::Clubs, Rank::Seven),
            ],
            vec![pc(1, Suit::Hearts, Rank::King)],
            vec![],
        );
        let action = choose_action(&view).unwrap();
        assert_eq!(
            action,
            Action::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Spades, Rank::Three),
            },
            "must cut with low trump, not waste the ace"
        );
    }

    /// Owner 2026-12-18: «میتونه ببره ولی نمیبره» — even on a low
    /// lead, a small trump cuts and takes the trick.
    #[test]
    fn void_bot_cuts_low_lead_with_small_trump_hokm() {
        let view = hokm_view(
            vec![
                Card::new(Suit::Diamonds, Rank::Ace),
                Card::new(Suit::Spades, Rank::Three),
                Card::new(Suit::Clubs, Rank::Seven),
            ],
            vec![pc(1, Suit::Hearts, Rank::Four)],
            vec![],
        );
        let action = choose_action(&view).unwrap();
        assert_eq!(
            action,
            Action::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Spades, Rank::Three),
            }
        );
    }

    /// یار winning: never trump over یار, never throw the ace.
    #[test]
    fn partner_winning_never_trumps_or_wastes_ace_hokm() {
        let view = hokm_view(
            vec![
                Card::new(Suit::Diamonds, Rank::Ace),
                Card::new(Suit::Spades, Rank::Three),
                Card::new(Suit::Clubs, Rank::Seven),
            ],
            vec![
                pc(2, Suit::Hearts, Rank::Ace),
                pc(1, Suit::Hearts, Rank::Five),
            ],
            vec![],
        );
        let action = choose_action(&view).unwrap();
        assert_eq!(
            action,
            Action::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Clubs, Rank::Seven),
            }
        );
    }

    /// Card counting: the ace of hearts already fell, so our king is a
    /// master and gets cashed on lead.
    #[test]
    fn counting_cashes_master_king_after_ace_fell() {
        let played = vec![
            pc(1, Suit::Hearts, Rank::Ace),
            pc(0, Suit::Hearts, Rank::Two),
            pc(3, Suit::Hearts, Rank::Three),
            pc(2, Suit::Hearts, Rank::Four),
        ];
        let view = hokm_view(
            vec![
                Card::new(Suit::Hearts, Rank::King),
                Card::new(Suit::Clubs, Rank::Nine),
                Card::new(Suit::Diamonds, Rank::Eight),
            ],
            vec![],
            played,
        );
        let action = choose_action(&view).unwrap();
        assert_eq!(
            action,
            Action::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Hearts, Rank::King),
            }
        );
    }

    /// Void inference: opponent seat 1 showed void in hearts, so do
    /// NOT lead the ace of hearts into their trump.
    #[test]
    fn void_inference_avoids_leading_ace_into_opponent_void() {
        let played = vec![
            pc(2, Suit::Hearts, Rank::King),
            pc(1, Suit::Clubs, Rank::Two), // seat 1 void in hearts
            pc(0, Suit::Hearts, Rank::Three),
            pc(3, Suit::Hearts, Rank::Four),
        ];
        let view = hokm_view(
            vec![
                Card::new(Suit::Hearts, Rank::Ace),
                Card::new(Suit::Diamonds, Rank::Nine),
                Card::new(Suit::Diamonds, Rank::Seven),
                Card::new(Suit::Clubs, Rank::Eight),
            ],
            vec![],
            played,
        );
        let action = choose_action(&view).unwrap();
        assert_ne!(
            action,
            Action::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Hearts, Rank::Ace),
            },
            "ace would be trumped by the void opponent"
        );
    }

    fn shelem_view(hand: Vec<Card>, trick: Vec<PlayedCard>) -> ShelemPlayerView {
        ShelemPlayerView {
            seat: Seat(0),
            player_count: 4,
            hand: 1,
            dealer: Seat(1),
            scores: [0, 0],
            rules: ShelemRuleSet::default(),
            phase: ShelemViewPhase::Playing {
                declarer: Seat(1),
                bid: 110,
                trump: Some(Suit::Spades),
                leader: trick.first().map(|p| p.seat).unwrap_or(Seat(0)),
                turn: Seat(0),
                tricks_won: [0, 0],
                points_taken: [0, 0],
            },
            hand_counts: [hand.len() as u8, 0, 0, 0],
            own_hand: hand,
            widow_count: 0,
            current_trick: trick,
            last_trick: None,
            played_cards: vec![],
            own_discards: vec![],
        }
    }

    /// Shelem version of the owner's example: point trick (king + ۱۰),
    /// void — cut with small trump, keep آس and ۱۰.
    #[test]
    fn void_bot_cuts_point_trick_instead_of_wasting_ace_shelem() {
        let view = shelem_view(
            vec![
                Card::new(Suit::Diamonds, Rank::Ace),
                Card::new(Suit::Clubs, Rank::Ten),
                Card::new(Suit::Spades, Rank::Three),
            ],
            vec![
                pc(1, Suit::Hearts, Rank::King),
                pc(2, Suit::Hearts, Rank::Ten),
            ],
        );
        let action = choose_shelem_action(&view).unwrap();
        assert_eq!(
            action,
            ShelemAction::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Spades, Rank::Three),
            }
        );
    }

    /// Shelem owner 2026-12-18: small trump cuts even a low lead;
    /// آس/۱۰ stay in hand.
    #[test]
    fn shelem_cuts_low_lead_with_small_trump_keeps_ace_ten() {
        let view = shelem_view(
            vec![
                Card::new(Suit::Diamonds, Rank::Ace),
                Card::new(Suit::Clubs, Rank::Ten),
                Card::new(Suit::Diamonds, Rank::Seven),
                Card::new(Suit::Spades, Rank::Three),
            ],
            vec![pc(1, Suit::Hearts, Rank::Four)],
        );
        let action = choose_shelem_action(&view).unwrap();
        assert_eq!(
            action,
            ShelemAction::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Spades, Rank::Three),
            }
        );
    }

    /// Shelem: یار winning safely (last to play) — feed the ۱۰.
    #[test]
    fn shelem_feeds_ten_to_partner_winning_trick() {
        let view = shelem_view(
            vec![
                Card::new(Suit::Clubs, Rank::Ten),
                Card::new(Suit::Diamonds, Rank::Seven),
                Card::new(Suit::Spades, Rank::Three),
            ],
            vec![
                pc(2, Suit::Hearts, Rank::Ace),
                pc(1, Suit::Hearts, Rank::Five),
                pc(3, Suit::Hearts, Rank::Nine),
            ],
        );
        let action = choose_shelem_action(&view).unwrap();
        assert_eq!(
            action,
            ShelemAction::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Clubs, Rank::Ten),
            }
        );
    }


    /// Owner 2026-12-13: یار winning but not yet safe (opponent
    /// still to play) — duck low, never "secure" with the ace.
    #[test]
    fn partner_winning_unsafe_ducks_low_not_ace_hokm() {
        let view = hokm_view(
            vec![
                Card::new(Suit::Hearts, Rank::Ace),
                Card::new(Suit::Hearts, Rank::King),
                Card::new(Suit::Hearts, Rank::Three),
            ],
            vec![
                pc(2, Suit::Hearts, Rank::Jack),
                pc(3, Suit::Hearts, Rank::Five),
            ],
            vec![],
        );
        assert_eq!(
            choose_action(&view).unwrap(),
            Action::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Hearts, Rank::Three),
            }
        );
    }

    /// Shelem, یار winning but unsafe: no king/۱۰ feed, duck low.
    #[test]
    fn shelem_partner_winning_unsafe_ducks_low() {
        let view = shelem_view(
            vec![
                Card::new(Suit::Hearts, Rank::King),
                Card::new(Suit::Hearts, Rank::Ten),
                Card::new(Suit::Hearts, Rank::Three),
            ],
            vec![
                pc(2, Suit::Hearts, Rank::Jack),
                pc(3, Suit::Hearts, Rank::Five),
            ],
        );
        assert_eq!(
            choose_shelem_action(&view).unwrap(),
            ShelemAction::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Hearts, Rank::Three),
            }
        );
    }

    /// Shelem, یار winning safely: feed the ۱۰, keep the ace.
    #[test]
    fn shelem_partner_winning_safe_feeds_ten_not_ace() {
        let view = shelem_view(
            vec![
                Card::new(Suit::Diamonds, Rank::Ace),
                Card::new(Suit::Clubs, Rank::Ten),
                Card::new(Suit::Diamonds, Rank::Seven),
            ],
            vec![
                pc(2, Suit::Hearts, Rank::Ace),
                pc(3, Suit::Hearts, Rank::Five),
                pc(1, Suit::Hearts, Rank::Nine),
            ],
        );
        assert_eq!(
            choose_shelem_action(&view).unwrap(),
            ShelemAction::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Clubs, Rank::Ten),
            }
        );
    }

    /// Easy/medium casual sets: ducking under یار offers only the
    /// low card, never شاه/آس/حکم.
    #[test]
    fn casual_partner_winning_only_low_duck() {
        let view = hokm_view(
            vec![
                Card::new(Suit::Diamonds, Rank::Ace),
                Card::new(Suit::Clubs, Rank::King),
                Card::new(Suit::Spades, Rank::Three),
                Card::new(Suit::Clubs, Rank::Seven),
            ],
            vec![
                pc(2, Suit::Hearts, Rank::Ace),
                pc(3, Suit::Hearts, Rank::Five),
            ],
            vec![],
        );
        assert_eq!(
            casual_hokm_cards(&view, Suit::Spades),
            vec![Card::new(Suit::Clubs, Rank::Seven)]
        );
        let sview = shelem_view(
            vec![
                Card::new(Suit::Diamonds, Rank::Ace),
                Card::new(Suit::Clubs, Rank::Ten),
                Card::new(Suit::Spades, Rank::Three),
                Card::new(Suit::Clubs, Rank::Seven),
            ],
            vec![
                pc(2, Suit::Hearts, Rank::Jack),
                pc(3, Suit::Hearts, Rank::Five),
            ],
        );
        assert_eq!(
            casual_shelem_cards(&sview, Suit::Spades),
            vec![Card::new(Suit::Clubs, Rank::Seven)]
        );
    }

    /// Persona mistakes in Shelem must not come over یار's winner:
    /// neither with a higher trump on a trump lead, nor with the ace
    /// when a non-winning honour/point card can be ducked instead.
    #[test]
    fn casual_shelem_never_overtakes_partner_winner() {
        let trump_led = shelem_view(
            vec![
                Card::new(Suit::Spades, Rank::King),
                Card::new(Suit::Spades, Rank::Three),
            ],
            vec![
                pc(2, Suit::Spades, Rank::Queen),
                pc(3, Suit::Spades, Rank::Five),
            ],
        );
        assert_eq!(
            casual_shelem_cards(&trump_led, Suit::Spades),
            vec![Card::new(Suit::Spades, Rank::Three)]
        );

        let ace_over_partner = shelem_view(
            vec![
                Card::new(Suit::Hearts, Rank::Ace),
                Card::new(Suit::Hearts, Rank::Queen),
                Card::new(Suit::Hearts, Rank::Ten),
            ],
            vec![
                pc(2, Suit::Hearts, Rank::King),
                pc(3, Suit::Hearts, Rank::Five),
            ],
        );
        let casual = casual_shelem_cards(&ace_over_partner, Suit::Spades);
        assert!(!casual.contains(&Card::new(Suit::Hearts, Rank::Ace)));
        assert!(casual.contains(&Card::new(Suit::Hearts, Rank::Queen)));
    }

    /// Casual (easy) set never contains the ace-wasting play.
    #[test]
    fn casual_set_excludes_ace_waste() {
        let view = hokm_view(
            vec![
                Card::new(Suit::Diamonds, Rank::Ace),
                Card::new(Suit::Spades, Rank::Three),
                Card::new(Suit::Clubs, Rank::Seven),
            ],
            vec![pc(1, Suit::Hearts, Rank::King)],
            vec![],
        );
        let casual = casual_hokm_cards(&view, Suit::Spades);
        assert!(!casual.contains(&Card::new(Suit::Diamonds, Rank::Ace)));
        assert!(casual.contains(&Card::new(Suit::Spades, Rank::Three)));
    }


    /// Owner 2026-12-18: «برای رد دادن شاه و بی‌بی می‌ده» — when the
    /// trick cannot be won, shed the smallest worthless card and
    /// keep شاه/بی‌بی/آس, in both trick games.
    #[test]
    fn discard_never_sheds_king_queen_ace_while_low_card_exists() {
        // Hokm, following suit under the ace: duck the 3, keep Q/K.
        let view = hokm_view(
            vec![
                Card::new(Suit::Hearts, Rank::King),
                Card::new(Suit::Hearts, Rank::Queen),
                Card::new(Suit::Hearts, Rank::Three),
            ],
            vec![pc(1, Suit::Hearts, Rank::Ace)],
            vec![],
        );
        assert_eq!(
            choose_action(&view).unwrap(),
            Action::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Hearts, Rank::Three),
            }
        );
        // Hokm, void against trump ace: shed the 7, keep Q/K/A.
        let view = hokm_view(
            vec![
                Card::new(Suit::Diamonds, Rank::Ace),
                Card::new(Suit::Clubs, Rank::King),
                Card::new(Suit::Clubs, Rank::Queen),
                Card::new(Suit::Clubs, Rank::Seven),
            ],
            vec![
                pc(1, Suit::Hearts, Rank::King),
                pc(3, Suit::Spades, Rank::Ace),
            ],
            vec![],
        );
        assert_eq!(
            choose_action(&view).unwrap(),
            Action::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Clubs, Rank::Seven),
            }
        );
        // Shelem, following suit under the ace: duck the 3.
        let view = shelem_view(
            vec![
                Card::new(Suit::Hearts, Rank::King),
                Card::new(Suit::Hearts, Rank::Queen),
                Card::new(Suit::Hearts, Rank::Three),
            ],
            vec![pc(1, Suit::Hearts, Rank::Ace)],
        );
        assert_eq!(
            choose_shelem_action(&view).unwrap(),
            ShelemAction::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Hearts, Rank::Three),
            }
        );
        // Casual sets (easy/medium + online mistakes) agree.
        let view = hokm_view(
            vec![
                Card::new(Suit::Hearts, Rank::King),
                Card::new(Suit::Hearts, Rank::Queen),
                Card::new(Suit::Hearts, Rank::Three),
            ],
            vec![pc(1, Suit::Hearts, Rank::Ace)],
            vec![],
        );
        assert_eq!(
            casual_hokm_cards(&view, Suit::Spades),
            vec![Card::new(Suit::Hearts, Rank::Three)]
        );
    }

    /// Owner 2026-12-18: last to play and able to win — always take
    /// the trick with the cheapest winning card, both trick games,
    /// and casual sets contain only winning cards then.
    #[test]
    fn last_to_play_always_takes_winnable_trick() {
        let trick = vec![
            pc(1, Suit::Hearts, Rank::King),
            pc(2, Suit::Hearts, Rank::Five),
            pc(3, Suit::Hearts, Rank::Nine),
        ];
        let hand = vec![
            Card::new(Suit::Hearts, Rank::Ace),
            Card::new(Suit::Hearts, Rank::Three),
            Card::new(Suit::Clubs, Rank::Seven),
        ];
        let view = hokm_view(hand.clone(), trick.clone(), vec![]);
        assert_eq!(
            choose_action(&view).unwrap(),
            Action::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Hearts, Rank::Ace),
            }
        );
        assert_eq!(
            casual_hokm_cards(&view, Suit::Spades),
            vec![Card::new(Suit::Hearts, Rank::Ace)]
        );
        let view = shelem_view(hand, trick);
        assert_eq!(
            choose_shelem_action(&view).unwrap(),
            ShelemAction::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Hearts, Rank::Ace),
            }
        );
    }

    /// Covering second-hand with the queen is always done — the bot
    /// no longer ducks a low lead it can beat cheaply.
    #[test]
    fn covers_low_lead_with_queen_second_hand() {
        let view = hokm_view(
            vec![
                Card::new(Suit::Hearts, Rank::Queen),
                Card::new(Suit::Hearts, Rank::Three),
                Card::new(Suit::Clubs, Rank::Seven),
            ],
            vec![pc(1, Suit::Hearts, Rank::Ten)],
            vec![],
        );
        assert_eq!(
            choose_action(&view).unwrap(),
            Action::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Hearts, Rank::Queen),
            }
        );
    }

    fn haft_view(hand: Vec<Card>, table: Vec<Card>) -> HaftVaChaharPlayerView {
        HaftVaChaharPlayerView {
            seat: Seat(0),
            player_count: 4,
            hand: 1,
            dealer: Seat(1),
            scores: [0, 0],
            rules: crate::ruleset::HaftVaChaharRuleSet::default(),
            own_hand: hand,
            hand_counts: [4, 4, 4, 4],
            table,
            deck_count: 32,
            captured_counts: [0, 0],
            captured_clubs: [0, 0],
            surs: [0, 0],
            hand_points: [0, 0],
            deal_number: 1,
            turn: Some(Seat(0)),
            last_capturer: None,
            last_play: None,
            winner: None,
        }
    }

    /// هفت‌وچهار owner 2026-12-18: trail the smallest worthless
    /// card, keep شاه/بی‌بی/آس/سرباز; capture when able instead of
    /// shedding an honour.
    #[test]
    fn haft_trails_low_card_keeps_honours_and_captures() {
        // No capture available: trail the 3, never Q/K/A.
        let view = haft_view(
            vec![
                Card::new(Suit::Hearts, Rank::King),
                Card::new(Suit::Hearts, Rank::Queen),
                Card::new(Suit::Diamonds, Rank::Ace),
                Card::new(Suit::Hearts, Rank::Three),
            ],
            vec![Card::new(Suit::Clubs, Rank::Nine)],
        );
        assert_eq!(
            choose_haft_va_chahar_action(&view).unwrap(),
            HaftAction::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Hearts, Rank::Three),
                capture: Vec::new(),
            }
        );
        // Capture available with a numeral: take it (6+5=11).
        let view = haft_view(
            vec![
                Card::new(Suit::Hearts, Rank::Queen),
                Card::new(Suit::Hearts, Rank::Six),
                Card::new(Suit::Diamonds, Rank::Ace),
                Card::new(Suit::Hearts, Rank::Three),
            ],
            vec![
                Card::new(Suit::Clubs, Rank::Five),
                Card::new(Suit::Clubs, Rank::Nine),
            ],
        );
        match choose_haft_va_chahar_action(&view).unwrap() {
            HaftAction::PlayCard { card, capture, .. } => {
                assert_eq!(card, Card::new(Suit::Hearts, Rank::Six));
                assert_eq!(capture, vec![Card::new(Suit::Clubs, Rank::Five)]);
            }
            #[allow(unreachable_patterns)]
            other => panic!("expected capture, got {other:?}"),
        }
        // must_capture binds the chosen card, not the whole hand:
        // a Jack sweep of a lone pointless 3 is a poor capture, so
        // the professional bot trails another card instead.
        let view = haft_view(
            vec![
                Card::new(Suit::Diamonds, Rank::Jack),
                Card::new(Suit::Hearts, Rank::Three),
                Card::new(Suit::Hearts, Rank::Queen),
            ],
            vec![Card::new(Suit::Clubs, Rank::Three)],
        );
        assert!(view.rules.must_capture);
        assert_eq!(
            choose_haft_va_chahar_action(&view).unwrap(),
            HaftAction::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Hearts, Rank::Three),
                capture: Vec::new(),
            }
        );
        // Regression: when trailing past a poor Jack sweep, the
        // trail card itself must have no capture. Here the 8 could
        // capture the 3 and scores cheaper as a trail than the 7 of
        // clubs, but playing it without capturing is MustCapture;
        // the only legal trail is the 7.
        let view = haft_view(
            vec![
                Card::new(Suit::Diamonds, Rank::Jack),
                Card::new(Suit::Hearts, Rank::Eight),
                Card::new(Suit::Clubs, Rank::Seven),
            ],
            vec![
                Card::new(Suit::Clubs, Rank::Three),
                Card::new(Suit::Diamonds, Rank::Ten),
                Card::new(Suit::Hearts, Rank::King),
            ],
        );
        assert_eq!(
            choose_haft_va_chahar_action(&view).unwrap(),
            HaftAction::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Clubs, Rank::Seven),
                capture: Vec::new(),
            }
        );
        // Casual set: only the low trail, no honours.
        let view = haft_view(
            vec![
                Card::new(Suit::Hearts, Rank::King),
                Card::new(Suit::Hearts, Rank::Queen),
                Card::new(Suit::Hearts, Rank::Three),
            ],
            vec![Card::new(Suit::Clubs, Rank::Nine)],
        );
        assert_eq!(
            casual_haft_va_chahar_actions(&view),
            vec![HaftAction::PlayCard {
                seat: Seat(0),
                card: Card::new(Suit::Hearts, Rank::Three),
                capture: Vec::new(),
            }]
        );
    }

    /// Plays a full bot-vs-bot match; returns the final state.
    pub(crate) fn play_bot_match(seed: [u8; 32]) -> crate::hokm::State {
        let (mut state, _) = new_match(HokmRuleSet::default(), seed).unwrap();
        for _ in 0..10_000 {
            if state.is_match_over() {
                return state;
            }
            let mut acted = false;
            for seat in Seat::ALL {
                let view = project(&state, seat);
                if let Some(action) = choose_action(&view) {
                    state = apply_with_events(&state, action).unwrap().0;
                    acted = true;
                    break;
                }
            }
            assert!(acted, "some bot must always have a move");
        }
        panic!("match did not finish");
    }

    #[test]
    fn bot_match_completes_with_a_winner() {
        let state = play_bot_match([3u8; 32]);
        let winner = state.winner().expect("match over");
        assert!(state.scores()[winner.index()] >= 7);
        let _ = Team::A;
    }
}

// ---------------------------------------------------------- Haft va Chahar

use crate::haft_va_chahar::{legal_captures, pile_points, Action as HaftAction};
use crate::projection::HaftVaChaharPlayerView;

/// Value of capturing `set` with `card`: points, clubs race, سور bonus,
/// minus the cost of spending the played card (سرباز/آس are precious).
fn haft_capture_value(view: &HaftVaChaharPlayerView, card: Card, set: &[Card]) -> i32 {
    let rules = &view.rules;
    let mut pile: Vec<Card> = set.to_vec();
    pile.push(card);
    let mut value = pile_points(rules, &pile) as i32 * 10;
    value += pile.iter().filter(|c| c.suit == Suit::Clubs).count() as i32 * 3;
    value += set.len() as i32; // clearing cards denies opponents
    let clears = set.len() == view.table.len();
    let last_deal = view.deck_count == 0;
    if clears
        && !(card.rank == Rank::Jack && rules.sur_not_with_jack)
        && !(last_deal && rules.sur_not_on_last_deal)
    {
        value += rules.sur_points as i32 * 10;
    }
    // Spending a سرباز on a poor table wastes its sweep; آس/شاه/بی‌بی
    // are kept for their own capture unless this capture is rich
    // (owner 2026-12-18: never shed honours for nothing).
    value -= match card.rank {
        Rank::Jack => 45,
        Rank::Ace => 18,
        Rank::King | Rank::Queen => 14,
        _ => 0,
    };
    // Leftover danger: cards left on the table that the next player
    // can capture (pair to 11 / face match) are a gift — penalise
    // leaving point cards capturable.
    let leftover: Vec<Card> = view
        .table
        .iter()
        .copied()
        .filter(|c| !set.contains(c))
        .collect();
    if !leftover.is_empty() {
        // Any leftover point numeral is capturable (subset to 11
        // or a Jack sweep); face points by matching face/Jack.
        // The old pair-to-11 test was inverted (audit 2026-12-19).
        let capturable_points: u32 = leftover
            .iter()
            .filter(|c| {
                crate::haft_va_chahar::capture_value(c.rank).is_some()
                    || c.rank == Rank::Jack
                    || leftover
                        .iter()
                        .any(|o| o != *c && o.rank == c.rank && c.rank.strength() >= 11)
            })
            .map(|c| pile_points(rules, &[*c]))
            .sum();
        value -= capturable_points as i32 * 6;
    }
    value
}

/// Professional هفت و چهار bot, view-only.
pub fn choose_haft_va_chahar_action(view: &HaftVaChaharPlayerView) -> Option<HaftAction> {
    if view.turn != Some(view.seat) || view.own_hand.is_empty() {
        return None;
    }
    // Best capture across the hand.
    let mut best: Option<(i32, Card, Vec<Card>)> = None;
    for card in &view.own_hand {
        for set in legal_captures(&view.table, *card) {
            let value = haft_capture_value(view, *card, &set);
            if best.as_ref().map_or(true, |(v, _, _)| value > *v) {
                best = Some((value, *card, set));
            }
        }
    }
    if let Some((value, card, set)) = best {
        // Capture binds only the chosen card: trailing another
        // card is legal even when must_capture is on. Ordinary
        // captures are still taken, but a poor Jack sweep (a lone
        // pointless 3) must not waste the سرباز when a safe trail
        // exists (audit 2026-12-19).
        let has_trail = view
            .own_hand
            .iter()
            .any(|c| legal_captures(&view.table, *c).is_empty());
        if value >= 25 || !has_trail || card.rank != Rank::Jack {
            return Some(HaftAction::PlayCard {
                seat: view.seat,
                card,
                capture: set,
            });
        }
    }
    // No capture: trail the safest card — avoid point cards, clubs, and
    // cards that let the next player capture richly (e.g. trailing a 10
    // or a card pairing to 11 with table points). Prefer low non-clubs.
    // Owner 2026-12-18: trail the smallest worthless card; شاه/بی‌بی/
    // آس/سرباز are shed only when no numeral exists. Also avoid
    // trailing a card the next player can capture together with
    // table points (pair to 11 / face match), and avoid giving سور
    // setups away.
    let trail_score = |card: &Card| -> i32 {
        let mut score = 0;
        if card.suit == Suit::Clubs {
            score += 30;
        }
        score += pile_points(&view.rules, &[*card]) as i32 * 30;
        score += match card.rank {
            Rank::Jack => 600,
            Rank::Ace => 500,
            Rank::King => 420,
            Rank::Queen => 400,
            _ => 0,
        };
        if let Some(v) = crate::haft_va_chahar::capture_value(card.rank) {
            score += v as i32 * 2;
            // Next player captures card + table subset summing to 11-v.
            let need = 11u8.saturating_sub(v);
            let table_values: Vec<u8> = view
                .table
                .iter()
                .filter_map(|c| crate::haft_va_chahar::capture_value(c.rank))
                .collect();
            fn subset(target: u8, vals: &[u8]) -> bool {
                // Bitset DP over sums 0..=10 — table can be large.
                let mut reachable = [false; 11];
                reachable[0] = true;
                for v in vals {
                    for sum in (0..=10usize).rev() {
                        if reachable[sum] && sum + *v as usize <= 10 {
                            reachable[sum + *v as usize] = true;
                        }
                    }
                }
                reachable[target as usize]
            }
            if need > 0 && subset(need, &table_values) {
                score += 80 + pile_points(&view.rules, &view.table) as i32 * 10;
            }
            // Trailed card + a table subset summing <=10 is taken
            // together by the complement card (trail 5 onto 5 ->
            // Ace takes both; audit 2026-12-19).
            let mut subset_sums = [false; 11];
            subset_sums[0] = true;
            for tv in &table_values {
                for sum in (0..=10usize).rev() {
                    if subset_sums[sum] && sum + *tv as usize <= 10 {
                        subset_sums[sum + *tv as usize] = true;
                    }
                }
            }
            if (1..=(10u8.saturating_sub(v))).any(|s| subset_sums[s as usize]) {
                score += 60 + pile_points(&view.rules, &view.table) as i32 * 8;
            }
        }
        if card.rank.strength() >= 11
            && view.table.iter().any(|c| c.rank == card.rank)
        {
            score += 80;
        }
        score
    };
    // must_capture binds the played card: a trail may only use a
    // card that itself has no capture. Choosing the cheapest card
    // from the whole hand could pick a capturing card and play it
    // with an empty capture, which the engine rejects.
    let trail_candidates: Vec<Card> = if view.rules.must_capture {
        view.own_hand
            .iter()
            .copied()
            .filter(|c| legal_captures(&view.table, *c).is_empty())
            .collect()
    } else {
        view.own_hand.clone()
    };
    let trail_candidates: &[Card] = if trail_candidates.is_empty() {
        &view.own_hand
    } else {
        &trail_candidates
    };
    let card = trail_candidates.iter().min_by_key(|c| trail_score(c))?;
    Some(HaftAction::PlayCard {
        seat: view.seat,
        card: *card,
        capture: Vec::new(),
    })
}

/// Casual (easy/medium) legal actions: every capture choice + safe trails.
pub fn casual_haft_va_chahar_actions(view: &HaftVaChaharPlayerView) -> Vec<HaftAction> {
    if view.turn != Some(view.seat) {
        return Vec::new();
    }
    // Owner 2026-12-18: even casual/mistake moves never shed
    // شاه/بی‌بی/آس/سرباز or pass up a capture. Captures: only
    // near-best value. Trails: only the lowest tier present.
    let mut captures: Vec<(i32, HaftAction)> = Vec::new();
    let mut trails: Vec<Card> = Vec::new();
    for card in &view.own_hand {
        let caps = legal_captures(&view.table, *card);
        if caps.is_empty() {
            trails.push(*card);
        } else {
            for set in caps {
                let value = haft_capture_value(view, *card, &set);
                captures.push((
                    value,
                    HaftAction::PlayCard {
                        seat: view.seat,
                        card: *card,
                        capture: set,
                    },
                ));
            }
        }
    }
    if !captures.is_empty() {
        let best = captures.iter().map(|(v, _)| *v).max().unwrap();
        return captures
            .into_iter()
            .filter(|(v, _)| *v >= best - 15)
            .map(|(_, a)| a)
            .collect();
    }
    let tier = |c: &Card| match c.rank {
        Rank::Jack => 4,
        Rank::Ace => 3,
        Rank::King | Rank::Queen => 2,
        _ => {
            if c.suit == Suit::Clubs {
                1
            } else {
                0
            }
        }
    };
    let min_tier = trails.iter().map(tier).min().unwrap_or(0);
    trails
        .into_iter()
        .filter(|c| tier(c) == min_tier)
        .map(|card| HaftAction::PlayCard {
            seat: view.seat,
            card,
            capture: Vec::new(),
        })
        .collect()
}


// ------------------------------------------------------- adaptive learning

use crate::adaptive::BotProfile;

/// Counter-lead: against a trump-happy user (or one who always
/// leads the same suit) lead a low side card instead of trump /
/// the favourite suit, draining the user's trumps cheaply.
/// Only swaps a LEAD, only to a low non-honour card.
fn counter_lead(
    hand: &[Card],
    base: Card,
    trump: Option<Suit>,
    profile: &BotProfile,
) -> Card {
    let favourite = profile.favourite_lead_suit().map(|i| Suit::ALL[i]);
    let base_is_trump = trump == Some(base.suit);
    let base_is_favourite = favourite == Some(base.suit);
    if !(profile.trump_happy() && base_is_trump || base_is_favourite) {
        return base;
    }
    hand.iter()
        .copied()
        .filter(|c| {
            Some(c.suit) != trump
                && Some(c.suit) != favourite
                && c.rank.strength() <= 10
        })
        .min_by_key(|c| c.rank.strength())
        .unwrap_or(base)
}

/// Hokm bot adapted to the learned user profile.
pub fn choose_action_adaptive(view: &PlayerView, profile: &BotProfile) -> Option<Action> {
    let action = choose_action(view)?;
    if let Action::PlayCard { seat, card } = action {
        if view.current_trick.is_empty() {
            if let ViewPhase::Playing { trump, .. } = view.phase {
                let card = counter_lead(&view.own_hand, card, Some(trump), profile);
                return Some(Action::PlayCard { seat, card });
            }
        }
    }
    Some(action)
}

/// Shelem bot adapted to the learned user profile: counters an
/// aggressive bidder by contesting close bids, and counter-leads
/// a trump-happy / one-suit user.
pub fn choose_shelem_action_adaptive(
    view: &ShelemPlayerView,
    profile: &BotProfile,
) -> Option<ShelemAction> {
    let action = choose_shelem_action(view)?;
    match action {
        ShelemAction::Pass { seat } if profile.aggressive_bidder() => {
            if let ShelemViewPhase::Bidding { current_bid, .. } = &view.phase {
                let rules = &view.rules;
                let next_amount = match current_bid {
                    None => rules.min_bid,
                    Some((_, amount)) => amount + rules.bid_step,
                };
                let partner_bidding = rules.player_count == 4
                    && matches!(current_bid, Some((s, _)) if *s == view.seat.partner());
                if !partner_bidding
                    && next_amount <= rules.max_allowed_bid()
                    && estimate_team_points(view) + 2 * rules.bid_step >= next_amount
                {
                    return Some(ShelemAction::Bid { seat, amount: next_amount });
                }
            }
            Some(action)
        }
        ShelemAction::PlayCard { seat, card } if view.current_trick.is_empty() => {
            let trump = if let ShelemViewPhase::Playing { trump, .. } = view.phase {
                trump
            } else {
                None
            };
            let card = counter_lead(&view.own_hand, card, trump, profile);
            Some(ShelemAction::PlayCard { seat, card })
        }
        other => Some(other),
    }
}

/// Haft-va-chahar bot adapted to the learned user profile:
/// against a greedy capturer, trail the card that leaves the
/// fewest capturable points on the table.
pub fn choose_haft_va_chahar_action_adaptive(
    view: &HaftVaChaharPlayerView,
    profile: &BotProfile,
) -> Option<HaftAction> {
    let action = choose_haft_va_chahar_action(view)?;
    if !profile.greedy_capturer() {
        return Some(action);
    }
    if let HaftAction::PlayCard { seat, capture, .. } = &action {
        if capture.is_empty() {
            let seat = *seat;
            let leftover_points = |card: &Card| -> u32 {
                let mut table = view.table.clone();
                table.push(*card);
                table.iter().map(|c| pile_points(&view.rules, &[*c])).sum()
            };
            let trails: Vec<Card> = view
                .own_hand
                .iter()
                .copied()
                .filter(|c| legal_captures(&view.table, *c).is_empty())
                .filter(|c| c.rank.strength() < 11)
                .collect();
            if let Some(best) = trails.iter().min_by_key(|c| leftover_points(c)) {
                return Some(HaftAction::PlayCard {
                    seat,
                    card: *best,
                    capture: Vec::new(),
                });
            }
        }
    }
    Some(action)
}

#[cfg(test)]
mod two_player_tests {
    use super::*;
    use crate::haft_va_chahar::{
        apply_with_events as haft_apply, new_match as haft_new_match, total_deals,
        Phase as HaftPhase,
    };
    use crate::hokm::{
        apply_with_events as hokm_apply, new_match as hokm_new_match, Phase as HokmPhase,
    };
    use crate::projection::{project, project_haft_va_chahar, project_shelem};
    use crate::ruleset::{AllPassRule, HaftVaChaharRuleSet, HokmRuleSet, ShelemRuleSet};
    use crate::shelem::{
        apply_with_events as shelem_apply, new_match as shelem_new_match, Action as ShelemAct,
        Phase as ShelemPhase,
    };
    use std::collections::HashSet;

    fn assert_unique(cards: &[Card], expected: usize) {
        let set: HashSet<Card> = cards.iter().copied().collect();
        assert_eq!(cards.len(), expected, "card count");
        assert_eq!(set.len(), expected, "duplicate card in play");
    }

    #[test]
    fn hokm_two_player_deal_and_full_matches() {
        let rules = HokmRuleSet {
            player_count: 2,
            ..Default::default()
        };
        for seed_byte in 0..5u8 {
            let (mut state, _) = hokm_new_match(rules.clone(), [seed_byte; 32]).unwrap();
            assert!(state.hakem().0 < 2, "hakem is seat 0 or 1");
            let mut checked_deal = false;
            for _ in 0..10_000 {
                if state.is_match_over() {
                    break;
                }
                assert!(state.hakem().0 < 2);
                if let HokmPhase::Playing(p) = state.phase() {
                    assert_eq!(p.hands[2].len(), 0);
                    assert_eq!(p.hands[3].len(), 0);
                    assert!(p.current_trick.len() < 2);
                    let mut cards: Vec<Card> = p.hands.iter().flatten().copied().collect();
                    cards.extend(p.current_trick.iter().map(|c| c.card));
                    cards.extend(p.completed_tricks.iter().flatten().map(|c| c.card));
                    // 13 each; the other 26 cards never enter play.
                    assert_unique(&cards, 26);
                    if !checked_deal {
                        assert_eq!(p.hands[0].len() + p.hands[1].len(), 26);
                        checked_deal = true;
                    }
                }
                // Inactive seats never have a bot move.
                assert!(choose_action(&project(&state, Seat(2))).is_none());
                let mut acted = false;
                for seat in Seat::ALL_TWO {
                    let view = project(&state, seat);
                    assert_eq!(view.player_count, 2);
                    if let Some(action) = choose_action(&view) {
                        assert!(action.seat().0 < 2);
                        state = hokm_apply(&state, action)
                            .expect("bot move must be legal")
                            .0;
                        acted = true;
                        break;
                    }
                }
                assert!(acted, "some bot must always have a move");
            }
            let winner = state.winner().expect("2p hokm match terminates");
            assert!(state.scores()[winner.index()] >= 7);
        }
    }

    #[test]
    fn shelem_two_player_bidding_variants() {
        // Deal shape: 12 each + 4 widow, seats 2/3 empty, 24 undealt.
        let (state, _) = shelem_new_match(ShelemRuleSet::two_player(), [42u8; 32]).unwrap();
        assert!(state.dealer().0 < 2);
        match state.phase() {
            ShelemPhase::Bidding(b) => {
                assert_eq!(b.hands[0].len(), 12);
                assert_eq!(b.hands[1].len(), 12);
                assert_eq!(b.hands[2].len(), 0);
                assert_eq!(b.hands[3].len(), 0);
                assert_eq!(b.widow.len(), 4);
                assert_eq!(b.turn, state.dealer().next_for(2));
                let mut cards: Vec<Card> = b.hands.iter().flatten().copied().collect();
                cards.extend(b.widow.iter().copied());
                assert_unique(&cards, 28);
            }
            other => panic!("expected bidding, got {other:?}"),
        }
        // All-pass: both pass -> redeal, dealer flips to the opponent.
        let dealer = state.dealer();
        let mut state = state;
        for _ in 0..2 {
            let turn = match state.phase() {
                ShelemPhase::Bidding(b) => b.turn,
                other => panic!("expected bidding, got {other:?}"),
            };
            state = shelem_apply(&state, ShelemAct::Pass { seat: turn })
                .unwrap()
                .0;
        }
        assert_eq!(state.hand(), 1, "redeal keeps the hand number");
        assert_eq!(state.dealer(), dealer.next_for(2));
        assert!(matches!(state.phase(), ShelemPhase::Bidding(_)));
        // One bid + one pass ends bidding; declarer discards 4, leads.
        let first = match state.phase() {
            ShelemPhase::Bidding(b) => b.turn,
            _ => unreachable!(),
        };
        state = shelem_apply(
            &state,
            ShelemAct::Bid {
                seat: first,
                amount: 65,
            },
        )
        .unwrap()
        .0;
        state = shelem_apply(
            &state,
            ShelemAct::Pass {
                seat: first.next_for(2),
            },
        )
        .unwrap()
        .0;
        match state.phase() {
            ShelemPhase::Discard(d) => {
                assert_eq!(d.declarer, first);
                assert_eq!(d.hands[first.index()].len(), 16);
                assert_eq!(d.hands[first.next_for(2).index()].len(), 12);
            }
            other => panic!("expected discard, got {other:?}"),
        }
        // Forced-bid variant: first passes, second may not pass.
        let rules = ShelemRuleSet {
            all_pass: AllPassRule::ForcedMinBid,
            ..ShelemRuleSet::two_player()
        };
        let (mut state, _) = shelem_new_match(rules, [7u8; 32]).unwrap();
        let first = match state.phase() {
            ShelemPhase::Bidding(b) => b.turn,
            _ => unreachable!(),
        };
        state = shelem_apply(&state, ShelemAct::Pass { seat: first })
            .unwrap()
            .0;
        let second = first.next_for(2);
        assert!(shelem_apply(&state, ShelemAct::Pass { seat: second }).is_err());
        state = shelem_apply(
            &state,
            ShelemAct::Bid {
                seat: second,
                amount: 65,
            },
        )
        .unwrap()
        .0;
        assert!(matches!(state.phase(), ShelemPhase::Discard(_)));
    }

    #[test]
    fn shelem_two_player_full_matches() {
        for seed_byte in 0..3u8 {
            let (mut state, _) =
                shelem_new_match(ShelemRuleSet::two_player(), [seed_byte; 32]).unwrap();
            for _ in 0..100_000 {
                if state.is_match_over() {
                    break;
                }
                assert!(state.dealer().0 < 2);
                let cards: Vec<Card> = match state.phase() {
                    ShelemPhase::Bidding(b) => {
                        assert_eq!(b.hands[2].len() + b.hands[3].len(), 0);
                        let mut c: Vec<Card> = b.hands.iter().flatten().copied().collect();
                        c.extend(b.widow.iter().copied());
                        c
                    }
                    ShelemPhase::Discard(d) => d.hands.iter().flatten().copied().collect(),
                    ShelemPhase::Playing(p) => {
                        assert!(p.current_trick.len() < 2);
                        let mut c: Vec<Card> = p.hands.iter().flatten().copied().collect();
                        c.extend(p.discards.iter().copied());
                        c.extend(p.current_trick.iter().map(|x| x.card));
                        c.extend(p.completed_tricks.iter().flatten().map(|x| x.card));
                        c
                    }
                    ShelemPhase::MatchEnd { .. } => Vec::new(),
                };
                if !cards.is_empty() {
                    // 12 + 12 + 4 widow in play; 24 cards stay undealt.
                    assert_unique(&cards, 28);
                }
                assert!(choose_shelem_action(&project_shelem(&state, Seat(3))).is_none());
                let mut acted = false;
                for seat in Seat::ALL_TWO {
                    let view = project_shelem(&state, seat);
                    assert_eq!(view.player_count, 2);
                    if let Some(action) = choose_shelem_action(&view) {
                        assert!(action.seat().0 < 2);
                        state = shelem_apply(&state, action)
                            .expect("bot move must be legal")
                            .0;
                        acted = true;
                        break;
                    }
                }
                assert!(acted, "some bot must always have a move");
            }
            let winner = state.winner().expect("2p shelem match terminates");
            assert!(state.scores()[winner.index()] >= 615);
            assert!(state.scores()[winner.index()] > state.scores()[winner.other().index()]);
        }
    }

    #[test]
    fn haft_two_player_deal_and_full_matches() {
        let rules = HaftVaChaharRuleSet {
            player_count: 2,
            ..Default::default()
        };
        assert_eq!(total_deals(&rules), 6, "6 deals of 4 + 4 pool = 52");
        assert_eq!(total_deals(&HaftVaChaharRuleSet::default()), 3);
        for seed_byte in 0..5u8 {
            let (mut state, _) = haft_new_match(rules.clone(), [seed_byte; 32]).unwrap();
            assert!(state.dealer().0 < 2);
            match state.phase() {
                HaftPhase::Playing(p) => {
                    assert_eq!(p.hands[0].len(), 4);
                    assert_eq!(p.hands[1].len(), 4);
                    assert_eq!(p.hands[2].len(), 0);
                    assert_eq!(p.hands[3].len(), 0);
                    assert_eq!(p.table.len(), 4);
                    assert!(p.table.iter().all(|c| c.rank != Rank::Jack));
                    assert_eq!(p.deck.len(), 40);
                    assert_eq!(p.turn, state.dealer().next_for(2));
                }
                other => panic!("expected playing, got {other:?}"),
            }
            for _ in 0..100_000 {
                if state.is_match_over() {
                    break;
                }
                if let HaftPhase::Playing(p) = state.phase() {
                    assert!(p.turn.0 < 2);
                    assert!(p.deal_number <= 6);
                    let mut cards: Vec<Card> = p.hands.iter().flatten().copied().collect();
                    cards.extend(p.table.iter().copied());
                    cards.extend(p.deck.iter().copied());
                    cards.extend(p.captured.iter().flatten().copied());
                    assert_unique(&cards, 52);
                }
                assert!(
                    choose_haft_va_chahar_action(&project_haft_va_chahar(&state, Seat(2)))
                        .is_none()
                );
                let mut acted = false;
                for seat in Seat::ALL_TWO {
                    let view = project_haft_va_chahar(&state, seat);
                    assert_eq!(view.player_count, 2);
                    if let Some(action) = choose_haft_va_chahar_action(&view) {
                        assert!(action.seat().0 < 2);
                        state = haft_apply(&state, action)
                            .expect("bot move must be legal")
                            .0;
                        acted = true;
                        break;
                    }
                }
                assert!(acted, "some bot must always have a move");
            }
            let winner = state.winner().expect("2p haft va chahar match terminates");
            assert!(state.scores()[winner.index()] >= 62);
        }
    }

    /// Regression (owner 2026-12-12): a 4-player match to 7 ran past
    /// 7 hands with his team still on 0 points. Every finished hand
    /// must add its points (1 / kot 2 / hakem-kot 3) to the match
    /// score, so a team on 0 after 7 hands means the opponents are
    /// already at 7+ and the match must be over — never an 8th hand
    /// with a scoreless team still playing.
    #[test]
    fn hokm_four_player_match_scores_every_hand_and_ends_at_seven() {
        use crate::hokm::Event as HokmEvent;
        for seed_byte in 0..8u8 {
            let (mut state, _) =
                hokm_new_match(HokmRuleSet::default(), [seed_byte; 32]).unwrap();
            let mut hands_scored = 0u32;
            for _ in 0..20_000 {
                if state.is_match_over() {
                    break;
                }
                let before = state.scores();
                let mut acted = false;
                for seat in Seat::ALL {
                    let view = project(&state, seat);
                    if let Some(action) = choose_action_heuristic(&view) {
                        let (next, events) = hokm_apply(&state, action)
                            .expect("bot move must be legal");
                        for event in &events {
                            if let HokmEvent::RoundWon {
                                team,
                                points,
                                scores,
                                ..
                            } = event
                            {
                                hands_scored += 1;
                                assert!(*points >= 1, "a won hand scores at least 1");
                                assert_eq!(
                                    scores[team.index()],
                                    before[team.index()] + points,
                                    "hand points land on the match score"
                                );
                                assert_eq!(
                                    scores[team.other().index()],
                                    before[team.other().index()],
                                    "losing team score unchanged"
                                );
                                assert_eq!(*scores, next.scores());
                            }
                        }
                        state = next;
                        acted = true;
                        break;
                    }
                }
                assert!(acted, "some bot must always have a move");
            }
            let winner = state.winner().expect("4p hokm match terminates");
            assert!(state.scores()[winner.index()] >= 7);
            assert!(hands_scored >= 3, "match lasted several hands");
            // A scoreless team can only exist if the match ended by
            // hand 7 at the latest (opponents took every hand).
            if state.scores().contains(&0) {
                assert!(hands_scored <= 7, "0-point team past hand 7");
            }
        }
    }

    /// Audit 2026-12-17: full 4-player هفت و چهار bot matches —
    /// turn always rotates counter-clockwise (capture or not), every
    /// card is accounted for exactly once, each scored hand totals
    /// 20 + 5 per سور, and the match ends at the target with a leader.
    #[test]
    fn haft_four_player_full_matches_invariants() {
        use crate::haft_va_chahar::Event as HaftEvent;
        for seed_byte in 0..6u8 {
            let (mut state, _) =
                haft_new_match(HaftVaChaharRuleSet::default(), [seed_byte; 32]).unwrap();
            let mut hands_scored = 0u32;
            for _ in 0..20_000 {
                if state.is_match_over() {
                    break;
                }
                let turn_before = match state.phase() {
                    HaftPhase::Playing(p) => {
                        let mut cards: Vec<Card> =
                            p.hands.iter().flatten().copied().collect();
                        cards.extend(p.table.iter().copied());
                        cards.extend(p.deck.iter().copied());
                        cards.extend(p.captured.iter().flatten().copied());
                        assert_unique(&cards, 52);
                        p.turn
                    }
                    other => panic!("expected playing, got {other:?}"),
                };
                let view = project_haft_va_chahar(&state, turn_before);
                let action = choose_haft_va_chahar_action(&view)
                    .expect("seat to move always has a bot action");
                assert_eq!(action.seat(), turn_before);
                let (next, events) =
                    haft_apply(&state, action).expect("bot move must be legal");
                for event in &events {
                    if let HaftEvent::HandScored {
                        hand_points, surs, ..
                    } = event
                    {
                        hands_scored += 1;
                        let net_sur = (surs[0] + surs[1]) * 5;
                        assert_eq!(
                            hand_points[0] + hand_points[1],
                            20 + net_sur,
                            "hand totals 20 + 5 per sur"
                        );
                    }
                }
                // Unless the hand just ended (new deal resets the
                // turn to the player after the new dealer), the turn
                // passes to the next seat counter-clockwise — a
                // capture never grants another turn.
                let hand_ended = events
                    .iter()
                    .any(|e| matches!(e, HaftEvent::HandScored { .. }));
                if !hand_ended && !next.is_match_over() {
                    if let HaftPhase::Playing(p) = next.phase() {
                        assert_eq!(p.turn, turn_before.next_ccw());
                    }
                }
                state = next;
            }
            let winner = state.winner().expect("4p haft match terminates");
            let scores = state.scores();
            assert!(scores[winner.index()] >= 62);
            assert!(scores[winner.index()] > scores[winner.other().index()]);
            assert!(hands_scored >= 2);
        }
    }
}
