//! `icedtea-system`: sound, network, Bluetooth and power for the desktop's own
//! programs, over `org.icedtea.System`. The daemon's insides are a library so
//! that the tests can run them against mocks; [`client`] is for the consumers.
//!
//! Everything runs on one thread, as futures that only ever wait: for the bus,
//! for the sound server, for a time limit that was set for a reason. What hangs
//! is one future. See the design spec,
//! `docs/superpowers/specs/2026-08-20-icedtea-system-backends-design.md`.

pub mod audio;
pub mod bluetooth;
pub mod brightness;
pub mod client;
pub mod daemon;
mod fail;
pub mod network;
mod pairing;
pub mod power;
pub mod service;
mod task;
mod upstream;
mod watch;

pub use fail::Fail;
