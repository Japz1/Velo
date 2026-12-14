//! Core types shared by every crate: media frames, the A/V master clock,
//! playback state machine helpers, A-B repeat, playlist and configuration.

pub mod clock;
pub mod config;
pub mod media;
pub mod playlist;
pub mod ring;
pub mod state;

pub use clock::MasterClock;
pub use config::Config;
pub use media::*;
pub use playlist::{Playlist, RecentFiles};
pub use ring::AudioRing;
pub use state::*;
