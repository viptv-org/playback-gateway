use super::recovery::{film_server, Film, FilmServer};
use super::*;

const FACTS: &str = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360,"pix_fmt":"yuv420p","profile":"High","level":31,"avg_frame_rate":"30/1","r_frame_rate":"30/1","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"format_name":"matroska,webm""#;

const SOUND_FACTS: &str = r#"{"streams":[{"index":0,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"format_name":"matroska,webm""#;

struct Job {
    root: tempfile::TempDir,
    manager: Arc<PlaybackManager>,
    url: String,
    id: String,
    capability: String,
    server: Option<FilmServer>,
}
impl Job {
    /// An encoder that lists `segments` of two seconds each and then does `ending`.
    async fn scripted(duration: Option<u32>, segments: u32, ending: &str, reread: &str) -> Self {
        Self::scripted_from(FACTS, duration, segments, ending, reread).await
    }
    async fn scripted_from(facts: &str, duration: Option<u32>, segments: u32, ending: &str, reread: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let (encoder, probe) = (root.path().join("encoder"), root.path().join("probe"));
        let duration = duration.map_or(String::new(), |seconds| format!(r#","duration":"{seconds}""#));
        crate::scripts::install_script(
            &probe,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n*packet=pts_time,dts_time:format=size*)\nprintf '%s\\n' \"$*\" >> \"$0.reread\"\n{reread}\n;;\n*) printf '%s' '{facts}{duration}}}}}' ;;\nesac\n"
            ),
        );
        crate::scripts::install_script(
            &encoder,
            format!(
                r#"#!/bin/sh
for last do :; done
case "$last" in *.m3u8) ;; *) exit 1 ;; esac
dir=${{last%/*}}
printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n' > "$last.tmp"
n=0
while test $n -lt {segments}; do
    name=$(printf 'segment-%09d.ts' $n)
    printf fixture > "$dir/$name"
    printf '#EXTINF:2.000,\n%s\n' "$name" >> "$last.tmp"
    n=$((n + 1))
done
{ending}
"#
            ),
        );
        Self::start(root, encoder, probe, "https://fixture.invalid/film.mkv".into()).await
    }
    async fn start(
        root: tempfile::TempDir,
        ffmpeg: PathBuf,
        ffprobe: PathBuf,
        url: String,
    ) -> Self {
        let manager = PlaybackManager::new(Config {
            ffmpeg,
            ffprobe,
            root: root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        });
        let response = manager
            .start_with_permit(url.clone(), HashMap::new(), 0.0, None, false, false, None)
            .await
            .unwrap();
        Self {
            root,
            manager,
            url,
            id: response.id.clone(),
            capability: response.url.split('/').nth(3).unwrap().to_owned(),
            server: None,
        }
    }
    /// Opens the film again at `position`; the length told to the viewer.
    async fn reopen(&mut self, position: f64) -> Result<f64, String> {
        self.manager.stop(&self.id).await;
        let response = self
            .manager
            .start_with_permit(self.url.clone(), HashMap::new(), position, None, false, false, None)
            .await?;
        self.id = response.id.clone();
        self.capability = response.url.split('/').nth(3).unwrap().to_owned();
        Ok(response.duration)
    }
    async fn playlist(&self) -> String {
        let response = self
            .manager
            .serve(&self.id, &self.capability, "index.m3u8")
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }
    async fn fetch_last(&self) -> bool {
        let playlist = self.playlist().await;
        let last = playlist
            .lines()
            .rfind(|line| hls::segment_number(line).is_some())
            .unwrap();
        self.manager
            .serve(&self.id, &self.capability, last)
            .await
            .is_ok()
    }
    /// Reads on like a player until the engine knows how the source ended.
    async fn ended(&self, limit: Duration) -> source_end::End {
        timeout(limit, async {
            loop {
                let playlist = self.playlist().await;
                let end = self
                    .manager
                    .sessions
                    .lock()
                    .await
                    .get(&self.id)
                    .and_then(|session| session.source_end.as_ref()?.verdict());
                if let Some(end) = end {
                    return end;
                }
                assert!(!closed(&playlist), "undecided: {playlist}");
                self.fetch_last().await;
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the end is decided")
    }
    fn rereads(&self) -> usize {
        std::fs::read_to_string(self.root.path().join("probe.reread"))
            .map_or(0, |asked| asked.lines().count())
    }
}

fn listed(playlist: &str) -> f64 {
    playlist
        .lines()
        .filter_map(|line| line.strip_prefix("#EXTINF:")?.split(',').next()?.parse::<f64>().ok())
        .sum()
}
fn closed(playlist: &str) -> bool {
    playlist.lines().any(|line| line == "#EXT-X-ENDLIST")
}

const FINISH: &str = "printf '#EXT-X-ENDLIST\\n' >> \"$last.tmp\"\nmv \"$last.tmp\" \"$last\"";

#[cfg(unix)]
#[tokio::test]
async fn a_job_that_stops_short_is_finished_only_when_nothing_follows() {
    use source_end::End::{Cut, Reached};
    for (name, reread, expected) in [
        ("the film goes on", "printf 'packet|pts_time=35.000000|dts_time=N/A\\nformat|size=1000\\n'", Cut),
        ("a transport stream goes on", "printf 'packet|pts_time=35.000000|dts_time=34.960000|\\nformat|size=1000\\n'", Cut),
        ("only decode times", "printf 'packet|pts_time=N/A|dts_time=35.000000\\nformat|size=1000\\n'", Cut),
        ("no times", "printf 'packet|pts_time=N/A|dts_time=N/A\\nformat|size=1000\\n'", Cut),
        ("nothing follows", "printf 'format|size=1000\\n'", Reached),
        ("only the known part follows", "printf 'packet|pts_time=9.900000\\nformat|size=1000\\n'", Reached),
        ("damaged pictures", "printf 'format|size=1000\\n'; echo '[h264 @ 0x55d0] error while decoding MB 1 2' >&2", Reached),
        ("no declared size", "printf 'format|size=N/A\\n'", Cut),
        ("refused", "echo '[https @ 0x55d0] HTTP error 403 Forbidden' >&2; exit 1", Cut),
        ("dropped again", "printf 'format|size=1000\\n'; echo '[https @ 0x55d0] Stream ends prematurely' >&2", Cut),
    ] {
        let job = Job::scripted(Some(60), 5, FINISH, reread).await;
        assert_eq!(job.ended(Duration::from_secs(10)).await, expected, "{name}");
        let playlist = job.playlist().await;
        assert_eq!(closed(&playlist), expected == Reached, "{name}: {playlist}");
        assert_eq!(listed(&playlist), 10.0, "{name}");
        assert_eq!(job.manager.source_cut(&job.id).await, expected == Cut, "{name}");
        assert_eq!(job.rereads(), 1, "{name}");
        job.manager.shutdown().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_source_with_sound_only_is_read_on_for_its_sound() {
    for (facts, stream) in [(FACTS, "-select_streams V:0 "), (SOUND_FACTS, "-select_streams a:0 ")] {
        let job = Job::scripted_from(facts, Some(60), 5, FINISH, "printf 'packet|pts_time=35.0\\nformat|size=1000\\n'").await;
        assert_eq!(job.ended(Duration::from_secs(10)).await, source_end::End::Cut, "{stream}");
        let asked = std::fs::read_to_string(job.root.path().join("probe.reread")).unwrap();
        assert!(asked.contains(stream), "{asked}");
        job.manager.shutdown().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_job_that_came_to_the_end_asks_the_source_nothing_more() {
    let whole = Job::scripted(Some(60), 27, FINISH, "exit 1").await;
    assert_eq!(whole.ended(Duration::from_secs(10)).await, source_end::End::Reached);
    assert!(closed(&whole.playlist().await));
    assert_eq!(whole.rereads(), 0);
    whole.manager.shutdown().await;

    let unlisted = Job::scripted(None, 5, FINISH, "exit 1").await;
    assert_eq!(unlisted.ended(Duration::from_secs(10)).await, source_end::End::Reached);
    assert_eq!(unlisted.rereads(), 0);
    unlisted.manager.shutdown().await;

    let past_its_length = Job::scripted(Some(4), 10, FINISH, "exit 1").await;
    assert_eq!(past_its_length.ended(Duration::from_secs(10)).await, source_end::End::Reached);
    assert_eq!(past_its_length.rereads(), 0);
    past_its_length.manager.shutdown().await;

    let trouble = format!("{FINISH}\necho '[https @ 0x55d0] Stream ends prematurely' >&2");
    for listed in [None, Some(4)] {
        let dropped = Job::scripted(listed, 10, &trouble, "printf 'packet|pts_time=30.0\\n'").await;
        assert_eq!(dropped.ended(Duration::from_secs(10)).await, source_end::End::Cut, "{listed:?}");
        assert_eq!(dropped.rereads(), 1);
        dropped.manager.shutdown().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_cut_job_plays_out_before_it_ends() {
    let job = Job::scripted(Some(60), 5, FINISH, "exit 1").await;
    let play_out = || async {
        let mut sessions = job.manager.sessions.lock().await;
        let session = sessions.get_mut(&job.id).unwrap();
        session.source_end.as_mut().unwrap().play_out();
    };
    let decided = timeout(Duration::from_secs(10), async {
        while !job.manager.source_cut(&job.id).await {
            sleep(Duration::from_millis(20)).await;
        }
    });
    decided.await.expect("the cut is found without a fetch");
    play_out().await;
    assert!(
        job.manager.heartbeat(&job.id).await,
        "the last part is not fetched yet"
    );
    assert!(job.fetch_last().await);
    assert!(
        job.manager.heartbeat(&job.id).await,
        "the player still has it to play"
    );
    play_out().await;
    assert!(!job.manager.heartbeat(&job.id).await);
    assert!(job.manager.source_cut(&job.id).await);
    job.manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_source_that_stops_answering_is_a_cut_and_what_was_made_stays() {
    let job = Job::scripted(Some(60), 5, "mv \"$last.tmp\" \"$last\"\nexec sleep 600", "exit 1").await;
    let dir = job.manager.sessions.lock().await[&job.id].dir.clone();
    let playlist = std::fs::File::options()
        .append(true)
        .open(dir.join("index.m3u8"))
        .unwrap();
    let age = |seconds| {
        playlist
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(seconds))
            .unwrap()
    };
    age(hls::ON_DEMAND_STALL_LIMIT.as_secs() - 10);
    sleep(Duration::from_millis(2500)).await;
    assert!(!job.manager.source_cut(&job.id).await, "still reconnecting");
    age(hls::ON_DEMAND_STALL_LIMIT.as_secs() + 10);
    assert_eq!(job.ended(Duration::from_secs(10)).await, source_end::End::Cut);
    assert!(job.fetch_last().await);
    assert!(!closed(&job.playlist().await));
    job.manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_start_past_the_listed_length_is_refused_only_when_nothing_is_there() {
    const UNREADABLE: &str = "Could not inspect source video safely; try another stream";
    for (name, reread, expected) in [
        ("the film goes on", "printf 'packet|pts_time=20.040000\\nformat|size=1000\\n'", Ok(0.0)),
        ("only what comes before", "printf 'packet|pts_time=19.960000\\nformat|size=1000\\n'", Err(MSG_PAST_THE_END)),
        ("nothing there", "printf 'format|size=1000\\n'", Err(MSG_PAST_THE_END)),
        ("refused", "echo '[https @ 0x55d0] HTTP error 403 Forbidden' >&2; exit 1", Err(UNREADABLE)),
        ("dropped", "printf 'format|size=1000\\n'; echo '[https @ 0x55d0] Stream ends prematurely' >&2", Err(UNREADABLE)),
    ] {
        for facts in [FACTS, SOUND_FACTS] {
            let mut job = Job::scripted_from(facts, Some(10), 5, FINISH, reread).await;
            assert_eq!(job.reopen(9.0).await, Ok(10.0), "{name}");
            assert_eq!(job.rereads(), 0, "{name}");
            assert_eq!(job.reopen(20.0).await, expected.map_err(str::to_owned), "{name}");
            assert_eq!(job.rereads(), 1, "{name}");
            job.manager.shutdown().await;
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_length_known_to_be_wrong_is_not_told_again() {
    let mut job = Job::scripted(Some(10), 5, FINISH, "printf 'packet|pts_time=30.0\\n'").await;
    assert_eq!(job.reopen(10.0).await, Ok(0.0));
    assert_eq!(job.reopen(25.0).await, Ok(0.0));
    assert_eq!(job.reopen(5.0).await, Ok(0.0));
    assert_eq!(job.rereads(), 1);
    job.manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_corrected_length_keeps_the_text_beside_sound() {
    let facts = SOUND_FACTS.replace(
        r#""channels":2}"#,
        r#""channels":2},{"index":1,"codec_type":"subtitle","codec_name":"subrip"}"#,
    );
    let mut job =
        Job::scripted_from(&facts, Some(10), 5, FINISH, "printf 'packet|pts_time=30.0\\n'").await;
    assert_eq!(job.reopen(25.0).await, Ok(0.0));
    let cached = job.manager.cached_probe_hit(&job.url, "", false, None).await.unwrap();
    assert_eq!((cached.duration(), cached.streams.len()), (None, 2));
    job.manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_playlist_that_lists_all_its_parts_is_believed() {
    let mut job = Job::scripted(Some(10), 5, FINISH, "printf 'packet|pts_time=30.0\\n'").await;
    let probe = job.root.path().join("probe");
    let facts = std::fs::read_to_string(&probe).unwrap();
    crate::scripts::install_script(&probe, facts.replace("matroska,webm", "hls"));
    job.url = "https://fixture.invalid/film.m3u8".into();
    assert_eq!(job.reopen(20.0).await, Err(MSG_PAST_THE_END.to_owned()));
    assert_eq!(job.rereads(), 0);
    job.manager.shutdown().await;
}

async fn real_job(film: Film) -> Job {
    let server = film_server(film).await;
    let ffmpeg = std::env::var("PLAYBACK_TEST_FFMPEG").unwrap().into();
    let ffprobe = std::env::var("PLAYBACK_TEST_FFPROBE").unwrap().into();
    let root = tempfile::tempdir().unwrap();
    let mut job = Job::start(root, ffmpeg, ffprobe, server.url.clone()).await;
    job.server = Some(server);
    job
}

#[tokio::test]
#[ignore = "requires configured real FFmpeg/ffprobe; local raw HTTP fault fixture only"]
async fn real_film_is_finished_only_when_its_source_was_read_to_the_end() {
    use source_end::End::{Cut, Reached};
    let ffmpeg = std::env::var("PLAYBACK_TEST_FFMPEG").unwrap();
    let root = tempfile::tempdir().unwrap();
    let film = recovery::matroska_film(root.path(), &ffmpeg, "60", true).await;
    let unlisted = recovery::matroska_film(root.path(), &ffmpeg, "60", false).await;
    let sound = recovery::matroska_sound(root.path(), &ffmpeg, "60").await;
    let half = film.len() / 2;
    let short_listed = recovery::listing(&film, 10.0);
    let mut damaged = film.to_vec();
    damaged[half..half + 20_000].fill(0);
    let refused = |film: &Arc<Vec<u8>>| Film {
        cut: Some(film.len() / 2),
        status: 403,
        away: Duration::MAX,
        ..Film::whole(film.clone())
    };
    let cases = [
        ("whole", Film::whole(film.clone()), Reached, 58.0..=61.0),
        ("refused half way", refused(&film), Cut, 25.0..=35.0),
        (
            "back after a gap",
            Film {
                away: Duration::from_secs(8),
                status: 502,
                ..refused(&film)
            },
            Reached,
            58.0..=61.0,
        ),
        (
            "no ranges, dropped",
            Film {
                ranges: false,
                ..refused(&film)
            },
            Cut,
            25.0..=35.0,
        ),
        ("damaged", Film::whole(Arc::new(damaged)), Reached, 50.0..=61.0),
        (
            "listed longer than it is",
            Film::whole(Arc::new(film[..half].to_vec())),
            Reached,
            25.0..=35.0,
        ),
        ("no length", Film::whole(unlisted.clone()), Reached, 58.0..=61.0),
        ("no length, refused half way", refused(&unlisted), Cut, 25.0..=35.0),
        ("listed shorter than it is", Film::whole(short_listed.clone()), Reached, 58.0..=61.0),
        ("listed shorter, refused half way", refused(&short_listed), Cut, 25.0..=35.0),
        ("sound only", Film::whole(sound.clone()), Reached, 58.0..=61.0),
        ("sound only, refused half way", refused(&sound), Cut, 20.0..=35.0),
    ];
    let checks = cases.into_iter().map(|(name, film, expected, seconds)| async move {
        let job = real_job(film).await;
        let end = job.ended(Duration::from_secs(60)).await;
        let playlist = job.playlist().await;
        job.manager.shutdown().await;
        let seen = listed(&playlist);
        let right = end == expected && closed(&playlist) == (expected == Reached) && seconds.contains(&seen);
        (!right).then(|| format!("{name}: {end:?}, {seen} s"))
    });
    let wrong: Vec<_> = futures::future::join_all(checks).await.into_iter().flatten().collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
#[ignore = "requires configured real FFmpeg/ffprobe; local raw HTTP fault fixture only"]
async fn real_film_opens_past_a_listed_length_that_is_too_short() {
    let ffmpeg = std::env::var("PLAYBACK_TEST_FFMPEG").unwrap();
    let root = tempfile::tempdir().unwrap();
    let film = recovery::matroska_film(root.path(), &ffmpeg, "60", true).await;
    let mut job = real_job(Film::whole(recovery::listing(&film, 10.0))).await;
    assert_eq!(job.reopen(5.0).await, Ok(10.0));
    assert_eq!(job.reopen(70.0).await, Err(MSG_PAST_THE_END.to_owned()));
    assert_eq!(job.reopen(40.0).await, Ok(0.0));
    assert_eq!(job.ended(Duration::from_secs(60)).await, source_end::End::Reached);
    let seconds = listed(&job.playlist().await);
    job.manager.shutdown().await;
    assert!((18.0..=22.0).contains(&seconds), "{seconds} s from 40 of 60");

    let sound = recovery::matroska_sound(root.path(), &ffmpeg, "60").await;
    let mut sound = real_job(Film::whole(recovery::listing(&sound, 10.0))).await;
    assert_eq!(sound.reopen(70.0).await, Err(MSG_PAST_THE_END.to_owned()));
    assert_eq!(sound.reopen(40.0).await, Ok(0.0));
    sound.manager.shutdown().await;

    let mut honest = real_job(Film::whole(film)).await;
    assert_eq!(honest.reopen(61.0).await, Err(MSG_PAST_THE_END.to_owned()));
    honest.manager.shutdown().await;
}
