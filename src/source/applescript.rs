//! Pull source: poll Swinsian via JXA (osakit) to supplement notifications.
//!
//! Notifications only fire while both Swinsian and swoncord are running and never
//! signal a quit. This source polls once at startup and every
//! [`POLL_INTERVAL_SECS`] to close those gaps: it picks up a track
//! already playing at launch, reports `position`/`duration` to drive the progress
//! bar, and reports "stopped" when Swinsian isn't running (a backstop to the
//! [`super::workspace`] quit observer).
//!
//! osakit must run on the main thread, so the poll is driven by an `NSTimer`
//! scheduled on the main run loop rather than a background thread.

use super::{TrackSource, TrackTx};
use crate::track::{State, TrackInfo, TrackUpdate, unix_now};
use block2::RcBlock;
use log::error;
use objc2_foundation::NSTimer;
use osakit::declare_script;
use serde::{Deserialize, Deserializer};
use std::ptr::NonNull;

/// How often to poll Swinsian, in seconds (`NSTimer` takes an `NSTimeInterval`).
/// Supplements notifications: catches cold starts, corrects progress, and detects
/// a quit as a backstop.
const POLL_INTERVAL_SECS: f64 = 30.0;

declare_script! {
    #[language(JavaScript)]
    #[source(r#"
    function get() {
        // `running()` asks the system, not Swinsian: it neither launches the
        // app nor needs a second Automation grant for System Events. Resolving
        // the name throws when Swinsian is not installed.
        let swinsian;
        try {
            swinsian = Application("Swinsian");
            if (!swinsian.running()) {
                return { state: "stopped" };
            }
        } catch (error) {
            return { state: "stopped" };
        }

        const state = swinsian.playerState();

        if (state === "stopped") {
            return { state: "stopped" };
        }

        const track = swinsian.currentTrack();
        const metadata = {
            // Untagged fields arrive as missing values (null).
            format: track.kind() || "",
            song: track.name() || "",
            artist: track.artist() || "",
            album: track.album() || "",
            dur: track.duration() || 0
        };
        metadata.pos = swinsian.playerPosition() || 0;
        return {
            state: state,
            track: metadata,
            observed_at: Math.floor(Date.now() / 1000)
        };
    }
"#)]
    pub SwinsianState {
        pub fn get() -> PlayerState;
    }
}

#[derive(Deserialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum PlaybackState {
    Playing,
    Paused,
    Stopped,
    Unknown,
}

/// `#[serde(default)]` alone covers absent keys; a null must not fail the poll.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize, Debug, PartialEq)]
pub struct Track {
    #[serde(default, deserialize_with = "null_as_default")]
    pub format: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub song: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub artist: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub album: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub pos: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub dur: f64,
}

#[derive(Deserialize, Debug, PartialEq)]
pub struct PlayerState {
    pub state: PlaybackState,
    #[serde(default)]
    pub track: Option<Track>,
    // OSAKit may represent JavaScript numbers as either integers or doubles.
    #[serde(default)]
    pub observed_at: Option<f64>,
}

impl From<PlaybackState> for State {
    fn from(p: PlaybackState) -> Self {
        match p {
            PlaybackState::Playing => State::Playing,
            PlaybackState::Paused => State::Paused,
            PlaybackState::Stopped => State::Stopped,
            PlaybackState::Unknown => State::Unknown,
        }
    }
}

impl PlayerState {
    /// Preserve the script's position-sampling time across script return and
    /// worker delays. Stopped observations have no position and use receipt time.
    fn into_update(self, received_at: i64) -> TrackUpdate {
        let state = State::from(self.state);
        let track = self
            .track
            .map(|t| TrackInfo {
                artist: t.artist,
                album: t.album,
                title: t.song,
                file_type: Some(t.format),
                position: Some(t.pos),
                duration: Some(t.dur),
            })
            .unwrap_or_default();
        TrackUpdate {
            state,
            track,
            observed_at: self
                .observed_at
                .map(|time| time as i64)
                .unwrap_or(received_at),
        }
    }
}

/// Polls Swinsian via JXA at startup and on a repeating main-run-loop timer.
pub struct AppleScriptSource;

impl TrackSource for AppleScriptSource {
    fn start(self, tx: TrackTx) {
        let script = match SwinsianState::new() {
            Ok(script) => script,
            Err(e) => {
                // Notifications still work without us; degrade gracefully.
                error!("failed to compile Swinsian poll script: {e}");
                return;
            }
        };

        // Immediate poll: pick up a track already playing at launch.
        poll_once(&script, &tx);

        let block = RcBlock::new(move |_timer: NonNull<NSTimer>| {
            poll_once(&script, &tx);
        });
        // Safe: a scheduled timer fires only on the run loop it's added to (the
        // main run loop here), so the block — and the non-Send osakit `Script`
        // it captures — only ever runs on the main thread, which is exactly
        // where osakit requires it. The timer retains the block.
        unsafe {
            let _timer = NSTimer::scheduledTimerWithTimeInterval_repeats_block(
                POLL_INTERVAL_SECS,
                true,
                &block,
            );
        }
    }
}

/// Runs one poll and forwards the result, logging (not panicking) on failure.
fn poll_once(script: &SwinsianState, tx: &TrackTx) {
    match script.get() {
        Ok(player_state) => {
            if let Err(e) = tx.send(player_state.into_update(unix_now())) {
                error!("failed to forward poll update: {e}");
            }
        }
        Err(e) => error!("Swinsian poll failed: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_playing_track_from_jxa_json() {
        let json = r#"{
            "state": "playing",
            "observed_at": 1000.0,
            "track": {
                "format": "AAC", "song": "Song", "artist": "Artist",
                "album": "Album", "pos": 30.0, "dur": 200.0
            }
        }"#;
        let ps: PlayerState = serde_json::from_str(json).unwrap();
        let TrackUpdate {
            state,
            track,
            observed_at,
        } = ps.into_update(1010);

        assert_eq!(observed_at, 1000); // script return / processing delay is excluded
        assert_eq!(state, State::Playing);
        assert_eq!(track.title, "Song");
        assert_eq!(track.artist, "Artist");
        assert_eq!(track.album, "Album");
        assert_eq!(track.file_type.as_deref(), Some("AAC"));
        assert_eq!(track.position, Some(30.0));
        assert_eq!(track.duration, Some(200.0));
    }

    #[test]
    fn null_and_absent_track_fields_do_not_fail_the_poll() {
        let json = r#"{"state": "playing", "track": {"song": "Song", "album": null, "dur": null}}"#;
        let ps: PlayerState = serde_json::from_str(json).unwrap();
        let track = ps.into_update(1000).track;
        assert_eq!(track.title, "Song");
        assert_eq!(track.album, "");
        assert_eq!(track.artist, "");
        assert_eq!(track.duration, Some(0.0));
    }

    #[test]
    fn converts_stopped_to_default_track() {
        let ps: PlayerState = serde_json::from_str(r#"{"state":"stopped"}"#).unwrap();
        let TrackUpdate {
            state,
            track,
            observed_at,
        } = ps.into_update(1000);

        assert_eq!(observed_at, 1000);
        assert_eq!(state, State::Stopped);
        assert_eq!(track, TrackInfo::default());
    }
}
