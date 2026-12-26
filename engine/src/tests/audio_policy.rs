use super::*;

#[cfg(unix)]
#[tokio::test]
async fn missing_selected_audio_identity_is_not_planned_as_video_only() {
    let root = tempfile::tempdir().unwrap();
    let manager = scripted_probe(
        root.path(),
        r#"printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360,"pix_fmt":"yuv420p","profile":"High","level":31,"avg_frame_rate":"24/1","r_frame_rate":"24/1","field_order":"progressive"},{"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2,"sample_rate":"48000"}],"format":{"format_name":"matroska","duration":"10"}}'"#,
    );
    let result = manager
        .prepare_with_selection(
            "https://fixture.invalid/source".into(),
            HashMap::new(),
            0.0,
            Some(Capabilities {
                stereo_aac: true,
                ..Capabilities::default()
            }),
            false,
            false,
            None,
            TrackSelection::default(),
        )
        .await;
    assert!(
        result.is_err(),
        "an audio stream with no selected identity must fail inspection"
    );
    drop(result);
    assert_eq!(manager.active_count().await, 0);
    manager.shutdown().await;
}

async fn tone_source(
    ffmpeg: &std::path::Path,
    path: &std::path::Path,
    codec: &str,
    channels: &str,
) {
    let output = timeout(
        Duration::from_secs(30),
        Command::new(ffmpeg)
            .kill_on_drop(true)
            .args([
                "-v",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=24:duration=8",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000:duration=8",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-c:v",
                "libx264",
                "-threads",
                "2",
                "-preset",
                "ultrafast",
                "-profile:v",
                "main",
                "-level:v",
                "3.0",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "24",
                "-c:a",
                codec,
                "-ac",
                channels,
                "-metadata:s:a:0",
                "language=ita",
            ])
            .arg(path)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn fixture_server(dir: &std::path::Path) -> (String, tokio::task::JoinHandle<()>) {
    let dir = dir.to_path_buf();
    let router = axum::Router::new().route(
        "/:file",
        axum::routing::get(
            move |axum::extract::Path(file): axum::extract::Path<String>,
                  headers: axum::http::HeaderMap| {
                let dir = dir.clone();
                async move {
                    let bytes = tokio::fs::read(dir.join(file)).await.unwrap();
                    let range = headers
                        .get(axum::http::header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.strip_prefix("bytes="))
                        .and_then(|v| v.split_once('-'))
                        .and_then(|(start, end)| {
                            Some((
                                start.parse::<usize>().ok()?,
                                end.parse::<usize>()
                                    .unwrap_or(bytes.len() - 1)
                                    .min(bytes.len() - 1),
                            ))
                        });
                    let mut response =
                        axum::response::Response::builder().header("accept-ranges", "bytes");
                    if let Some((start, end)) =
                        range.filter(|(start, end)| start <= end && *start < bytes.len())
                    {
                        response = response.status(206).header(
                            "content-range",
                            format!("bytes {start}-{end}/{}", bytes.len()),
                        );
                        response
                            .body(axum::body::Body::from(bytes[start..=end].to_vec()))
                            .unwrap()
                    } else {
                        response
                            .header("content-length", bytes.len())
                            .body(axum::body::Body::from(bytes))
                            .unwrap()
                    }
                }
            },
        ),
    );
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
        receiver: Some(Receiver {
            demuxed_audio: true,
            ..Receiver::default()
        }),
        ..Capabilities::default()
    }
}

async fn served(manager: &PlaybackManager, response: &PlaybackResponse, file: &str) -> Vec<u8> {
    let token = response.url.split('/').nth(3).unwrap();
    axum::body::to_bytes(
        manager
            .serve(&response.id, token, file)
            .await
            .unwrap()
            .into_body(),
        32 * 1024 * 1024,
    )
    .await
    .unwrap()
    .to_vec()
}

async fn rendition(
    manager: &PlaybackManager,
    response: &PlaybackResponse,
    playlist: &str,
) -> Vec<u8> {
    let playlist = String::from_utf8(served(manager, response, playlist).await).unwrap();
    let mut bytes = Vec::new();
    if let Some(init) = playlist.lines().find_map(|line| {
        line.strip_prefix("#EXT-X-MAP:URI=\"")
            .and_then(|s| s.split('"').next())
    }) {
        bytes.extend(served(manager, response, init).await);
    }
    let segment = playlist
        .lines()
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap();
    bytes.extend(served(manager, response, segment).await);
    bytes
}

async fn decoded_tone(ffmpeg: &std::path::Path, path: &std::path::Path, frequency: f64) {
    let output = timeout(
        Duration::from_secs(10),
        Command::new(ffmpeg)
            .kill_on_drop(true)
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(path)
            .args([
                "-map", "0:a:0", "-t", "1", "-ac", "1", "-ar", "8000", "-f", "s16le", "pipe:1",
            ])
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let samples: Vec<_> = output
        .stdout
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| i16::from_le_bytes(*s))
        .collect();
    assert!(samples.len() > 4000, "audio must contain decoded samples");
    let rms =
        (samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt();
    assert!(rms > 100.0, "decoded audio must be audible, RMS={rms}");
    let crossings = samples.windows(2).filter(|s| s[0] <= 0 && s[1] > 0).count();
    let actual = crossings as f64 * 8000.0 / samples.len() as f64;
    assert!(
        (actual - frequency).abs() < 30.0,
        "selected tone must be {frequency} Hz, got {actual}"
    );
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
        ffmpeg: ffmpeg.clone(),
        ffprobe: ffprobe.clone(),
        root: root.path().join("media"),
        max_sessions: 1,
        ttl: Duration::from_secs(60),
    });
    let response = manager
        .start_with_selection(
            format!("{base}/tone.mp4"),
            HashMap::new(),
            0.0,
            Some(stereo_caps()),
            false,
            false,
            None,
            TrackSelection::default(),
        )
        .await
        .unwrap();
    assert_eq!(response.video_mode, "copy");
    assert_eq!(response.audio_mode, "encode");
    assert_eq!(response.mode, "transcode");
    assert!(response.url.ends_with("/master.m3u8"));
    let audio = root.path().join("decoded-audio.mp4");
    tokio::fs::write(&audio, rendition(&manager, &response, "audio.m3u8").await)
        .await
        .unwrap();
    let inspected = Command::new(&ffprobe)
        .args(["-v", "error", "-show_streams", "-of", "json"])
        .arg(&audio)
        .output()
        .await
        .unwrap();
    assert!(inspected.status.success());
    let facts: serde_json::Value = serde_json::from_slice(&inspected.stdout).unwrap();
    let stream = &facts["streams"][0];
    assert_eq!(stream["codec_name"], "aac");
    assert_eq!(stream["profile"], "LC");
    assert_eq!(stream["channels"], 2);
    assert_eq!(stream["sample_rate"], "48000");
    assert_eq!(stream["tags"]["language"], "ita");
    decoded_tone(&ffmpeg, &audio, 880.0).await;
    manager.shutdown().await;
    server.abort();
}
