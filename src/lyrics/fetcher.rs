//! Runs every lyrics provider on its own thread so a slow mirror never blocks
//! the interface, and hands the replies back through a channel.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use super::lrclib::Lrclib;
use super::lyricsplus::LyricsPlus;
use super::{Lyrics, LyricsProvider, LyricsQuery};

#[derive(Debug)]
pub struct LyricsReply {
    pub video_id: String,
    pub provider: &'static str,
    pub result: Result<Option<Lyrics>, String>,
}

pub struct LyricsFetcher {
    providers: Vec<Arc<dyn LyricsProvider>>,
    sender: Sender<LyricsReply>,
    receiver: Receiver<LyricsReply>,
}

impl LyricsFetcher {
    pub fn new(providers: Vec<Arc<dyn LyricsProvider>>) -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            providers,
            sender,
            receiver,
        }
    }

    /// LyricsPlus first (it can be word-synced), then LRCLIB.
    pub fn standard() -> Self {
        Self::new(vec![Arc::new(LyricsPlus::new()), Arc::new(Lrclib::new())])
    }

    /// Starts one lookup per provider; returns how many replies to expect.
    pub fn request(&self, video_id: &str, query: &LyricsQuery) -> usize {
        for provider in &self.providers {
            let provider = Arc::clone(provider);
            let sender = self.sender.clone();
            let video_id = video_id.to_string();
            let query = query.clone();
            thread::spawn(move || {
                let result = provider.fetch(&query);
                let _ = sender.send(LyricsReply {
                    video_id,
                    provider: provider.name(),
                    result,
                });
            });
        }
        self.providers.len()
    }

    /// Replies that have arrived since the last call.
    pub fn poll(&self) -> Vec<LyricsReply> {
        self.receiver.try_iter().collect()
    }
}
