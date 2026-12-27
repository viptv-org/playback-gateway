use super::*;
use axum::{
    body::Body,
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const LISTS_AND_EXITS: &str = r#"
for last do :; done
dir=${last%/*}
printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n' > "$last.tmp"
for n in 000000000 000000001 000000002; do
    printf fixture > "$dir/segment-$n.ts"
    printf '#EXTINF:2,\nsegment-%s.ts\n' "$n" >> "$last.tmp"
done
printf '#EXT-X-ENDLIST\n' >> "$last.tmp"
mv "$last.tmp" "$last"
"#;

const WRITES_AND_EXITS: &str = r#"
printf 'out_time_us=2000000\n' >&2
printf fixture
"#;

fn scripted(root: &std::path::Path, format: &str, encoder: &str) -> Arc<PlaybackManager> {
    let (probe, ffmpeg) = (root.join("probe"), root.join("encoder"));
    crate::scripts::install_script(
        &probe,
        format!(
            r#"#!/bin/sh
printf '%s' '{{"streams":[{{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360,"pix_fmt":"yuv420p","profile":"High","level":31,"avg_frame_rate":"30/1","r_frame_rate":"30/1","field_order":"progressive"}},{{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}}],"format":{{"format_name":"{format}"}}}}'
"#
        ),
    );
    crate::scripts::install_script(&ffmpeg, format!("#!/bin/sh{encoder}"));
    PlaybackManager::new(Config {
        ffmpeg,
        ffprobe: probe,
        root: root.join("media"),
        max_sessions: 1,
        ttl: Duration::from_secs(60),
    })
}

async fn start(
    manager: &Arc<PlaybackManager>,
    url: &str,
    caps: Option<Capabilities>,
    live: bool,
) -> (PlaybackResponse, String) {
    let response = manager
        .start_with_permit(url.into(), HashMap::new(), 0.0, caps, false, live, None)
        .await
        .unwrap();
    let capability = response.url.split('/').nth(3).unwrap().to_owned();
    (response, capability)
}

async fn text(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn closed(playlist: &str) -> bool {
    playlist.lines().any(|line| line == "#EXT-X-ENDLIST")
}

#[cfg(unix)]
#[tokio::test]
async fn a_channel_that_ends_fails_without_closing_its_playlist() {
    let root = tempfile::tempdir().unwrap();
    let manager = scripted(root.path(), "mpegts", LISTS_AND_EXITS);
    let (output, capability) =
        start(&manager, "https://fixture.invalid/channel.ts", None, true).await;
    timeout(Duration::from_secs(10), async {
        while manager.input_running(&output.id).await {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the producer ends");
    let playlist = text(
        manager
            .serve(&output.id, &capability, "index.m3u8")
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(playlist.matches("#EXTINF:").count(), 3, "{playlist}");
    assert!(!closed(&playlist), "{playlist}");
    assert!(!manager.heartbeat(&output.id).await);
    manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn only_a_film_may_end_its_continuous_body() {
    let caps: Capabilities = serde_json::from_value(serde_json::json!({
        "direct_play": false, "max_width": 1920, "max_height": 1080,
        "browser": {"version": 1, "inspect_original": false, "local_remux": false, "fmp4": true, "engines": []}
    }))
    .unwrap();
    for live in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let manager = scripted(root.path(), "mpegts", WRITES_AND_EXITS);
        let url = "https://fixture.invalid/source.ts";
        let (output, capability) = start(&manager, url, Some(caps.clone()), live).await;
        assert_eq!(output.format, "fmp4");
        let body = manager
            .serve_original(
                &output.id,
                &capability,
                "stream.mp4",
                Method::GET,
                HeaderMap::new(),
            )
            .await
            .unwrap()
            .unwrap()
            .into_body();
        let reaping = tokio::spawn({
            let manager = manager.clone();
            async move {
                loop {
                    manager.reap().await;
                    sleep(Duration::from_millis(20)).await;
                }
            }
        });
        let body = timeout(Duration::from_secs(10), axum::body::to_bytes(body, 1024))
            .await
            .expect("the body ends");
        assert_eq!(body.is_ok(), !live, "live: {live}");
        assert_eq!(manager.heartbeat(&output.id).await, !live, "live: {live}");
        reaping.abort();
        manager.shutdown().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_relayed_channel_that_ends_keeps_its_playlist_open() {
    let ended = Arc::new(AtomicBool::new(false));
    let over = ended.clone();
    let app = Router::new().route(
        "/channel.m3u8",
        get(move || {
            let end = if over.load(Ordering::SeqCst) { "#EXT-X-ENDLIST\n" } else { "" };
            async move { format!("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nsegment.ts\n{end}") }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/channel.m3u8", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    let manager = scripted(root.path(), "hls", "\nexit 1\n");
    let caps = Capabilities {
        direct_play: true,
        ..Capabilities::default()
    };
    for (live, ended_before, closes) in [
        (true, false, false),
        (false, false, true),
        (true, true, true),
    ] {
        ended.store(ended_before, Ordering::SeqCst);
        let (output, capability) = start(&manager, &url, Some(caps.clone()), live).await;
        assert_eq!(output.mode, "direct");
        let relayed = || async {
            text(
                manager
                    .serve_original(
                        &output.id,
                        &capability,
                        "index.m3u8",
                        Method::GET,
                        HeaderMap::new(),
                    )
                    .await
                    .unwrap()
                    .unwrap(),
            )
            .await
        };
        assert_eq!(closed(&relayed().await), ended_before);
        ended.store(true, Ordering::SeqCst);
        sleep(Duration::from_millis(1100)).await;
        let playlist = relayed().await;
        assert_eq!(playlist.matches("#EXTINF:").count(), 1, "{playlist}");
        assert_eq!(
            closed(&playlist),
            closes,
            "live: {live}, ended before: {ended_before}"
        );
        assert!(manager.heartbeat(&output.id).await);
        assert!(manager.stop(&output.id).await);
    }
    manager.shutdown().await;
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires real FFmpeg/libx264 and ffprobe binaries"]
async fn a_real_channel_that_ends_never_closes_a_playlist() {
    let ffmpeg = PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").unwrap());
    let ffprobe = PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").unwrap());
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("channel.ts");
    let made = Command::new(&ffmpeg)
        .args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25:duration=16",
        ])
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=duration=16",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "25",
        ])
        .args(["-pix_fmt", "yuv420p", "-c:a", "aac", "-ac", "2"])
        .arg(&file)
        .status()
        .await
        .unwrap();
    assert!(made.success());
    let film = axum::body::Bytes::from(std::fs::read(&file).unwrap());
    let opened = Arc::new(AtomicUsize::new(0));
    let requests = opened.clone();
    let app = Router::new().route(
        "/channel.ts",
        get(move || {
            let film = film.clone();
            let first = requests.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                if !first {
                    return StatusCode::NOT_FOUND.into_response();
                }
                let pace = film.len().div_ceil(160);
                Response::new(Body::from_stream(async_stream::stream! {
                    for start in (0..film.len()).step_by(pace) {
                        yield Ok::<_, std::io::Error>(film.slice(start..film.len().min(start + pace)));
                        sleep(Duration::from_millis(100)).await;
                    }
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/channel.ts", listener.local_addr().unwrap());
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
    let capability = output.url.split('/').nth(3).unwrap().to_owned();
    let (mut listed, mut ends) = (0, 0);
    timeout(Duration::from_secs(60), async {
        while manager.input_running(&output.id).await || ends < 10 {
            let playlist = text(
                manager
                    .serve(&output.id, &capability, "index.m3u8")
                    .await
                    .unwrap(),
            )
            .await;
            listed = listed.max(playlist.matches("#EXTINF:").count());
            assert!(
                !closed(&playlist),
                "after {} openings: {playlist}",
                opened.load(Ordering::SeqCst)
            );
            if !manager.input_running(&output.id).await {
                ends += 1;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the channel ends");
    assert!(listed >= 5, "{listed}");
    assert!(opened.load(Ordering::SeqCst) > 1);
    assert!(!manager.heartbeat(&output.id).await);
    manager.shutdown().await;
    server.abort();
}
