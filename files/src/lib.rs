//! icedtea Files, the file manager. So far it shows what there is, and changes nothing.
//!
//! ```text
//!   view ── Msg ──▶ update(State) ──▶ Effect ──▶ a worker thread
//!    ▲                   ▲                            │
//!    └────── State ──────┘◀────────── Msg ────────────┘
//! ```
//!
//! [`core`] is without a display, a clock or a disk. All that asks the disk something is on a
//! thread of its own ([`work`]), as any folder may be on a disk that hangs.

pub mod app;
pub mod core;
pub mod kept;
pub mod kinds;
pub mod listing;
pub mod names;
pub mod open;
pub mod picture;
pub mod places;
pub mod programs;
pub mod single;
pub mod style;
pub mod typed;
pub mod types;
pub mod view;
pub mod watch;
pub mod words;
pub mod work;
