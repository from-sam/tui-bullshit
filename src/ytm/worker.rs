//! Runs a [`MusicService`] on a background thread.
//!
//! The UI thread submits work and collects [`Reply`]s with
//! [`ServiceWorker::poll`]. Searches carry an id so the caller can ignore
//! replies for superseded queries; details lookups are keyed by video id.

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use super::{MusicService, SearchFilter};
use crate::track::{Collection, Track, TrackInfo};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchReply {
    pub id: u64,
    pub query: String,
    pub result: Result<Vec<Track>, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionsReply {
    pub id: u64,
    pub query: String,
    pub result: Result<Vec<Collection>, String>,
}

/// The tracks of an opened album or artist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedReply {
    pub id: u64,
    pub name: String,
    pub result: Result<Vec<Track>, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailsReply {
    pub video_id: String,
    pub result: Result<TrackInfo, String>,
}

/// Radio suggestions following the `seed` video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioReply {
    pub seed: String,
    pub result: Result<Vec<Track>, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Cover {
        video_id: String,
        url: Option<String>,
    },
    Radio(RadioReply),
    Search(SearchReply),
    Collections(CollectionsReply),
    Opened(OpenedReply),
    Details(DetailsReply),
}

enum Request {
    Search { id: u64, query: String },
    Collections { id: u64, query: String, filter: SearchFilter },
    Open { id: u64, collection: Collection },
    Details { video_id: String },
    Radio { seed: String },
    Cover {
        video_id: String,
        title: String,
        artist: String,
    },
}

pub struct ServiceWorker {
    requests: Option<Sender<Request>>,
    replies: Receiver<Reply>,
    next_id: u64,
    thread: Option<JoinHandle<()>>,
}

impl ServiceWorker {
    pub fn spawn(service: impl MusicService) -> Self {
        let (request_tx, request_rx) = mpsc::channel::<Request>();
        let (reply_tx, reply_rx) = mpsc::channel();
        let thread = thread::spawn(move || {
            while let Ok(first) = request_rx.recv() {
                let mut batch = vec![first];
                batch.extend(request_rx.try_iter());

                // If several searches or album/artist opens piled up while one
                // was running, only the newest matters (the app tracks a single
                // pending id). Details lookups are all kept.
                let newest_search = batch
                    .iter()
                    .rposition(|request| {
                        matches!(
                            request,
                            Request::Search { .. }
                                | Request::Collections { .. }
                                | Request::Open { .. }
                        )
                    });
                for (index, request) in batch.into_iter().enumerate() {
                    let reply = match request {
                        Request::Search { id, query } => {
                            if Some(index) != newest_search {
                                continue;
                            }
                            let result = service.search(&query).map_err(|error| error.to_string());
                            Reply::Search(SearchReply { id, query, result })
                        }
                        Request::Collections { id, query, filter } => {
                            if Some(index) != newest_search {
                                continue;
                            }
                            let result = service
                                .search_collections(&query, filter)
                                .map_err(|error| error.to_string());
                            Reply::Collections(CollectionsReply { id, query, result })
                        }
                        Request::Open { id, collection } => {
                            if Some(index) != newest_search {
                                continue;
                            }
                            let result = service
                                .collection_tracks(&collection)
                                .map_err(|error| error.to_string());
                            Reply::Opened(OpenedReply {
                                id,
                                name: collection.name.clone(),
                                result,
                            })
                        }
                        Request::Radio { seed } => {
                            let result = service.radio(&seed).map_err(|error| error.to_string());
                            Reply::Radio(RadioReply { seed, result })
                        }
                        Request::Cover {
                            video_id,
                            title,
                            artist,
                        } => {
                            // A failed lookup just leaves the picture as it was.
                            let url = service.cover(&title, &artist).ok().flatten();
                            Reply::Cover { video_id, url }
                        }
                        Request::Details { video_id } => {
                            let result = service
                                .details(&video_id)
                                .map_err(|error| error.to_string());
                            Reply::Details(DetailsReply { video_id, result })
                        }
                    };
                    if reply_tx.send(reply).is_err() {
                        return;
                    }
                }
            }
        });
        Self {
            requests: Some(request_tx),
            replies: reply_rx,
            next_id: 0,
            thread: Some(thread),
        }
    }

    /// Queues a search and returns its id.
    pub fn submit_search(&mut self, query: impl Into<String>) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(Request::Search {
            id,
            query: query.into(),
        });
        id
    }

    /// Queues an album or artist search and returns its id.
    pub fn submit_collections(&mut self, query: impl Into<String>, filter: SearchFilter) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(Request::Collections {
            id,
            query: query.into(),
            filter,
        });
        id
    }

    /// Queues loading the tracks of an album or artist and returns its id.
    pub fn submit_open(&mut self, collection: Collection) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(Request::Open { id, collection });
        id
    }

    pub fn submit_details(&mut self, video_id: impl Into<String>) {
        self.send(Request::Details {
            video_id: video_id.into(),
        });
    }

    pub fn submit_cover(&mut self, track: &Track) {
        self.send(Request::Cover {
            video_id: track.source.video_id().to_string(),
            title: track.title.clone(),
            artist: track.artist.clone(),
        });
    }

    pub fn submit_radio(&mut self, seed: impl Into<String>) {
        self.send(Request::Radio { seed: seed.into() });
    }

    fn send(&self, request: Request) {
        if let Some(requests) = &self.requests {
            let _ = requests.send(request);
        }
    }

    pub fn poll(&mut self) -> Vec<Reply> {
        self.replies.try_iter().collect()
    }
}

impl Drop for ServiceWorker {
    fn drop(&mut self) {
        // Closing the request channel ends the loop. The thread is detached
        // rather than joined so quitting never waits on a slow network call.
        self.requests.take();
        self.thread.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track::TrackSource;
    use crate::ytm::ServiceError;
    use std::time::{Duration, Instant};

    struct Fake;
    impl MusicService for Fake {
        fn search(&self, query: &str) -> Result<Vec<Track>, ServiceError> {
            if query == "boom" {
                return Err(ServiceError::new("network error"));
            }
            Ok(vec![Track::new(
                query,
                "Artist",
                TrackSource::youtube_music("aaaaaaaaaaa"),
            )])
        }

        fn details(&self, video_id: &str) -> Result<TrackInfo, ServiceError> {
            Ok(TrackInfo {
                title: Some(format!("title of {video_id}")),
                ..TrackInfo::default()
            })
        }
    }

    fn wait_for(worker: &mut ServiceWorker, count: usize) -> Vec<Reply> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut replies = Vec::new();
        while replies.len() < count {
            replies.extend(worker.poll());
            assert!(Instant::now() < deadline, "worker never replied");
            thread::sleep(Duration::from_millis(5));
        }
        replies
    }

    #[test]
    fn search_replies_carry_the_request_id() {
        let mut worker = ServiceWorker::spawn(Fake);
        let id = worker.submit_search("hello");
        let Reply::Search(reply) = wait_for(&mut worker, 1).remove(0) else {
            panic!("expected a search reply");
        };
        assert_eq!(reply.id, id);
        assert_eq!(reply.result.unwrap()[0].title, "hello");
    }

    #[test]
    fn errors_are_reported_as_text() {
        let mut worker = ServiceWorker::spawn(Fake);
        worker.submit_search("boom");
        let Reply::Search(reply) = wait_for(&mut worker, 1).remove(0) else {
            panic!("expected a search reply");
        };
        assert_eq!(reply.result, Err("network error".to_string()));
    }

    struct Shelves;
    impl MusicService for Shelves {
        fn search(&self, _: &str) -> Result<Vec<Track>, ServiceError> {
            Ok(Vec::new())
        }

        fn search_collections(
            &self,
            query: &str,
            filter: SearchFilter,
        ) -> Result<Vec<Collection>, ServiceError> {
            Ok(vec![Collection {
                kind: filter.collection_kind().unwrap(),
                name: query.to_string(),
                subtitle: String::new(),
                browse_id: "MPREb_x".into(),
                artist: None,
                year: None,
            }])
        }

        fn collection_tracks(&self, collection: &Collection) -> Result<Vec<Track>, ServiceError> {
            Ok(vec![Track::new(
                format!("{} opener", collection.name),
                "Artist",
                TrackSource::youtube_music("aaaaaaaaaaa"),
            )])
        }
    }

    #[test]
    fn collections_and_opens_are_answered_with_their_own_replies() {
        let mut worker = ServiceWorker::spawn(Shelves);
        let search_id = worker.submit_collections("abbey", SearchFilter::Albums);
        let Reply::Collections(reply) = wait_for(&mut worker, 1).remove(0) else {
            panic!("expected a collections reply");
        };
        assert_eq!(reply.id, search_id);
        let album = reply.result.unwrap().remove(0);
        assert_eq!(album.name, "abbey");

        let open_id = worker.submit_open(album);
        let Reply::Opened(reply) = wait_for(&mut worker, 1).remove(0) else {
            panic!("expected an opened reply");
        };
        assert_eq!(reply.id, open_id);
        assert_eq!(reply.name, "abbey");
        assert_eq!(reply.result.unwrap()[0].title, "abbey opener");
    }

    #[test]
    fn unsupported_services_report_an_error_instead_of_panicking() {
        let mut worker = ServiceWorker::spawn(Fake);
        worker.submit_collections("x", SearchFilter::Artists);
        let Reply::Collections(reply) = wait_for(&mut worker, 1).remove(0) else {
            panic!("expected a collections reply");
        };
        assert!(reply.result.is_err());
    }

    #[test]
    fn details_lookups_are_answered_by_video_id() {
        let mut worker = ServiceWorker::spawn(Fake);
        worker.submit_details("bbbbbbbbbbb");
        let Reply::Details(reply) = wait_for(&mut worker, 1).remove(0) else {
            panic!("expected a details reply");
        };
        assert_eq!(reply.video_id, "bbbbbbbbbbb");
        assert_eq!(
            reply.result.unwrap().title.as_deref(),
            Some("title of bbbbbbbbbbb")
        );
    }
}
