//! Turbid's own chat interface (spec: `docs/specs/2026-12-12-turbid-chat-design.md`).
//!
//! [`state`] is the chat as a pure state machine, [`view`] draws it, [`run`] owns the terminal
//! and the engine. [`transcript`], [`markdown`], [`highlight`], [`diff`], [`input`] and [`text`]
//! are the pieces the views are made of.

pub mod ask;
pub mod commands;
pub mod console;
pub mod diff;
pub mod highlight;
pub mod images;
pub mod input;
pub mod keys;
pub mod local;
pub mod logo;
pub mod markdown;
pub mod mentions;
pub mod panels;
pub mod parity;
pub mod recover;
pub mod run;
pub mod search;
pub mod sessions;
pub mod state;
pub mod text;
pub mod transcript;
pub mod view;

pub use run::{ChatOptions, Guard, Launched, Launcher, RelaunchRequest, RouteChoice, Start, run};
