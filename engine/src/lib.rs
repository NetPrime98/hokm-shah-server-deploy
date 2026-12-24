//! `hokm_engine` — pure, deterministic game engine for Hokm (حکم) and
//! Shelem (شلم).
//!
//! Design: see `docs/engine-design.md` and `docs/shelem-design.md`.
//! Rules and defaults: `docs/rules.md`.
//! Terminology for user-facing text: `docs/glossary.md`.
//!
//! The engine has no I/O and no randomness except the injected seed. The
//! full authoritative states ([`hokm::State`], [`shelem::State`]) are
//! server-only; clients receive only [`projection::PlayerView`] /
//! [`projection::ShelemPlayerView`].

#![forbid(unsafe_code)]

pub mod adaptive;
pub mod bot;
pub mod card;
pub mod haft_va_chahar;
pub mod hokm;
pub mod projection;
pub mod ruleset;
pub mod seat;
pub mod shelem;
pub mod trick;

pub use card::{Card, Rank, Suit};
pub use hokm::{Action, Event, Phase, RoundWinKind, RuleError, State};
pub use projection::{
    project, project_haft_va_chahar, project_shelem, HaftVaChaharPlayerView, PlayerView,
    ShelemPlayerView, ShelemViewPhase, ViewPhase,
};
pub use ruleset::{
    default_player_count, AllPassRule, HaftVaChaharRuleSet, HokmRuleSet, MakeBidScoring,
    RuleSetError, ShelemRuleSet,
};
pub use seat::{Seat, Team};
