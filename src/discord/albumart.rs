//! Album art lookup via MusicBrainz + CoverArtArchive.

use super::playback::Cover;
use crate::error::Error;
use crate::track::TrackInfo;
use musicbrainz_rs::api_bindium::ureq::{self, Agent, config::Config};
use musicbrainz_rs::client::MusicBrainzClient;
use musicbrainz_rs::entity::release_group::ReleaseGroup;
use musicbrainz_rs::prelude::*;
use std::time::Duration;

const USER_AGENT: &str = concat!(
    "Swoncord/",
    env!("CARGO_PKG_VERSION"),
    " ( https://jonasbengtson.se )"
);

/// MusicBrainz relevance (0–100) below which a hit is a different album that
/// merely shares words with the one playing.
const MIN_SCORE: u8 = 90;

pub(super) trait ArtworkLookup {
    fn lookup(&mut self, track: &TrackInfo, cancelled: &dyn Fn() -> bool) -> Cover;
}

/// Resolves an album's front cover-art URL from its metadata.
pub struct AlbumArtRequester {
    client: MusicBrainzClient,
    /// Shared with `client`, so both upstreams have the same deadline.
    http: Agent,
}

impl AlbumArtRequester {
    pub fn new() -> Self {
        // Only the artwork helper waits on these requests.
        let http = Agent::new_with_config(
            Config::builder()
                .user_agent(USER_AGENT)
                .timeout_global(Some(Duration::from_secs(10)))
                .build(),
        );
        let mut client = MusicBrainzClient::default();
        client.api_client.agent = http.clone();
        // This is an attempt count, not additional retries. Disable internal
        // retry sleeps so stale artwork cannot occupy the worker indefinitely.
        client.api_client.max_retries = 1;

        Self { client, http }
    }

    /// Returns the front cover-art URL for `t`'s album, or [`Error::NoData`] if
    /// no release matches or the art is missing.
    pub fn get_album_art(&self, t: &TrackInfo) -> Result<String, Error> {
        let release_id = self.find_release(t)?;
        let cover_art_url = format!(
            "https://coverartarchive.org/release-group/{}/front-250",
            release_id
        );

        self.check_cover(&cover_art_url)?;
        Ok(cover_art_url)
    }

    fn check_cover(&self, url: &str) -> Result<(), Error> {
        match self.http.head(url).call() {
            Ok(_) => Ok(()),
            Err(ureq::Error::StatusCode(404)) => Err(Error::NoData),
            Err(error) => Err(error.into()),
        }
    }

    /// Searches MusicBrainz for the album as tagged, then with trailing
    /// qualifiers stripped, returning the first confident release-group id.
    /// The artist stays in both queries: an album name alone matches whichever
    /// "Greatest Hits" MusicBrainz ranks first.
    fn find_release(&self, t: &TrackInfo) -> Result<String, Error> {
        let (artist, album) = (t.artist.trim(), t.album.trim());
        if album.is_empty() {
            return Err(Error::NoData);
        }
        let cleaned = clean_album_name(album);
        let mut albums = vec![album];
        if !cleaned.is_empty() && cleaned != album {
            albums.push(cleaned);
        }

        for (index, album) in albums.into_iter().enumerate() {
            // The synchronous MusicBrainz client has no built-in rate limiter.
            if index > 0 {
                std::thread::sleep(Duration::from_secs(1));
            }
            let results = ReleaseGroup::search(release_group_query(artist, album))
                .execute_with_client(&self.client)?;
            // Results are ordered by score, so the first confident hit is the best.
            if let Some(group) = results
                .entities
                .into_iter()
                .find(|group| group.score.is_none_or(|score| score >= MIN_SCORE))
            {
                return Ok(group.id);
            }
        }

        Err(Error::NoData)
    }
}

fn release_group_query(artist: &str, album: &str) -> String {
    if artist.is_empty() {
        return format!("releasegroup:{}", phrase(album));
    }
    format!(
        "artist:{} AND releasegroup:{}",
        phrase(artist),
        phrase(album)
    )
}

/// A quoted Lucene phrase. Quoting neutralizes every operator except the quote
/// and the escape character themselves.
fn phrase(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Strips trailing parenthetical/bracketed qualifiers from an album name, e.g.
/// "Album (Deluxe Edition)" or "Album [Remaster] (Bonus)" -> "Album". Each
/// qualifier must be separated from what precedes it by whitespace.
fn clean_album_name(album: &str) -> &str {
    let mut rest = album;
    while let Some(body) = rest.strip_suffix([')', ']']) {
        let Some(open) = body.rfind(['(', '[', ')', ']']) else {
            break;
        };
        if !body[open..].starts_with(['(', '[']) {
            break;
        }
        let before = &body[..open];
        let trimmed = before.trim_end();
        if trimmed.len() == before.len() {
            break;
        }
        rest = trimmed;
    }
    rest
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    #[test]
    fn http_failure_is_distinct_from_missing_art_and_later_requests_recover() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/front-250", server.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            for status in ["503 Service Unavailable", "404 Not Found", "200 OK"] {
                let (mut stream, _) = server.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = BufReader::new(&mut stream);
                let mut line = String::new();
                while request.read_line(&mut line).unwrap() > 0 {
                    if line == "\r\n" {
                        break;
                    }
                    line.clear();
                }
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
        });
        let mut requester = AlbumArtRequester::new();
        requester.http = Agent::new_with_config(
            Config::builder()
                .proxy(None)
                .timeout_global(Some(Duration::from_secs(2)))
                .build(),
        );
        assert!(matches!(
            requester.check_cover(&url),
            Err(Error::Http(ureq::Error::StatusCode(503)))
        ));
        assert!(matches!(requester.check_cover(&url), Err(Error::NoData)));
        assert!(requester.check_cover(&url).is_ok());
        worker.join().unwrap();
    }

    #[test]
    fn clean_album_name_strips_trailing_qualifiers() {
        assert_eq!(clean_album_name("Album (Deluxe Edition)"), "Album");
        assert_eq!(clean_album_name("Album [Remaster]"), "Album");
        assert_eq!(clean_album_name("Album [Remaster] (Bonus)"), "Album");
        assert_eq!(clean_album_name("Album  (Live)\t[2019]"), "Album");
        assert_eq!(clean_album_name("Ålbum (Édition Deluxe)"), "Ålbum");
    }

    #[test]
    fn clean_album_name_leaves_plain_names_untouched() {
        assert_eq!(clean_album_name("Plain Album"), "Plain Album");
        // Parentheses that are part of the title (not trailing-separated) stay.
        assert_eq!(clean_album_name("Album(NoSpace)"), "Album(NoSpace)");
        assert_eq!(clean_album_name("Album (A)(B)"), "Album (A)(B)");
        assert_eq!(clean_album_name("Album (Live) Again"), "Album (Live) Again");
        assert_eq!(clean_album_name("Album (a (b))"), "Album (a (b))");
        assert_eq!(clean_album_name("Album )"), "Album )");
    }

    #[test]
    fn queries_keep_the_artist_and_escape_quotes() {
        assert_eq!(
            release_group_query("David Bowie", r#""Heroes""#),
            r#"artist:"David Bowie" AND releasegroup:"\"Heroes\"""#
        );
        assert_eq!(
            release_group_query("AC/DC", r"Back\Black"),
            r#"artist:"AC/DC" AND releasegroup:"Back\\Black""#
        );
        assert_eq!(release_group_query("", "Album"), r#"releasegroup:"Album""#);
    }
}
