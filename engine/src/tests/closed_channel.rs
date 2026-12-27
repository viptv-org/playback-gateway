use super::*;
use axum::{
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Router,
};

const WRITES_THREE_PARTS: &str = r#"
printf '%s\n' "$*" >> "$0.args"
for last do :; done
dir=${last%/*}
n=$(cat "$0.next" 2>/dev/null || echo 0)
printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:%s\n' "$n" > "$last.tmp"
for i in 1 2 3; do
    name=$(printf 'segment-%09d.ts' "$n")
    printf fixture > "$dir/$name"
    printf '#EXTINF:0.2,\n%s\n' "$name" >> "$last.tmp"
    n=$((n+1))
done
printf '%s' "$n" > "$0.next"
mv "$last.tmp" "$last"
"#;

fn listing(first: usize, parts: usize, closed: bool) -> String {
    let mut text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
    for number in first..first + parts {
        text += &format!("#EXTINF:2,\npart{number}.ts\n");
    }
    if closed {
        text += "#EXT-X-ENDLIST\n";
    }
    text
}

fn writes(then: &str) -> String {
    format!("{WRITES_THREE_PARTS}{then}\n")
}

/// What a probe says of an HLS channel. Only a closed playlist and an open one
/// that keeps every part have a length.
fn hls(length: Option<f64>) -> serde_json::Value {
    serde_json::json!({"format_name": "hls", "duration": length})
}

/// A manager with a scripted encoder, and a channel for it. `lists` answers each
/// look at the channel by its number.
struct Channel {
    root: tempfile::TempDir,
    manager: Arc<PlaybackManager>,
    url: String,
    facts: serde_json::Value,
    looks: Arc<std::sync::Mutex<Vec<Instant>>>,
    server: tokio::task::JoinHandle<()>,
}
impl Channel {
    async fn new(
        format: serde_json::Value,
        encoder: &str,
        lists: impl Fn(usize) -> String + Clone + Send + Sync + 'static,
    ) -> Self {
        let looks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = looks.clone();
        let app = Router::new()
            .route(
                "/channel.m3u8",
                get(|| async {
                    "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlow/list.m3u8\n\
                     #EXT-X-STREAM-INF:BANDWIDTH=2\nhigh/list.m3u8\n"
                }),
            )
            .route(
                "/low/list.m3u8",
                get(move || {
                    let mut seen = seen.lock().unwrap();
                    seen.push(Instant::now());
                    let text = lists(seen.len());
                    async move { text }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/channel.m3u8", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let facts = serde_json::json!({
            "streams": [
                {"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360},
                {"index":1,"codec_type":"audio","codec_name":"aac","channels":2}
            ],
            "format": format
        });
        let (probe, ffmpeg) = (root.path().join("probe"), root.path().join("encoder"));
        crate::scripts::install_script(&probe, format!("#!/bin/sh\nprintf '%s' '{facts}'\n"));
        crate::scripts::install_script(&ffmpeg, format!("#!/bin/sh\n{encoder}"));
        let manager = PlaybackManager::new(Config {
            ffmpeg,
            ffprobe: probe,
            root: root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        });
        Self {
            root,
            manager,
            url,
            facts,
            looks,
            server,
        }
    }
    /// How the encoder was called, one line for each time it ran.
    fn runs(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.path().join("encoder.args"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
    async fn close(self) {
        self.manager.shutdown().await;
        assert_eq!(self.manager.upstream_connections(), 0);
        self.server.abort();
    }
}

struct Watched {
    runs: Vec<String>,
    /// When the gateway itself read the channel's playlist.
    looks: Vec<Instant>,
    running: bool,
}

/// An ingest whose encoder writes three parts a run, until it stops or `runs`
/// runs have begun.
async fn watch(
    format: serde_json::Value,
    encoder: &str,
    runs: usize,
    limit: Duration,
    lists: impl Fn(usize) -> String + Clone + Send + Sync + 'static,
) -> Watched {
    let channel = Channel::new(format, encoder, lists).await;
    let probe = Arc::new(serde_json::from_value(channel.facts.clone()).unwrap());
    let ingest = channel
        .manager
        .shared_ingest("scope", &channel.url, "", probe)
        .await
        .unwrap();
    let _ = timeout(limit, async {
        while ingest.running() && channel.runs().len() < runs {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let watched = Watched {
        runs: channel.runs(),
        looks: channel.looks.lock().unwrap().clone(),
        running: ingest.running(),
    };
    assert!(channel.manager.upstream_connections() <= 1);
    drop(ingest);
    channel.close().await;
    watched
}

#[cfg(unix)]
#[tokio::test]
async fn a_channel_that_stays_closed_is_given_up_without_reading_it_again() {
    let ended = Instant::now();
    let limit = Duration::from_secs(25);
    let encoder = writes("sleep 1");
    let watched = watch(hls(None), &encoder, 9, limit, |_| listing(100, 4, true)).await;
    assert_eq!(watched.runs.len(), 1, "{:?}", watched.runs);
    assert!(!watched.running);
    assert_eq!(watched.looks.len(), 5);
    let mut before = ended + Duration::from_secs(1);
    for (look, wait) in watched.looks.into_iter().zip([500, 1000, 2000, 4000, 4000]) {
        assert!(look - before >= Duration::from_millis(wait), "{wait}");
        before = look;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_channel_that_goes_on_is_read_from_its_first_new_part() {
    let limit = Duration::from_secs(15);
    let encoder = writes("sleep 1");
    let after = |goes_on: String| {
        watch(hls(None), &encoder, 2, limit, move |look| match look {
            1 | 2 => listing(100, 4, true),
            _ => goes_on.clone(),
        })
    };
    let (opens, closes, counts_again) = tokio::join!(
        after(listing(102, 5, false)),
        after(listing(102, 5, true)),
        after(listing(0, 2, false)),
    );
    for (watched, start) in [
        (&opens, Some("-live_start_index 2 -i ")),
        (&closes, Some("-ss 4.100 -i ")),
        (&counts_again, None),
    ] {
        assert!(watched.running);
        assert_eq!(watched.runs.len(), 2, "{:?}", watched.runs);
        assert_eq!(watched.looks.len(), 3);
        let run = &watched.runs[1];
        assert!(run.contains("-output_ts_offset 0.700000"), "{run}");
        match start {
            Some(start) => assert!(run.contains(start), "{run}"),
            None => assert!(
                !run.contains("-live_start_index") && !run.contains("-ss "),
                "{run}"
            ),
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn an_open_channel_that_stops_moving_is_read_again_as_it_is() {
    let limit = Duration::from_secs(15);
    let encoder = writes("exec sleep 30");
    let watched = watch(hls(None), &encoder, 2, limit, |_| listing(100, 4, false)).await;
    assert!(watched.running);
    assert_eq!(watched.runs.len(), 2, "{:?}", watched.runs);
    assert!(!watched.runs[1].contains("-live_start_index"));
    assert_eq!(watched.looks.len(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn a_recording_is_read_at_its_own_pace_and_goes_on_where_its_source_broke_off() {
    const PACE: &str = "-dts_delta_threshold 3 -readrate 1 -readrate_initial_burst 6";
    let reads = |then: &str| writes(then).replace("EXTINF:0.2", "EXTINF:1.4");
    let (skips, fails, hangs) = (
        reads("sleep 1"),
        reads("sleep 1; exit 1"),
        reads("exec sleep 30"),
    );
    let recording = |encoder, runs| {
        let limit = Duration::from_secs(30);
        watch(hls(Some(8.0)), encoder, runs, limit, |_| {
            listing(0, 4, true)
        })
    };
    let (skips, fails, hangs) = tokio::join!(
        recording(&skips, 3),
        recording(&fails, 2),
        recording(&hangs, 2)
    );
    assert!(!skips.running && fails.running && hangs.running);
    for watched in [&skips, &fails, &hangs] {
        let runs = &watched.runs;
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert!(runs[0].contains(&format!("{PACE} -i ")), "{}", runs[0]);
        assert!(
            runs[1].contains(&format!("{PACE} -ss 4.100 -i ")),
            "{}",
            runs[1]
        );
        assert!(
            runs[1].contains("-output_ts_offset 4.300000"),
            "{}",
            runs[1]
        );
    }
    assert_eq!(fails.looks.len(), 1);
    assert_eq!(skips.looks.len(), 6);
}

#[cfg(unix)]
#[tokio::test]
async fn a_recording_goes_past_parts_that_are_gone_and_ends() {
    let skips = |parts: &str| {
        format!(
            "for n in {parts}; do echo \"[in#0/hls @ 0x5] Segment $n of playlist 0 \
             failed too many times, skipping\" >&2; done"
        )
    };
    let in_the_middle =
        writes(&format!("{}; sleep 1", skips("1"))).replace("EXTINF:0.2", "EXTINF:2");
    let at_the_end = format!(
        "case \"$*\" in *-ss*) got= ;; *) got=fixture ;; esac\n{}",
        writes(&format!("{}; [ -z \"$got\" ] || sleep 1", skips("2 3")))
            .replace("EXTINF:0.2", "EXTINF:1.4")
            .replace("printf fixture", "printf \"$got\"")
    );
    let recording = |encoder, runs| {
        let limit = Duration::from_secs(30);
        watch(hls(Some(8.0)), encoder, runs, limit, |_| {
            listing(0, 4, true)
        })
    };
    let (in_the_middle, at_the_end) =
        tokio::join!(recording(&in_the_middle, 2), recording(&at_the_end, 9));
    assert!(!in_the_middle.running && !at_the_end.running);
    assert_eq!(in_the_middle.runs.len(), 1, "{:?}", in_the_middle.runs);
    assert_eq!(at_the_end.runs.len(), 6, "{:?}", at_the_end.runs);
    for run in &at_the_end.runs[1..] {
        assert!(run.contains("-ss 4.100 -i "), "{run}");
        assert!(run.contains("-output_ts_offset 4.300000"), "{run}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_recording_that_always_breaks_off_in_the_same_part_ends() {
    let limit = Duration::from_secs(30);
    let encoder = writes("exit 1");
    let watched = watch(hls(Some(8.0)), &encoder, 9, limit, |_| listing(0, 4, true)).await;
    assert!(!watched.running);
    assert_eq!(watched.runs.len(), 6, "{:?}", watched.runs);
    assert!(watched.runs.iter().all(|run| !run.contains("-ss ")));
}

#[cfg(unix)]
#[tokio::test]
async fn an_open_channel_with_a_length_is_not_a_recording() {
    let encoder = writes("exec sleep 30");
    let watched = watch(hls(Some(8.0)), &encoder, 1, Duration::from_secs(5), |_| {
        listing(0, 4, false)
    })
    .await;
    assert!(!watched.runs[0].contains("-readrate"), "{:?}", watched.runs);
}

async fn start(channel: &Channel, file: &str) -> Result<PlaybackResponse, String> {
    channel
        .manager
        .prepare_shared_with_selection(
            channel.url.replace("channel.m3u8", file),
            HashMap::new(),
            0.0,
            None,
            false,
            true,
            TrackSelection::default(),
            "scope".into(),
        )
        .await
        .unwrap()
        .start()
        .await
}

#[cfg(unix)]
#[tokio::test]
async fn an_output_begins_with_the_first_part_of_a_recording() {
    const SAID: &str = "Input #0, hls, from 'x':\n  Duration: 00:00:08.00, start: 0.0";
    let writes = writes("exec sleep 30").replace("EXTINF:0.2", "EXTINF:1.4");
    let encoder = format!("echo \"{SAID}\" >&2\n{writes}");
    for (closed, begins) in [(true, "0"), (false, "-2")] {
        let lists = move |_| listing(0, 4, closed);
        let channel = Channel::new(hls(Some(8.0)), &encoder, lists).await;
        start(&channel, "channel.m3u8").await.unwrap();
        let runs = channel.runs();
        let begins = format!("-live_start_index {begins} -i ");
        assert!(runs.last().unwrap().contains(&begins), "{runs:?}");
        channel.close().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn an_output_slower_than_the_end_of_its_channel_still_starts_and_plays_the_rest() {
    let ingest = writes("sleep 1; exit 0");
    let encoder = format!(
        r##"case "$*" in *http://*) {ingest} ;; esac
for argument do [ "$before" = -i ] && replay=$argument; before=$argument; done
sleep 4
for n in 0 1 2; do
    sleep 3.5
    [ -e "$replay" ] || exit 1
    printf fixture > "${{before%/*}}/segment-00000000$n.ts"
    parts="$parts#EXTINF:1.4,
segment-00000000$n.ts
"
    printf "#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:0
$parts" > "$before.tmp"
    mv "$before.tmp" "$before"
done
exec sleep 30
"##
    );
    let channel = Channel::new(hls(None), &encoder, |_| listing(100, 4, true)).await;
    let output = start(&channel, "channel.m3u8").await.unwrap();
    let ready = Instant::now();
    assert!(!channel.manager.input_running(&output.id).await);
    while channel.manager.heartbeat(&output.id).await {
        assert!(ready.elapsed() < Duration::from_secs(10));
        sleep(Duration::from_millis(100)).await;
    }
    let media = channel.root.path().join("media");
    let written = std::fs::read_dir(media)
        .unwrap()
        .filter_map(|output| {
            let last = output.unwrap().path().join("segment-000000002.ts");
            last.metadata().ok()?.modified().ok()?.elapsed().ok()
        })
        .min();
    let read_out = Duration::from_millis(4900)..Duration::from_secs(8);
    assert!(read_out.contains(&written.unwrap()), "{written:?}");
    channel.close().await;
}

/// How a viewer's start fails, and after how long.
async fn failed_start(format: &str, file: &str, encoder: &str) -> (String, Duration) {
    let format = serde_json::json!({ "format_name": format });
    let channel = Channel::new(format, encoder, |_| listing(100, 4, true)).await;
    let began = Instant::now();
    let started = start(&channel, file).await;
    let took = began.elapsed();
    let runs = channel.runs();
    let outputs = runs.iter().filter(|run| !run.contains("http://")).count();
    assert_eq!(outputs, 1, "{runs:?}");
    channel.close().await;
    (started.err().expect("nothing to play"), took)
}

#[cfg(unix)]
#[tokio::test]
async fn a_start_on_a_channel_that_has_ended_fails_as_an_unreadable_source() {
    const UNREADABLE: &str = "Could not inspect source video safely; try another stream";
    const OUTPUT_ENDS_WITH_ITS_REPLAY: &str = r#"
case "$*" in *http://*) sleep 1; exit 0 ;; esac
for argument do [ "$before" = -i ] && replay=$argument; before=$argument; done
while [ -e "$replay" ]; do sleep 0.1; done"#;
    let playlist = writes(OUTPUT_ENDS_WITH_ITS_REPLAY);
    let stream = format!("case \"$*\" in *-output_ts_offset*) exit 1 ;; esac\n{playlist}");
    let (closed, refused) = tokio::join!(
        failed_start("hls", "channel.m3u8", &playlist),
        failed_start("mpegts", "channel.ts", &stream),
    );
    assert_eq!(closed.0, UNREADABLE);
    assert!(closed.1 < Duration::from_secs(15), "{:?}", closed.1);
    assert_eq!(refused.0, UNREADABLE);
    assert!(refused.1 > Duration::from_secs(10), "{:?}", refused.1);
}

/// A manager with the real FFmpeg, and ten parts of two seconds next to its media.
async fn real_parts(root: &std::path::Path) -> Arc<PlaybackManager> {
    let ffmpeg = PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").unwrap());
    let ffprobe = PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").unwrap());
    let made = Command::new(&ffmpeg)
        .args(["-v", "error", "-nostdin", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=320x180:rate=25:duration=20")
        .args(["-f", "lavfi", "-i", "sine=duration=20", "-c:v", "libx264"])
        .args(["-preset", "ultrafast", "-g", "25", "-pix_fmt", "yuv420p"])
        .args(["-c:a", "aac", "-ac", "2", "-f", "hls", "-hls_time", "2"])
        .args(["-hls_list_size", "0", "-hls_segment_filename"])
        .arg(root.join("part%d.ts"))
        .arg(root.join("whole.m3u8"))
        .status()
        .await
        .unwrap();
    assert!(made.success());
    PlaybackManager::new(Config {
        ffmpeg,
        ffprobe,
        root: root.join("media"),
        max_sessions: 1,
        ttl: Duration::from_secs(60),
    })
}

/// How many seconds the replay of a recording has at its end. It is ten parts
/// long, `gone` ones are missing, and between these seconds it has no source.
async fn seconds_of_a_real_recording(gone: std::ops::Range<usize>, down: [f64; 2]) -> f64 {
    let root = tempfile::tempdir().unwrap();
    let manager = real_parts(root.path()).await;
    let (parts, began) = (root.path().to_owned(), Instant::now());
    let app = Router::new().route(
        "/:file",
        get(move |Path(file): Path<String>| {
            let at = began.elapsed().as_secs_f64();
            let answer: Response = if down[0] <= at && at < down[1] {
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            } else if file == "recording.m3u8" {
                listing(0, 10, true).into_response()
            } else if gone.clone().any(|part| file == format!("part{part}.ts")) {
                StatusCode::NOT_FOUND.into_response()
            } else {
                std::fs::read(parts.join(&file)).unwrap().into_response()
            };
            async move { answer }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/recording.m3u8", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let probe: Arc<Probe> = Arc::new(
        serde_json::from_value(serde_json::json!({
            "streams": [
                {"index":0,"codec_type":"video","codec_name":"h264","width":320,"height":180},
                {"index":1,"codec_type":"audio","codec_name":"aac","channels":2}
            ],
            "format": hls(Some(20.0))
        }))
        .unwrap(),
    );
    let viewer = || manager.shared_ingest("scope", &url, "", probe.clone());
    let ingest = viewer().await.unwrap();
    for at in [1, 3] {
        sleep(Duration::from_secs(at).saturating_sub(began.elapsed())).await;
        assert!(Arc::ptr_eq(&ingest, &viewer().await.unwrap()), "{at}");
    }
    timeout(Duration::from_secs(60), async {
        while ingest.running() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the recording ends");
    let (mut seconds, mut length) = (0.0, 0.0);
    for line in std::fs::read_to_string(&ingest.playlist).unwrap().lines() {
        if let Some(listed) = line.strip_prefix("#EXTINF:") {
            length = listed.trim_end_matches(',').parse::<f64>().unwrap();
        } else if !line.starts_with('#') {
            // A read that got nothing leaves an empty part.
            let part = std::fs::metadata(ingest.playlist.with_file_name(line)).unwrap();
            seconds += if part.len() > 0 { length } else { 0.0 };
        }
    }
    drop(ingest);
    manager.shutdown().await;
    server.abort();
    seconds
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires real FFmpeg/libx264 and ffprobe binaries"]
async fn a_real_recording_is_read_once_to_its_end_whatever_its_source_loses() {
    const NEVER: [f64; 2] = [0.0; 2];
    let (whole, down, in_the_middle, at_the_end) = tokio::join!(
        seconds_of_a_real_recording(0..0, NEVER),
        // Longer than FFmpeg tries again before it skips every part that is left.
        seconds_of_a_real_recording(0..0, [4.0, 10.0]),
        seconds_of_a_real_recording(4..7, NEVER),
        seconds_of_a_real_recording(7..10, NEVER),
    );
    for (seconds, expected) in [
        (whole, 20.0),
        (down, 20.0),
        (in_the_middle, 14.0),
        (at_the_end, 14.0),
    ] {
        assert!((seconds - expected).abs() < 0.3, "{seconds} of {expected}");
    }
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires real FFmpeg/libx264 and ffprobe binaries"]
async fn a_real_channel_that_closes_and_opens_again_shows_every_part_once() {
    let root = tempfile::tempdir().unwrap();
    let manager = real_parts(root.path()).await;
    // Closed from 6 s to 11 s, and for good from 17 s on.
    let began = Arc::new(std::sync::OnceLock::<Instant>::new());
    let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let (parts, asks) = (root.path().to_owned(), asked.clone());
    let app = Router::new().route(
        "/:file",
        get(move |Path(file): Path<String>| {
            let at = began.get_or_init(Instant::now).elapsed().as_secs_f64();
            let answer: Response = if file == "channel.m3u8" {
                let (have, closed) = match at {
                    at if at < 6.0 => (3 + (at / 2.0) as usize, false),
                    at if at < 11.0 => (6, true),
                    at if at < 17.0 => (7 + ((at - 11.0) / 2.0) as usize, false),
                    _ => (10, true),
                };
                let first = have.saturating_sub(4);
                listing(first, have - first, closed).into_response()
            } else if let Ok(part) = std::fs::read(parts.join(&file)) {
                asks.lock().unwrap().push(file);
                part.into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            };
            async move { answer }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/channel.m3u8", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let output = manager
        .prepare_shared_with_selection(
            url,
            HashMap::new(),
            0.0,
            None,
            false,
            true,
            TrackSelection::default(),
            "scope".into(),
        )
        .await
        .unwrap()
        .start()
        .await
        .unwrap();
    timeout(Duration::from_secs(60), async {
        while manager.input_running(&output.id).await {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the channel is given up");
    let every_part: Vec<_> = (0..10).map(|number| format!("part{number}.ts")).collect();
    assert_eq!(*asked.lock().unwrap(), every_part);
    manager.shutdown().await;
    server.abort();
}
