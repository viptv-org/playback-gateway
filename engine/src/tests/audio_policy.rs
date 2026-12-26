use super::*;

async fn tone_source(ffmpeg: &std::path::Path, path: &std::path::Path, codec: &str, channels: &str) {
    let output = timeout(Duration::from_secs(30), Command::new(ffmpeg)
        .kill_on_drop(true)
        .args(["-v", "error", "-nostdin", "-f", "lavfi", "-i", "testsrc2=size=160x90:rate=24:duration=8",
            "-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000:duration=8",
            "-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-threads", "2", "-preset", "ultrafast",
            "-profile:v", "main", "-level:v", "3.0", "-pix_fmt", "yuv420p", "-g", "24", "-c:a", codec,
            "-ac", channels, "-metadata:s:a:0", "language=ita"])
        .arg(path).output()).await.unwrap().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

async fn fixture_server(dir: &std::path::Path) -> (String, tokio::task::JoinHandle<()>) {
    let dir = dir.to_path_buf();
    let router = axum::Router::new().route("/:file", axum::routing::get(move |
        axum::extract::Path(file): axum::extract::Path<String>, headers: axum::http::HeaderMap| {
        let dir = dir.clone();
        async move {
            let bytes = tokio::fs::read(dir.join(file)).await.unwrap();
            let range = headers.get(axum::http::header::RANGE).and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes="))
                .and_then(|v| v.split_once('-'))
                .and_then(|(start, end)| Some((start.parse::<usize>().ok()?, end.parse::<usize>().unwrap_or(bytes.len() - 1).min(bytes.len() - 1))));
            let mut response = axum::response::Response::builder().header("accept-ranges", "bytes");
            if let Some((start, end)) = range.filter(|(start, end)| start <= end && *start < bytes.len()) {
                response = response.status(206).header("content-range", format!("bytes {start}-{end}/{}", bytes.len()));
                response.body(axum::body::Body::from(bytes[start..=end].to_vec())).unwrap()
            } else {
                response.header("content-length", bytes.len()).body(axum::body::Body::from(bytes)).unwrap()
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (base, server)
}

fn stereo_caps() -> Capabilities {
    Capabilities {
        stereo_aac: true,
        direct_play: true,
        direct_mp4: Some(true),
        direct_hls: Some(false),
        direct_video_codecs: Some(vec!["h264".into()]),
        direct_audio_codecs: Some(vec!["aac".into(), "ac3".into(), "eac3".into()]),
        receiver: Some(Receiver { demuxed_audio: true, ..Receiver::default() }),
        ..Capabilities::default()
    }
}

#[tokio::test]
#[ignore = "requires real FFmpeg/libx264/eac3 and ffprobe; loopback fixtures only"]
async fn stereo_policy_inspects_original_mp4_before_receiver_passthrough() {
    let ffmpeg = PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").unwrap());
    let ffprobe = PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").unwrap());
    let root = tempfile::tempdir().unwrap();
    tone_source(&ffmpeg, &root.path().join("tone.mp4"), "eac3", "6").await;
    let (base, server) = fixture_server(root.path()).await;
    let manager = PlaybackManager::new(Config {
        ffmpeg, ffprobe, root: root.path().join("media"), max_sessions: 1, ttl: Duration::from_secs(60),
    });
    let response = manager.start_with_selection(format!("{base}/tone.mp4"), HashMap::new(),
        0.0, Some(stereo_caps()), false, false, None, TrackSelection::default()).await.unwrap();
    assert_eq!(response.video_mode, "copy");
    assert_eq!(response.audio_mode, "encode");
    assert_eq!(response.mode, "transcode");
    assert!(response.url.ends_with("/master.m3u8"));
    manager.shutdown().await;
    server.abort();
}
