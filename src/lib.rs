//! ytm-tui — a terminal YouTube Music player.
//!
//! A pure playback state machine (`player`), a small queue (`queue`), an mpv IPC
//! decoder (`backend::mpv`), YouTube Music search and sign-in (`ytm`), keyboard
//! controls (`app`) and a ratatui front end (`ui`). Every track is a YouTube
//! Music video id; mpv with yt-dlp turns it into audio, and `prefetch` resolves
//! the next tracks' stream URLs ahead of time.

pub mod app;
pub mod art;
pub mod backend;
pub mod lyrics;
pub mod mpris;
pub mod notify;
pub mod player;
pub mod prefetch;
pub mod queue;
pub mod scrobble;
pub mod stream;
pub mod track;
pub mod ui;
pub mod ytm;
