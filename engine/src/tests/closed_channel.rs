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
        format: &str,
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
            "format": {"format_name": format}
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
    encoder_ends: &str,
    runs: usize,
    limit: Duration,
    lists: impl Fn(usize) -> String + Clone + Send + Sync + 'static,
) -> Watched {
    let channel = Channel::new("hls", &writes(encoder_ends), lists).await;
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
    let watched = watch("sleep 1", 9, limit, |_| listing(100, 4, true)).await;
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
    let after = |goes_on: String| {
        watch("sleep 1", 2, limit, move |look| match look {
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
    let watched = watch("exec sleep 30", 2, limit, |_| listing(100, 4, false)).await;
    assert!(watched.running);
    assert_eq!(watched.runs.len(), 2, "{:?}", watched.runs);
    assert!(!watched.runs[1].contains("-live_start_index"));
    assert_eq!(watched.looks.len(), 0);
}

/// How a viewer's start fails, and after how long.
async fn failed_start(format: &str, file: &str, encoder: &str) -> (String, Duration) {
    let channel = Channel::new(format, encoder, |_| listing(100, 4, true)).await;
    let began = Instant::now();
    let started = channel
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
        .await;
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
    assert!(closed.1 < Duration::from_secs(10), "{:?}", closed.1);
    assert_eq!(refused.0, UNREADABLE);
    assert!(refused.1 > Duration::from_secs(10), "{:?}", refused.1);
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires real FFmpeg/libx264 and ffprobe binaries"]
async fn a_real_channel_that_closes_and_opens_again_shows_every_part_once() {
    let ffmpeg = PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").unwrap());
    let ffprobe = PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").unwrap());
    let root = tempfile::tempdir().unwrap();
    let made = Command::new(&ffmpeg)
        .args(["-v", "error", "-nostdin", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=320x180:rate=25:duration=20")
        .args(["-f", "lavfi", "-i", "sine=duration=20", "-c:v", "libx264"])
        .args(["-preset", "ultrafast", "-g", "25", "-pix_fmt", "yuv420p"])
        .args(["-c:a", "aac", "-ac", "2", "-f", "hls", "-hls_time", "2"])
        .args(["-hls_list_size", "0", "-hls_segment_filename"])
        .arg(root.path().join("part%d.ts"))
        .arg(root.path().join("whole.m3u8"))
        .status()
        .await
        .unwrap();
    assert!(made.success());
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
    let manager = PlaybackManager::new(Config {
        ffmpeg,
        ffprobe,
        root: root.path().join("media"),
        max_sessions: 1,
        ttl: Duration::from_secs(60),
    });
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
