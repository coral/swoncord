//! Independent workers for Discord presence and optional album artwork.

mod albumart;
mod artwork_process;
mod ipc;
mod playback;
mod transport;

use crate::latest;
use crate::track::TrackUpdate;
use albumart::ArtworkLookup;
use artwork_process::ArtworkProcess;
pub(crate) use artwork_process::run_helper;
use crossbeam_channel::{self as channel, Receiver};
use playback::{ArtworkRequest, ArtworkResult, Cover, Playback};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use transport::{Clock, Connection, DiscordTransport, SystemClock, Transport};

/// Starts workers without connecting to Discord or making HTTP requests on the
/// main thread. Discord may be absent when Swoncord starts (e.g. at login).
pub fn start(
    rx: latest::Receiver<TrackUpdate>,
    enabled: Arc<AtomicBool>,
    wake: Receiver<()>,
) -> std::io::Result<JoinHandle<()>> {
    let (requests, pending) = latest::channel();
    let (results, artwork) = latest::channel();
    thread::Builder::new()
        .name("swoncord-artwork".into())
        .spawn(move || {
            run_artwork(ArtworkProcess, pending, results);
        })?;
    thread::Builder::new()
        .name("swoncord-discord".into())
        .spawn(move || {
            let connection = Connection::new(DiscordTransport::new(), SystemClock);
            pump(rx, enabled, wake, requests, artwork, connection);
        })
}

fn run_artwork(
    mut lookup: impl ArtworkLookup,
    requests: latest::Receiver<ArtworkRequest>,
    results: latest::Sender<ArtworkResult>,
) {
    let mut next_lookup = Instant::now();
    // Definitive answers for this session, so returning to an album (or one
    // with no art) costs nothing. Failures are never cached.
    let mut known: HashMap<(String, String), Cover> = HashMap::new();
    while requests.ready().recv().is_ok() {
        let Some(request) = requests.take() else {
            continue;
        };
        let key = (request.track.artist.clone(), request.track.album.clone());
        if let Some(cover) = known.get(&key) {
            log::info!(
                "Artwork lookup answered from cache: generation={}, cover={cover:?}",
                request.generation
            );
            let result = ArtworkResult {
                generation: request.generation,
                cover: cover.clone(),
            };
            if results.send(result).is_err() {
                break;
            }
            continue;
        }
        // Space searches across helpers too, including during rapid skipping.
        thread::sleep(next_lookup.saturating_duration_since(Instant::now()));
        if requests.has_pending() {
            // Superseded while waiting; its wakeup is still queued.
            continue;
        }
        log::info!(
            "Artwork lookup starting: generation={}, artist={:?}, album={:?}",
            request.generation,
            request.track.artist,
            request.track.album
        );
        let started = Instant::now();
        let result = ArtworkResult {
            generation: request.generation,
            cover: lookup.lookup(&request.track, &|| requests.has_pending()),
        };
        next_lookup = Instant::now() + Duration::from_secs(1);
        log::info!(
            "Artwork lookup finished: generation={}, elapsed={:?}, cover={:?}",
            result.generation,
            started.elapsed(),
            result.cover
        );
        if result.cover != Cover::Failed {
            known.insert(key, result.cover.clone());
        }
        if results.send(result).is_err() {
            break;
        }
    }
}

fn pump<T: Transport, C: Clock>(
    rx: latest::Receiver<TrackUpdate>,
    enabled: Arc<AtomicBool>,
    mut wake: Receiver<()>,
    requests: latest::Sender<ArtworkRequest>,
    artwork: latest::Receiver<ArtworkResult>,
    mut connection: Connection<T, C>,
) {
    let mut playback = Playback::default();
    let mut was_enabled = enabled.load(Ordering::Relaxed);
    let mut art_ready = artwork.ready().clone();
    loop {
        // Consume the newest observation before accepting an artwork result.
        // The generation check rejects results for replaced albums.
        if let Some(update) = rx.take()
            && let Some(request) = playback.apply(update)
        {
            let _ = requests.send(request);
        }
        if let Some(result) = artwork.take() {
            playback.accept_artwork(result, Instant::now());
        }
        if let Some(request) = playback.retry_artwork(Instant::now()) {
            let _ = requests.send(request);
        }

        let is_enabled = enabled.load(Ordering::Relaxed);
        connection.publish(playback.presence(is_enabled), is_enabled != was_enabled);
        was_enabled = is_enabled;

        let mut timeout = connection.wait_timeout();
        if let Some(retry) = playback.retry_wait(Instant::now()) {
            timeout = timeout.min(retry);
        }
        channel::select! {
            recv(rx.ready()) -> event => if event.is_err() { break; },
            recv(wake) -> event => if event.is_err() { wake = channel::never(); },
            recv(art_ready) -> event => if event.is_err() { art_ready = channel::never(); },
            default(timeout) => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track::{State, TrackInfo};
    use playback::Presence;
    use std::time::Duration;

    struct BlockedLookup {
        started: channel::Sender<String>,
        release: Receiver<()>,
    }
    impl ArtworkLookup for BlockedLookup {
        fn lookup(&mut self, track: &TrackInfo, _cancelled: &dyn Fn() -> bool) -> Cover {
            self.started.send(track.title.clone()).unwrap();
            self.release.recv().unwrap();
            Cover::Found(format!("art:{}", track.title))
        }
    }

    struct RecordingTransport(channel::Sender<Option<String>>);
    impl Transport for RecordingTransport {
        type Error = ();
        fn connect(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        fn update(&mut self, presence: &Presence<'_>) -> Result<(), Self::Error> {
            self.0.send(Some(presence.track.title.clone())).unwrap();
            Ok(())
        }
        fn clear(&mut self) -> Result<(), Self::Error> {
            self.0.send(None).unwrap();
            Ok(())
        }
        fn disconnect(&mut self) {}
    }

    #[test]
    fn blocked_artwork_does_not_delay_initial_presence_or_disable() {
        let (tx, rx) = latest::channel();
        let (requests, pending) = latest::channel();
        let (results, artwork) = latest::channel();
        let (started_tx, started) = channel::bounded(1);
        let (release, release_rx) = channel::bounded(1);
        let art_thread = thread::spawn(move || {
            run_artwork(
                BlockedLookup {
                    started: started_tx,
                    release: release_rx,
                },
                pending,
                results,
            )
        });
        let enabled = Arc::new(AtomicBool::new(true));
        let (wake_tx, wake) = channel::bounded(1);
        let (writes_tx, writes) = channel::unbounded();
        tx.send(TrackUpdate {
            state: State::Playing,
            track: TrackInfo {
                title: "Song".into(),
                album: "Album".into(),
                ..Default::default()
            },
            observed_at: 1000,
        })
        .unwrap();
        let worker_enabled = enabled.clone();
        let worker = thread::spawn(move || {
            pump(
                rx,
                worker_enabled,
                wake,
                requests,
                artwork,
                Connection::new(RecordingTransport(writes_tx), SystemClock),
            )
        });
        assert_eq!(
            started.recv_timeout(Duration::from_secs(2)).unwrap(),
            "Song"
        );
        assert_eq!(
            writes.recv_timeout(Duration::from_secs(2)).unwrap(),
            Some("Song".into())
        );
        enabled.store(false, Ordering::Relaxed);
        wake_tx.send(()).unwrap();
        assert_eq!(writes.recv_timeout(Duration::from_secs(2)).unwrap(), None);
        // The lookup remains blocked until explicitly released by the test.
        drop(tx);
        worker.join().unwrap();
        release.send(()).unwrap();
        art_thread.join().unwrap();
    }

    #[test]
    fn different_album_cancels_inflight_lookup_and_starts_latest_pending_album() {
        struct CancellableLookup {
            started: channel::Sender<String>,
            cancelled: channel::Sender<String>,
            release: Receiver<()>,
        }
        impl ArtworkLookup for CancellableLookup {
            fn lookup(&mut self, track: &TrackInfo, cancelled: &dyn Fn() -> bool) -> Cover {
                self.started.send(track.album.clone()).unwrap();
                loop {
                    if cancelled() {
                        self.cancelled.send(track.album.clone()).unwrap();
                        return Cover::Failed;
                    }
                    if self.release.recv_timeout(Duration::from_millis(5)).is_ok() {
                        return Cover::Found(format!("art:{}", track.album));
                    }
                }
            }
        }
        let (requests, pending) = latest::channel();
        let (results, artwork) = latest::channel();
        let (started_tx, started) = channel::unbounded();
        let (cancelled_tx, cancelled) = channel::unbounded();
        let (release, release_rx) = channel::bounded(1);
        let worker = thread::spawn(move || {
            run_artwork(
                CancellableLookup {
                    started: started_tx,
                    cancelled: cancelled_tx,
                    release: release_rx,
                },
                pending,
                results,
            )
        });
        let request = |generation, album: &str| ArtworkRequest {
            generation,
            track: TrackInfo {
                album: album.into(),
                ..Default::default()
            },
        };
        requests.send(request(1, "A")).unwrap();
        assert_eq!(started.recv_timeout(Duration::from_secs(2)).unwrap(), "A");
        requests.send(request(2, "B")).unwrap();
        requests.send(request(3, "C")).unwrap();
        // A is still blocked: it must cancel without an explicit release.
        assert_eq!(cancelled.recv_timeout(Duration::from_secs(1)).unwrap(), "A");
        assert_eq!(started.recv_timeout(Duration::from_secs(2)).unwrap(), "C");
        release.send(()).unwrap();
        drop(requests);
        worker.join().unwrap();
        let result = artwork.take().unwrap();
        assert_eq!(result.generation, 3);
        assert_eq!(result.cover, Cover::Found("art:C".into()));
    }

    #[test]
    fn definitive_answers_are_cached_per_album_and_failures_are_not() {
        struct Scripted {
            answers: Vec<Cover>,
            calls: channel::Sender<String>,
        }
        impl ArtworkLookup for Scripted {
            fn lookup(&mut self, track: &TrackInfo, _cancelled: &dyn Fn() -> bool) -> Cover {
                self.calls.send(track.album.clone()).unwrap();
                self.answers.remove(0)
            }
        }
        let (requests, pending) = latest::channel();
        let (results, artwork) = latest::channel();
        let (calls_tx, calls) = channel::unbounded();
        let worker = thread::spawn(move || {
            run_artwork(
                Scripted {
                    answers: vec![Cover::Failed, Cover::Found("art:A".into()), Cover::Missing],
                    calls: calls_tx,
                },
                pending,
                results,
            )
        });
        let mut generation = 0;
        let mut ask = |album: &str| {
            generation += 1;
            requests
                .send(ArtworkRequest {
                    generation,
                    track: TrackInfo {
                        artist: "Artist".into(),
                        album: album.into(),
                        ..Default::default()
                    },
                })
                .unwrap();
            artwork
                .ready()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            let result = artwork.take().unwrap();
            assert_eq!(result.generation, generation);
            result.cover
        };
        assert_eq!(ask("A"), Cover::Failed);
        assert_eq!(ask("A"), Cover::Found("art:A".into())); // failure was not cached
        assert_eq!(ask("B"), Cover::Missing);
        assert_eq!(ask("A"), Cover::Found("art:A".into()));
        assert_eq!(ask("B"), Cover::Missing);
        drop(requests);
        worker.join().unwrap();
        assert_eq!(calls.try_iter().collect::<Vec<_>>(), ["A", "A", "B"]);
    }

    #[test]
    fn artwork_worker_skips_superseded_pending_requests() {
        let (requests, pending) = latest::channel();
        let (results, artwork) = latest::channel();
        let (started_tx, started) = channel::bounded(1);
        let (release, release_rx) = channel::bounded(1);
        let worker = thread::spawn(move || {
            run_artwork(
                BlockedLookup {
                    started: started_tx,
                    release: release_rx,
                },
                pending,
                results,
            )
        });
        let request = |generation, title: &str| ArtworkRequest {
            generation,
            track: TrackInfo {
                title: title.into(),
                album: title.into(),
                ..Default::default()
            },
        };
        requests.send(request(1, "A")).unwrap();
        assert_eq!(started.recv_timeout(Duration::from_secs(2)).unwrap(), "A");
        requests.send(request(2, "B")).unwrap();
        requests.send(request(3, "C")).unwrap();
        release.send(()).unwrap();
        assert_eq!(started.recv_timeout(Duration::from_secs(2)).unwrap(), "C");
        artwork
            .ready()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(artwork.take().unwrap().generation, 1);
        drop(requests);
        release.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(artwork.take().unwrap().generation, 3);
    }
}
