//! A small ordered playback queue.
//!
//! The queue only knows about order and the current entry. Playback policy
//! (repeat, shuffle, radio refill) is intentionally out of phase 1 scope.

use std::time::Duration;

use crate::track::{Track, TrackInfo};

#[derive(Debug, Clone, Default)]
pub struct Queue {
    tracks: Vec<Track>,
    current: Option<usize>,
}

impl Queue {
    pub fn new(tracks: Vec<Track>) -> Self {
        Self {
            tracks,
            current: None,
        }
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn current_index(&self) -> Option<usize> {
        self.current
    }

    pub fn current(&self) -> Option<&Track> {
        self.current.and_then(|index| self.tracks.get(index))
    }

    pub fn get(&self, index: usize) -> Option<&Track> {
        self.tracks.get(index)
    }

    /// Marks `index` as current. Returns false for an out-of-range index.
    pub fn set_current(&mut self, index: usize) -> bool {
        if index < self.tracks.len() {
            self.current = Some(index);
            true
        } else {
            false
        }
    }

    /// Moves to the next entry, or returns `None` at the end of the queue.
    /// The current entry is left alone at the end so the UI can still show it.
    pub fn advance(&mut self) -> Option<usize> {
        if self.tracks.is_empty() {
            return None;
        }
        let next = match self.current {
            None => 0,
            Some(index) if index + 1 < self.tracks.len() => index + 1,
            Some(_) => return None,
        };
        self.current = Some(next);
        Some(next)
    }

    /// Moves to the previous entry, or returns `None` at the start.
    pub fn rewind(&mut self) -> Option<usize> {
        let previous = match self.current {
            Some(index) if index > 0 => index - 1,
            _ => return None,
        };
        self.current = Some(previous);
        Some(previous)
    }

    /// Up to `count` entries after the current one, in play order.
    pub fn upcoming(&self, count: usize) -> &[Track] {
        let Some(index) = self.current else {
            return &[];
        };
        let start = (index + 1).min(self.tracks.len());
        let end = start.saturating_add(count).min(self.tracks.len());
        &self.tracks[start..end]
    }

    /// Combined length of the entries with a known duration, and how many
    /// entries have none yet.
    pub fn total_duration(&self) -> (Duration, usize) {
        self.tracks.iter().fold((Duration::ZERO, 0), |(total, unknown), track| {
            match track.duration {
                Some(duration) => (total + duration, unknown),
                None => (total, unknown + 1),
            }
        })
    }

    /// Applies looked-up metadata to every entry with this video id.
    pub fn apply_details(&mut self, video_id: &str, info: &TrackInfo) {
        for track in self
            .tracks
            .iter_mut()
            .filter(|track| track.source.video_id() == video_id)
        {
            track.apply(info);
        }
    }

    pub fn push(&mut self, track: Track) {
        self.tracks.push(track);
    }

    pub fn clear(&mut self) {
        self.tracks.clear();
        self.current = None;
    }

    /// Replaces the queue and clears the current entry.
    pub fn replace(&mut self, tracks: Vec<Track>) {
        self.tracks = tracks;
        self.current = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track::TrackSource;

    fn track(index: usize) -> Track {
        Track::new(
            format!("Track {index}"),
            "Artist",
            TrackSource::youtube_music(format!("{index:0>11}")),
        )
    }

    fn queue(len: usize) -> Queue {
        Queue::new((0..len).map(track).collect())
    }

    #[test]
    fn starts_without_a_current_track() {
        let queue = queue(3);
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.current_index(), None);
        assert!(queue.current().is_none());
    }

    #[test]
    fn advance_starts_at_zero_then_walks_forward() {
        let mut queue = queue(3);
        assert_eq!(queue.advance(), Some(0));
        assert_eq!(queue.advance(), Some(1));
        assert_eq!(queue.advance(), Some(2));
        assert_eq!(queue.advance(), None);
        assert_eq!(queue.current_index(), Some(2));
    }

    #[test]
    fn rewind_walks_back_and_stops_at_the_start() {
        let mut queue = queue(3);
        assert_eq!(queue.rewind(), None);
        queue.set_current(2);
        assert_eq!(queue.rewind(), Some(1));
        assert_eq!(queue.rewind(), Some(0));
        assert_eq!(queue.rewind(), None);
        assert_eq!(queue.current_index(), Some(0));
    }

    #[test]
    fn an_empty_queue_cannot_advance() {
        let mut queue = Queue::default();
        assert_eq!(queue.advance(), None);
        assert_eq!(queue.rewind(), None);
    }

    #[test]
    fn set_current_rejects_out_of_range_indices() {
        let mut queue = queue(2);
        assert!(!queue.set_current(2));
        assert_eq!(queue.current_index(), None);
        assert!(queue.set_current(1));
        assert_eq!(queue.current_index(), Some(1));
    }

    #[test]
    fn total_duration_sums_known_lengths_and_counts_unknown() {
        let mut queue = Queue::new(vec![
            track(0).with_duration(Duration::from_secs(60)),
            track(1).with_duration(Duration::from_secs(30)),
            track(2),
        ]);
        assert_eq!(queue.total_duration(), (Duration::from_secs(90), 1));
        let info = TrackInfo {
            duration: Some(Duration::from_secs(10)),
            ..TrackInfo::default()
        };
        queue.apply_details(queue.get(2).unwrap().source.video_id().to_string().as_str(), &info);
        assert_eq!(queue.total_duration(), (Duration::from_secs(100), 0));
    }

    #[test]
    fn upcoming_lists_the_entries_after_the_current_one() {
        let mut queue = queue(5);
        assert!(queue.upcoming(2).is_empty(), "nothing is current yet");
        queue.set_current(1);
        let titles: Vec<&str> = queue.upcoming(2).iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["Track 2", "Track 3"]);
        queue.set_current(4);
        assert!(queue.upcoming(3).is_empty());
        queue.set_current(3);
        assert_eq!(queue.upcoming(10).len(), 1);
        assert!(queue.upcoming(0).is_empty());
    }

    #[test]
    fn replace_clears_the_current_entry() {
        let mut queue = queue(2);
        queue.set_current(1);
        queue.replace(vec![track(9)]);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.current_index(), None);
        assert_eq!(queue.get(0).unwrap().title, "Track 9");
    }
}
