//! Live copy against a redirecting origin that bursts its buffer, then runs in realtime.
use super::*;
use crate::credentials::{KeySpec, Quotas};
use axum::{body::Body, http::Response, routing::get, Router};

const SEGMENT_SECONDS: f64 = 2.0;
const BURST_SECONDS: f64 = 32.0;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires real FFmpeg/ffprobe; 40 s realtime live MPEG-TS origin"]
async fn real_live_ts_copy_survives_a_redirected_burst_for_thirty_seconds() {
    qualify("live.ts").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires real FFmpeg/ffprobe; 40 s realtime live HLS origin"]
async fn real_live_hls_copy_survives_a_redirected_burst_for_thirty_seconds() {
    qualify("live.m3u8").await;
}

fn available_segments(started: Instant, total: usize) -> usize {
    total.min(((BURST_SECONDS + started.elapsed().as_secs_f64()) / SEGMENT_SECONDS) as usize)
}

fn origin(segments: Arc<Vec<Vec<u8>>>) -> Router {
    let started = Instant::now();
    let redirect = |target: &'static str| {
        move || async move {
            Response::builder()
                .status(302)
                .header("Location", target)
                .body(Body::empty())
                .unwrap()
        }
    };
    let playlist = {
        let segments = segments.clone();
        move || {
            let segments = segments.clone();
            async move {
                let available = available_segments(started, segments.len());
                let first = available.saturating_sub((BURST_SECONDS / SEGMENT_SECONDS) as usize);
                let mut text = format!(
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{first}\n"
                );
                for index in first..available {
                    text.push_str(&format!("#EXTINF:{SEGMENT_SECONDS:.3},\n/segment/{index}.ts\n"));
                }
                Response::builder()
                    .header("Content-Type", "application/vnd.apple.mpegurl")
                    .body(Body::from(text))
                    .unwrap()
            }
        }
    };
    let segment = {
        let segments = segments.clone();
        move |axum::extract::Path(name): axum::extract::Path<String>| {
            let segments = segments.clone();
            async move {
                let index: usize = name.trim_end_matches(".ts").parse().unwrap();
                Response::builder()
                    .header("Content-Type", "video/mp2t")
                    .body(Body::from(segments[index].clone()))
                    .unwrap()
            }
        }
    };
    let stream = move || {
        let segments = segments.clone();
        async move {
            let opened = Instant::now();
            let body = futures::stream::unfold(0usize, move |index| {
                let segments = segments.clone();
                async move {
                    let chunk = segments.get(index)?.clone();
                    let due = Duration::from_secs_f64(
                        (index as f64 * SEGMENT_SECONDS - BURST_SECONDS).max(0.0),
                    );
                    tokio::time::sleep(due.saturating_sub(opened.elapsed())).await;
                    Some((Ok::<_, std::io::Error>(chunk), index + 1))
                }
            });
            Response::builder()
                .header("Content-Type", "video/mp2t")
                .body(Body::from_stream(body))
                .unwrap()
        }
    };
    Router::new()
        .route("/live.m3u8", get(redirect("/play/index.m3u8")))
        .route("/play/index.m3u8", get(playlist))
        .route("/segment/:name", get(segment))
        .route("/live.ts", get(redirect("/play/stream.ts")))
        .route("/play/stream.ts", get(stream))
}

async fn source_segments(ffmpeg: &str, dir: &std::path::Path) -> Vec<Vec<u8>> {
    let generated = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(ffmpeg)
            .kill_on_drop(true)
            .args([
                "-v",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=25",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "96",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-threads",
                "2",
                "-g",
                "50",
                "-keyint_min",
                "50",
                "-sc_threshold",
                "0",
                "-c:a",
                "aac",
                "-f",
                "segment",
                "-segment_time",
                "2",
                "-segment_format",
                "mpegts",
            ])
            .arg(dir.join("source-%03d.ts"))
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(generated.status.success());
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().contains("source-"))
        .collect();
    names.sort();
    names.into_iter().map(|path| std::fs::read(path).unwrap()).collect()
}

fn listed_segments(playlist: &str) -> Vec<(String, f64)> {
    let mut duration = 0.0;
    let mut listed = Vec::new();
    for line in playlist.lines() {
        if let Some(value) = line.strip_prefix("#EXTINF:") {
            duration = value.split(',').next().unwrap().parse().unwrap();
        } else if !line.is_empty() && !line.starts_with('#') {
            listed.push((line.to_owned(), duration));
        }
    }
    listed
}

async fn qualify(path: &str) {
    let ffmpeg = std::env::var("PLAYBACK_TEST_FFMPEG").expect("real FFmpeg path");
    let ffprobe = std::env::var("PLAYBACK_TEST_FFPROBE").expect("real FFprobe path");
    let root = tempfile::tempdir().unwrap();
    let segments = Arc::new(source_segments(&ffmpeg, root.path()).await);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/{path}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, origin(segments)).await.unwrap();
    });
    let engine = PlaybackManager::new(playback_engine::Config {
        ffmpeg: ffmpeg.into(),
        ffprobe: ffprobe.into(),
        root: root.path().join("media"),
        max_sessions: 2,
        ttl: Duration::from_secs(60),
    });
    let credentials = Arc::new(
        Credentials::from_connection(
            rusqlite::Connection::open_in_memory().unwrap(),
            tests::BOOTSTRAP,
        )
        .unwrap(),
    );
    let key = credentials
        .issue(
            tests::BOOTSTRAP,
            KeySpec {
                label: "live burst fixture".into(),
                namespaces: vec!["fixture".into()],
                scopes: vec![Scope::Create, Scope::Read, Scope::Renew, Scope::Release],
                quotas: Quotas {
                    inputs: 1,
                    outputs: 1,
                    viewers: 1,
                },
                expires_at: None,
            },
            0,
        )
        .unwrap();
    let principal = credentials.authenticate(&key.secret, 0).unwrap();
    let workers = Workers::new(engine, credentials, NetworkPolicy::loopback_fixture())
        .await
        .unwrap();
    let mut request = tests::request(1920);
    request.input.url = url;
    let viewer = workers.create(&principal, &request, "live", 1).await.unwrap();
    assert_eq!(viewer.status, Status::Ready);
    let delivery = workers.delivery(&principal, &viewer, 1).unwrap().unwrap();
    assert_eq!(delivery.video_mode, "copy");
    assert!(delivery.live);
    let token = delivery.url.split('/').nth(3).unwrap().to_owned();
    let started = Instant::now();
    let mut seen = BTreeSet::new();
    let mut played = 0.0;
    while started.elapsed() < Duration::from_secs(40) {
        let now = 2 + started.elapsed().as_secs();
        workers.reap(now).await.unwrap();
        workers
            .sessions
            .lock()
            .unwrap()
            .renew(&principal, &viewer.id, now)
            .unwrap();
        let playlist = workers
            .media(
                &viewer.id,
                &token,
                "index.m3u8",
                now,
                axum::http::Method::GET,
                axum::http::HeaderMap::new(),
            )
            .await
            .unwrap_or_else(|code| {
                panic!("live output stopped after {:?}: {code}", started.elapsed())
            });
        let playlist = axum::body::to_bytes(playlist.into_body(), 256 * 1024)
            .await
            .unwrap();
        for (name, duration) in listed_segments(std::str::from_utf8(&playlist).unwrap()) {
            if seen.insert(name) {
                played += duration;
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(
        played >= 30.0,
        "live copy published only {played:.1} s of output"
    );
    workers.shutdown().await;
    server.abort();
}
