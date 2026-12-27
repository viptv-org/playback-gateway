//! What an HLS channel lists once it is closed. A closed playlist can be read
//! again from its first part, so only a part it did not list before shows that
//! the channel goes on.
use super::*;

const LOOK_LIMIT: Duration = Duration::from_secs(5);
/// Lands inside a part instead of on the edge to the one before it.
const PART_MARGIN_SECONDS: f64 = 0.1;
/// A read that stops this close to the end of a part has read all of it.
const PART_SLACK_SECONDS: f64 = 0.5;
/// Listed lengths are rounded: this much of them may be missing at the end.
const LISTED_LENGTH_SLACK: f64 = 0.02;
/// How far a closed playlist is read ahead of its own pace. Read as fast as it
/// comes, it would leave the replay before an output has got to it.
const READ_AHEAD_SECONDS: &str = "10";

/// Where a channel is read from.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Start {
    /// Near the live edge.
    Usual,
    /// At this part of an open playlist.
    Part(usize),
    /// After these seconds of a closed playlist, at its own pace.
    Closed { listing: Listing, from: f64 },
}
impl Start {
    pub(super) fn args(&self, cmd: &mut Command) {
        match self {
            Self::Usual => {}
            Self::Part(index) => {
                cmd.arg("-live_start_index").arg(index.to_string());
            }
            Self::Closed { from, .. } => {
                cmd.args(["-readrate", "1", "-readrate_initial_burst"])
                    .arg(READ_AHEAD_SECONDS);
                if *from > 0.0 {
                    let inside = from + PART_MARGIN_SECONDS;
                    cmd.arg("-ss").arg(format!("{inside:.3}"));
                }
            }
        }
    }
    /// The playlist, if this reads a closed one.
    pub(super) fn listing(&self) -> Option<&Listing> {
        match self {
            Self::Closed { listing, .. } => Some(listing),
            _ => None,
        }
    }
    /// Where a closed playlist goes on whose reader stopped after `read` seconds,
    /// or `None` at its end. FFmpeg skips every part it cannot get, so it also
    /// stops without an error when the source was gone for a while.
    pub(super) fn after(&self, read: f64, without_error: bool) -> Option<Self> {
        let Self::Closed { listing, from } = self else {
            return None;
        };
        let reached = from + read;
        let longest = listing.seconds.iter().copied().fold(0.0, f64::max);
        let whole: f64 = listing.seconds.iter().sum();
        let rounding = (longest - PART_SLACK_SECONDS).max(whole * LISTED_LENGTH_SLACK);
        if without_error && read > 0.0 && whole - reached < rounding {
            return None;
        }
        Some(Self::Closed {
            from: listing.part_at(reached)?,
            listing: listing.clone(),
        })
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
    /// After how many seconds the part begins that a read to `reached` left off.
    fn part_at(&self, reached: f64) -> Option<f64> {
        let mut begins = 0.0;
        for seconds in &self.seconds {
            let ends = begins + seconds;
            if ends > reached + PART_SLACK_SECONDS {
                return Some(begins);
            }
            begins = ends;
        }
        None
    }
    fn start(&self) -> Start {
        if self.closed {
            Start::Closed {
                listing: self.clone(),
                from: 0.0,
            }
        } else {
            Start::Usual
        }
    }
    /// The first part that `had` did not list, if there is one.
    fn start_after(&self, had: &Self) -> Option<Start> {
        if self.seconds.is_empty() {
            return None;
        }
        // An encoder that starts again counts its parts from the beginning.
        let counts_again = self.first < had.first || self.next() < had.next();
        if counts_again || self.first >= had.next() {
            return Some(self.start());
        }
        let known = (had.next() - self.first) as usize;
        if known >= self.seconds.len() {
            return None;
        }
        Some(if self.closed {
            Start::Closed {
                listing: self.clone(),
                from: self.seconds[..known].iter().sum(),
            }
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

/// How a channel is read first.
pub(super) async fn first(source: &str, headers: &str) -> Start {
    match timeout(LOOK_LIMIT, read(source, headers)).await {
        Ok(Ok(listing)) if !listing.seconds.is_empty() => listing.start(),
        _ => Start::Usual,
    }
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
    fn a_closed_playlist_goes_on_at_the_part_that_a_read_left_off() {
        let start = |from| Start::Closed {
            listing: listing(100, 10, true),
            from,
        };
        for (from, read, without_error, goes_on) in [
            (0.0, 0.0, true, Some(0.0)),
            (0.0, 5.9, true, Some(6.0)),
            (0.0, 7.0, false, Some(6.0)),
            (6.0, 4.0, false, Some(10.0)),
            (0.0, 18.0, true, Some(18.0)),
            (0.0, 18.7, true, None),
            (0.0, 18.7, false, Some(18.0)),
            (18.0, 0.0, true, Some(18.0)),
            (6.0, 13.9, true, None),
            (6.0, 13.9, false, None),
        ] {
            assert_eq!(
                start(from).after(read, without_error),
                goes_on.map(start),
                "{from} {read} {without_error}"
            );
        }
        assert_eq!(Start::Usual.after(4.0, false), None);
    }

    #[test]
    fn only_parts_that_were_not_listed_before_are_new() {
        let had = listing(100, 4, true);
        let closed = |first, parts, from| Start::Closed {
            listing: listing(first, parts, true),
            from,
        };
        for (now, start) in [
            (listing(100, 4, true), None),
            (listing(102, 2, true), None),
            (listing(100, 4, false), None),
            (listing(100, 5, false), Some(Start::Part(4))),
            (listing(102, 4, false), Some(Start::Part(2))),
            (listing(102, 4, true), Some(closed(102, 4, 4.0))),
            (listing(104, 3, false), Some(Start::Usual)),
            (listing(900, 3, true), Some(closed(900, 3, 0.0))),
            (listing(0, 0, false), None),
            (listing(0, 1, false), Some(Start::Usual)),
            (listing(0, 3, true), Some(closed(0, 3, 0.0))),
            (listing(100, 1, false), Some(Start::Usual)),
        ] {
            assert_eq!(now.start_after(&had), start, "{now:?}");
        }
    }
}
