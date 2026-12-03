//! Discord I/O and retry scheduling, owned exclusively by the presence worker.

use super::ipc::IpcClient;
use super::playback::{Anchor, Presence};
use crate::track::TrackInfo;
use discord_rich_presence::activity;
use log::{debug, info, warn};
use std::fmt::Debug;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const DISCORD_APP_ID: &str = "1076384656850698240";
const FIELD_MAX: usize = 128;
const UPDATE_THROTTLE: Duration = Duration::from_secs(4);
/// An unchanged presence is rewritten this often. The write is what notices a
/// restarted Discord and picks up clients that appeared since the last one.
const KEEPALIVE: Duration = Duration::from_secs(15);
const RECV_TIMEOUT: Duration = Duration::from_secs(5);
/// Sleep when connected with nothing shown: only an event can create work.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const RETRY_INITIAL: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

pub(super) trait Clock {
    fn now(&self) -> Instant;
}

pub(super) struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

pub(super) trait Transport {
    type Error: Debug;
    fn connect(&mut self) -> Result<(), Self::Error>;
    fn update(&mut self, presence: &Presence<'_>) -> Result<(), Self::Error>;
    fn clear(&mut self) -> Result<(), Self::Error>;
    fn disconnect(&mut self);
}

/// Publishes to every reachable Discord socket: Discord exposes one per
/// running client and per signed-in account, and the first is not necessarily
/// the account the user is looking at.
pub(super) struct DiscordTransport {
    clients: Vec<(PathBuf, IpcClient)>,
}

impl DiscordTransport {
    pub fn new() -> Self {
        Self {
            clients: Vec::new(),
        }
    }

    /// Connects sockets we are not on yet (a Discord client or account that
    /// appeared later). Returns the last failure for the caller to report.
    fn attach(&mut self) -> Option<std::io::Error> {
        let mut last_error = None;
        for path in IpcClient::socket_paths() {
            if self.clients.iter().any(|(known, _)| *known == path) {
                continue;
            }
            match IpcClient::connect(&path, DISCORD_APP_ID) {
                Ok(client) => {
                    info!("Discord IPC connected: {}", path.display());
                    self.clients.push((path, client));
                }
                Err(error) => {
                    // Stale socket files are common; they refuse immediately.
                    debug!("Discord IPC unavailable at {}: {error:?}", path.display());
                    last_error = Some(error);
                }
            }
        }
        last_error
    }

    /// Writes to every socket, dropping the ones that fail. Fails only when no
    /// Discord accepted the write, so one dead client cannot disturb the rest.
    fn write_all(
        &mut self,
        mut write: impl FnMut(&mut IpcClient) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let mut last_error = self.attach();
        self.clients
            .retain_mut(|(path, client)| match write(client) {
                Ok(()) => true,
                Err(error) => {
                    warn!("Discord IPC dropped at {}: {error:?}", path.display());
                    last_error = Some(error);
                    false
                }
            });
        if self.clients.is_empty() {
            return Err(last_error.unwrap_or_else(|| std::io::ErrorKind::NotConnected.into()));
        }
        Ok(())
    }
}

impl Transport for DiscordTransport {
    type Error = std::io::Error;

    fn connect(&mut self) -> Result<(), Self::Error> {
        // Fresh sockets discard partial frames after a failed exchange.
        self.clients.clear();
        let error = self.attach();
        if self.clients.is_empty() {
            return Err(error.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "Discord IPC socket not found")
            }));
        }
        Ok(())
    }

    fn disconnect(&mut self) {
        self.clients.clear();
    }

    fn update(&mut self, presence: &Presence<'_>) -> Result<(), Self::Error> {
        let state = presence_field(&presence.track.artist);
        let details = presence_field(&presence.track.title);
        let large_text = presence_field(&presence.track.album);
        let mut assets = activity::Assets::new()
            .large_image(presence.cover.unwrap_or("sw2"))
            .small_text("Listening");
        if let Some(text) = &large_text {
            assets = assets.large_text(text);
        }
        let mut payload = activity::Activity::new()
            .activity_type(activity::ActivityType::Listening)
            .status_display_type(activity::StatusDisplayType::State)
            .assets(assets);
        if let Some(state) = &state {
            payload = payload.state(state);
        }
        if let Some(details) = &details {
            payload = payload.details(details);
        }
        if let Some(anchor) = presence.anchor {
            let mut timestamps = activity::Timestamps::new().start(anchor.start);
            if let Some(end) = anchor.end {
                timestamps = timestamps.end(end);
            }
            payload = payload.timestamps(timestamps);
        }
        self.write_all(|client| client.set_activity(Some(&payload)))
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.write_all(|client| client.set_activity(None))
    }
}

/// What Discord was last told, to recognize a presence that has not changed.
struct Published {
    track: TrackInfo,
    cover: Option<String>,
    anchor: Option<Anchor>,
}

impl Published {
    fn of(presence: &Presence<'_>) -> Self {
        Self {
            track: presence.track.clone(),
            cover: presence.cover.map(str::to_owned),
            anchor: presence.anchor,
        }
    }

    fn matches(&self, presence: &Presence<'_>) -> bool {
        self.track == *presence.track
            && self.cover.as_deref() == presence.cover
            && self.anchor == presence.anchor
    }
}

pub(super) struct Connection<T, C> {
    transport: T,
    clock: C,
    connected: bool,
    active: bool,
    published: Option<Published>,
    /// When `publish` next has a write to make without a new event.
    due: Option<Instant>,
    last_updated: Option<Instant>,
    retry_at: Option<Instant>,
    retry_delay: Duration,
}

impl<T: Transport, C: Clock> Connection<T, C> {
    pub fn new(transport: T, clock: C) -> Self {
        Self {
            transport,
            clock,
            connected: false,
            active: false,
            published: None,
            due: None,
            last_updated: None,
            retry_at: None,
            retry_delay: RETRY_INITIAL,
        }
    }

    pub fn publish(&mut self, presence: Option<Presence<'_>>, force: bool) {
        let now = self.clock.now();
        if !self.connected {
            if self.retry_at.is_some_and(|retry_at| now < retry_at) {
                return;
            }
            if let Err(e) = self.transport.connect() {
                warn!("Discord connection failed: {e:?}");
                self.failed();
                return;
            }
            self.connected = true;
            // Synchronize even when disabled/paused: don't assume the remote
            // state after reconnecting, and don't throttle the first write.
            self.active = true;
            self.published = None;
            self.last_updated = None;
            self.retry_at = None;
        }

        self.due = None;
        if presence.is_none() && !self.active {
            return;
        }
        if !force && let Some(last) = self.last_updated {
            let unchanged = match (&presence, &self.published) {
                (Some(presence), Some(published)) => published.matches(presence),
                _ => false,
            };
            let interval = if unchanged {
                KEEPALIVE
            } else {
                UPDATE_THROTTLE
            };
            if now.duration_since(last) < interval {
                self.due = Some(last + interval);
                return;
            }
        }
        let published = presence.as_ref().map(Published::of);
        let result = match presence {
            Some(presence) => self.transport.update(&presence),
            None => self.transport.clear(),
        };
        match result {
            Ok(()) => {
                let now = self.clock.now();
                self.active = published.is_some();
                self.due = self.active.then(|| now + KEEPALIVE);
                self.published = published;
                self.last_updated = Some(now);
                self.retry_delay = RETRY_INITIAL;
            }
            Err(e) => {
                warn!("Discord presence write failed: {e:?}");
                self.failed();
            }
        }
    }

    fn failed(&mut self) {
        self.connected = false;
        self.published = None;
        self.due = None;
        self.transport.disconnect();
        self.retry_at = Some(self.clock.now() + self.retry_delay);
        self.retry_delay = (self.retry_delay * 2).min(RETRY_MAX);
    }

    pub fn wait_timeout(&self) -> Duration {
        let now = self.clock.now();
        if let Some(retry_at) = self.retry_at {
            return retry_at.saturating_duration_since(now).min(RECV_TIMEOUT);
        }
        match self.due {
            Some(due) => due.saturating_duration_since(now),
            None => IDLE_TIMEOUT,
        }
    }
}

/// Discord text fields accept 2–128 characters; omit empty values.
fn presence_field(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut field: String = trimmed.chars().take(FIELD_MAX).collect();
    while field.chars().count() < 2 {
        field.push(' ');
    }
    Some(field)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    #[derive(Clone)]
    struct FakeClock(Rc<Cell<Instant>>);
    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            self.0.get()
        }
    }
    impl FakeClock {
        fn advance(&self, seconds: u64) {
            self.0.set(self.0.get() + Duration::from_secs(seconds));
        }
    }

    #[derive(Default)]
    struct FakeTransport {
        connects: usize,
        connect_results: VecDeque<Result<(), &'static str>>,
        writes: Vec<Option<String>>,
        fail_write: bool,
    }
    impl Transport for FakeTransport {
        type Error = &'static str;
        fn connect(&mut self) -> Result<(), Self::Error> {
            self.connects += 1;
            self.connect_results.pop_front().unwrap_or(Ok(()))
        }
        fn update(&mut self, presence: &Presence<'_>) -> Result<(), Self::Error> {
            self.writes.push(Some(presence.track.title.clone()));
            if std::mem::take(&mut self.fail_write) {
                Err("disconnected")
            } else {
                Ok(())
            }
        }
        fn clear(&mut self) -> Result<(), Self::Error> {
            self.writes.push(None);
            if std::mem::take(&mut self.fail_write) {
                Err("disconnected")
            } else {
                Ok(())
            }
        }
        fn disconnect(&mut self) {}
    }

    fn presence(track: &TrackInfo) -> Option<Presence<'_>> {
        Some(Presence {
            track,
            cover: None,
            anchor: None,
        })
    }

    #[test]
    fn discord_can_start_later_and_receives_the_latest_track() {
        let clock = FakeClock(Rc::new(Cell::new(Instant::now())));
        let transport = FakeTransport {
            connect_results: [Err("absent"), Err("absent"), Ok(())].into(),
            ..Default::default()
        };
        let mut connection = Connection::new(transport, clock.clone());
        let old = TrackInfo {
            title: "Old".into(),
            ..Default::default()
        };
        let current = TrackInfo {
            title: "Current".into(),
            ..Default::default()
        };
        connection.publish(presence(&old), false);
        assert_eq!(connection.wait_timeout(), Duration::from_secs(1));
        connection.publish(presence(&current), true);
        assert_eq!(connection.transport.connects, 1); // toggles don't bypass backoff
        clock.advance(1);
        connection.publish(presence(&current), false);
        assert_eq!(connection.wait_timeout(), Duration::from_secs(2));
        clock.advance(2);
        connection.publish(presence(&current), false);
        assert_eq!(connection.transport.writes, vec![Some("Current".into())]);
    }

    #[test]
    fn reconnect_republishes_after_a_write_failure() {
        let clock = FakeClock(Rc::new(Cell::new(Instant::now())));
        let mut connection = Connection::new(FakeTransport::default(), clock.clone());
        let track = TrackInfo::default();
        connection.publish(presence(&track), false);
        clock.advance(15);
        connection.transport.fail_write = true;
        connection.publish(presence(&track), false);
        assert!(!connection.connected);
        clock.advance(1);
        connection.publish(presence(&track), false);
        assert_eq!(connection.transport.connects, 2);
        assert!(connection.connected);
        assert_eq!(connection.transport.writes.len(), 3);
    }

    #[test]
    fn failed_clear_is_retried_and_does_not_restore_disabled_presence() {
        let clock = FakeClock(Rc::new(Cell::new(Instant::now())));
        let mut connection = Connection::new(FakeTransport::default(), clock.clone());
        let track = TrackInfo::default();
        connection.publish(presence(&track), false);
        connection.transport.fail_write = true;
        connection.publish(None, true);
        clock.advance(1);
        connection.publish(None, false);
        assert_eq!(
            connection.transport.writes,
            vec![Some("".into()), None, None]
        );
        assert!(!connection.active);
    }

    #[test]
    fn backoff_is_capped_and_resets_after_recovery() {
        let clock = FakeClock(Rc::new(Cell::new(Instant::now())));
        let transport = FakeTransport {
            connect_results: vec![Err("absent"); 10].into(),
            ..Default::default()
        };
        let mut connection = Connection::new(transport, clock.clone());
        for delay in [1, 2, 4, 8, 16, 30, 30, 30, 30, 30] {
            connection.publish(None, false);
            assert_eq!(
                connection.retry_at.unwrap().duration_since(clock.now()),
                Duration::from_secs(delay)
            );
            clock.advance(delay);
        }
        connection.publish(None, false);
        assert!(connection.connected);
        assert_eq!(connection.retry_delay, RETRY_INITIAL);
    }

    #[test]
    fn forced_disable_bypasses_write_throttle() {
        let clock = FakeClock(Rc::new(Cell::new(Instant::now())));
        let mut connection = Connection::new(FakeTransport::default(), clock);
        let track = TrackInfo::default();
        connection.publish(presence(&track), false);
        connection.publish(None, false);
        assert_eq!(connection.transport.writes.len(), 1);
        connection.publish(None, true);
        assert_eq!(connection.transport.writes, vec![Some("".into()), None]);
    }

    #[test]
    fn unchanged_presence_is_only_rewritten_as_a_keepalive() {
        let clock = FakeClock(Rc::new(Cell::new(Instant::now())));
        let mut connection = Connection::new(FakeTransport::default(), clock.clone());
        let first = TrackInfo {
            title: "First".into(),
            ..Default::default()
        };
        let second = TrackInfo {
            title: "Second".into(),
            ..Default::default()
        };
        connection.publish(presence(&first), false);
        assert_eq!(connection.wait_timeout(), KEEPALIVE);
        clock.advance(10);
        connection.publish(presence(&first), false);
        assert_eq!(connection.transport.writes.len(), 1);
        assert_eq!(connection.wait_timeout(), Duration::from_secs(5));
        clock.advance(5);
        connection.publish(presence(&first), false);
        assert_eq!(connection.transport.writes.len(), 2); // keepalive

        // A change is written as soon as the throttle allows, not at the keepalive.
        clock.advance(1);
        connection.publish(presence(&second), false);
        assert_eq!(connection.transport.writes.len(), 2);
        assert_eq!(connection.wait_timeout(), Duration::from_secs(3));
        clock.advance(3);
        connection.publish(presence(&second), false);
        assert_eq!(
            connection.transport.writes.last().unwrap().as_deref(),
            Some("Second")
        );

        // Cover or progress changes count as changes too.
        clock.advance(4);
        connection.publish(
            Some(Presence {
                track: &second,
                cover: Some("art"),
                anchor: None,
            }),
            false,
        );
        assert_eq!(connection.transport.writes.len(), 4);
    }

    #[test]
    fn idle_connection_sleeps_until_an_event() {
        let clock = FakeClock(Rc::new(Cell::new(Instant::now())));
        let mut connection = Connection::new(FakeTransport::default(), clock.clone());
        let track = TrackInfo::default();
        connection.publish(presence(&track), false);
        clock.advance(4);
        connection.publish(None, false);
        assert_eq!(connection.transport.writes, vec![Some("".into()), None]);
        assert_eq!(connection.wait_timeout(), IDLE_TIMEOUT);
        clock.advance(3600);
        connection.publish(None, false);
        assert_eq!(connection.transport.writes.len(), 2);
    }

    #[test]
    fn presence_fields_pad_omit_and_truncate_unicode_safely() {
        assert_eq!(presence_field("J").as_deref(), Some("J "));
        assert_eq!(presence_field("   "), None);
        assert_eq!(
            presence_field(" Normal Title ").as_deref(),
            Some("Normal Title")
        );
        assert_eq!(
            presence_field(&"🎵".repeat(150)).unwrap().chars().count(),
            FIELD_MAX
        );
    }
}
