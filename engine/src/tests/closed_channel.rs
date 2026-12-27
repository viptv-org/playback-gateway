use super::*;
use axum::{
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Router,
};

const WRITES_THREE_PARTS: &str = r#"#!/bin/sh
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

struct Watched {
    /// How the encoder was called, one line for each time it ran.
    runs: Vec<String>,
    /// When the gateway itself read the channel's playlist.
    looks: Vec<Instant>,
    running: bool,
}

/// An ingest whose encoder writes three parts a run, until it stops or `runs`
/// runs have begun. `lists` answers each look at the channel by its number.
async fn watch(
    encoder_ends: &str,
    runs: usize,
    limit: Duration,
    lists: impl Fn(usize) -> String + Clone + Send + Sync + 'static,
) -> Watched {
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
        "format": {"format_name": "hls"}
    });
    let (probe, ffmpeg) = (root.path().join("probe"), root.path().join("encoder"));
    crate::scripts::install_script(&probe, format!("#!/bin/sh\nprintf '%s' '{facts}'\n"));
    crate::scripts::install_script(&ffmpeg, format!("{WRITES_THREE_PARTS}{encoder_ends}\n"));
    let manager = PlaybackManager::new(Config {
        ffmpeg,
        ffprobe: probe,
        root: root.path().join("media"),
        max_sessions: 1,
        ttl: Duration::from_secs(60),
    });
    let ingest = manager
        .shared_ingest(
            "scope",
            &url,
            "",
            Arc::new(serde_json::from_value(facts).unwrap()),
        )
        .await
        .unwrap();
    let begun = || {
        std::fs::read_to_string(root.path().join("encoder.args"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let _ = timeout(limit, async {
        while ingest.running() && begun().len() < runs {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let watched = Watched {
        runs: begun(),
        looks: looks.lock().unwrap().clone(),
        running: ingest.running(),
    };
    assert!(manager.upstream_connections() <= 1);
    drop(ingest);
    manager.shutdown().await;
    assert_eq!(manager.upstream_connections(), 0);
    server.abort();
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
