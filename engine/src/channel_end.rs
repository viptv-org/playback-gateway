//! What an HLS channel lists after it has ended. A closed playlist can be read
//! again from its first part, so only a part it did not list before shows that
//! the channel goes on.
use super::*;

const LOOK_LIMIT: Duration = Duration::from_secs(5);
/// Lands inside a part instead of on the edge to the one before it.
const PART_MARGIN_SECONDS: f64 = 0.1;

/// Where a channel is read on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Start {
    /// Near the live edge, or at the first part of a closed playlist.
    Usual,
    /// At this part of an open playlist.
    Part(usize),
    /// After these seconds of a closed playlist.
    Seconds(f64),
}
impl Start {
    pub(super) fn args(self, cmd: &mut Command) {
        match self {
            Self::Usual => {}
            Self::Part(index) => {
                cmd.arg("-live_start_index").arg(index.to_string());
            }
            Self::Seconds(seconds) => {
                let inside = seconds + PART_MARGIN_SECONDS;
                cmd.arg("-ss").arg(format!("{inside:.3}"));
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Listing {
    first: u64,
    seconds: Vec<f64>,
    closed: bool,
}
impl Listing {
    fn parse(playlist: &str) -> Self {
        let mut listing = Self {
            first: 0,
            seconds: Vec::new(),
            closed: false,
        };
        let mut seconds = 0.0;
        for line in playlist.lines().map(str::trim) {
            if let Some(number) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                listing.first = number.trim().parse().unwrap_or(0);
            } else if let Some(value) = line.strip_prefix("#EXTINF:") {
                let value = value.split(',').next().unwrap_or_default();
                seconds = value.trim().parse().unwrap_or(0.0);
            } else if line == "#EXT-X-ENDLIST" {
                listing.closed = true;
            } else if !line.is_empty() && !line.starts_with('#') {
                listing.seconds.push(std::mem::take(&mut seconds));
            }
        }
        listing
    }
    fn next(&self) -> u64 {
        self.first.saturating_add(self.seconds.len() as u64)
    }
    /// The first part that `had` did not list, if there is one.
    fn start_after(&self, had: &Self) -> Option<Start> {
        if self.seconds.is_empty() {
            return None;
        }
        // An encoder that starts again counts its parts from the beginning.
        let counts_again = self.first < had.first || self.next() < had.next();
        if counts_again || self.first >= had.next() {
            return Some(Start::Usual);
        }
        let known = (had.next() - self.first) as usize;
        if known >= self.seconds.len() {
            return None;
        }
        Some(if self.closed {
            Start::Seconds(self.seconds[..known].iter().sum())
        } else {
            Start::Part(known)
        })
    }
}

async fn read(source: &str, headers: &str) -> Result<Listing, String> {
    let headers = sanitize::header_map(headers);
    let source = direct::Direct::new(validate_url(source)?, &headers, "hls", None, false)?;
    Ok(Listing::parse(&source.media_playlist().await?))
}

/// Where to read a channel on after it has ended, or `None` while it has
/// nothing new. `had` keeps what its closed playlist listed at the end.
pub(super) async fn look(had: &mut Option<Listing>, source: &str, headers: &str) -> Option<Start> {
    let now = timeout(LOOK_LIMIT, read(source, headers)).await;
    match (now, had.as_ref()) {
        (Ok(Ok(now)), Some(had)) => now.start_after(had),
        (Ok(Ok(now)), None) if now.closed => {
            *had = Some(now);
            None
        }
        (_, Some(_)) => None,
        (_, None) => Some(Start::Usual),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(first: u64, parts: usize, closed: bool) -> Listing {
        Listing {
            first,
            seconds: vec![2.0; parts],
            closed,
        }
    }

    #[test]
    fn a_playlist_gives_its_numbers_its_lengths_and_its_end() {
        let open = "#EXTM3U\r\n#EXT-X-TARGETDURATION:6\r\n#EXT-X-MEDIA-SEQUENCE:41\r\n\
            #EXTINF:6.0,first\r\na.ts?key=1\r\n\r\n#EXT-X-DISCONTINUITY\r\n#EXTINF:4.5\r\nb.ts\r\n";
        let mut expected = Listing {
            first: 41,
            seconds: vec![6.0, 4.5],
            closed: false,
        };
        assert_eq!(Listing::parse(open), expected);
        expected.closed = true;
        let closed = format!("{open}#EXT-X-ENDLIST\r\n");
        assert_eq!(Listing::parse(&closed), expected);
        assert_eq!(Listing::parse("#EXTM3U\n#EXTINF:2,\na.ts\n").first, 0);
    }

    #[test]
    fn only_parts_that_were_not_listed_before_are_new() {
        let had = listing(100, 4, true);
        for (now, start) in [
            (listing(100, 4, true), None),
            (listing(102, 2, true), None),
            (listing(100, 4, false), None),
            (listing(100, 5, false), Some(Start::Part(4))),
            (listing(102, 4, false), Some(Start::Part(2))),
            (listing(102, 4, true), Some(Start::Seconds(4.0))),
            (listing(104, 3, false), Some(Start::Usual)),
            (listing(900, 3, true), Some(Start::Usual)),
            (listing(0, 0, false), None),
            (listing(0, 1, false), Some(Start::Usual)),
            (listing(0, 3, true), Some(Start::Usual)),
            (listing(100, 1, false), Some(Start::Usual)),
        ] {
            assert_eq!(now.start_after(&had), start, "{now:?}");
        }
    }
}
