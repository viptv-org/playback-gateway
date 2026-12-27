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
    audio_duration: &str,
    level: &str,
    gop: u32,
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
                &format!("sine=frequency=880:sample_rate=48000:duration={audio_duration}"),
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
                level,
                "-pix_fmt",
                "yuv420p",
                "-g",
                &gop.to_string(),
                "-sc_threshold",
                "0",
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

pub(super) async fn fixture_server(dir: &std::path::Path) -> (String, tokio::task::JoinHandle<()>) {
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

pub(super) fn stereo_caps() -> Capabilities {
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

pub(super) fn stereo_ts_receiver() -> Receiver {
    Receiver {
        hls_ts_only: true,
        video: vec![ReceiverVideo {
            codec: "h264".into(),
            max_width: Some(1920),
            max_height: 1080,
            max_level: Some(41),
            ten_bit: false,
            hdr: false,
            hdr_formats: vec![],
        }],
        ..Receiver::default()
    }
}

pub(super) async fn served(manager: &PlaybackManager, response: &PlaybackResponse, file: &str) -> Vec<u8> {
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

pub(super) async fn rendition(
    manager: &PlaybackManager,
    response: &PlaybackResponse,
    playlist: &str,
    segment_limit: usize,
) -> Vec<u8> {
    let playlist = String::from_utf8(served(manager, response, playlist).await).unwrap();
    let mut bytes = Vec::new();
    if let Some(init) = playlist.lines().find_map(|line| {
        line.strip_prefix("#EXT-X-MAP:URI=\"")
            .and_then(|s| s.split('"').next())
    }) {
        bytes.extend(served(manager, response, init).await);
    }
    for segment in playlist
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .take(segment_limit)
    {
        bytes.extend(served(manager, response, segment).await);
    }
    bytes
}

pub(super) async fn decoded_tone(ffmpeg: &std::path::Path, path: &std::path::Path, frequency: f64) {
    let output = timeout(
        Duration::from_secs(10),
        Command::new(ffmpeg)
            .kill_on_drop(true)
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(path)
            .args([
                "-map",
                "0:a:0",
                "-af",
                "asetpts=PTS-STARTPTS",
                "-t",
                "1",
                "-ac",
                "1",
                "-ar",
                "8000",
                "-f",
                "s16le",
                "pipe:1",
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
async fn stereo_ts_receiver_preserves_copy_and_converts_above_its_video_level() {
    let ffmpeg = PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").unwrap());
    let ffprobe = PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").unwrap());
    let root = tempfile::tempdir().unwrap();
    for (file, codec, channels, level, gop) in [
        ("fit.mp4", "aac", "2", "4.1", 24),
        ("high.mp4", "aac", "2", "5.1", 24),
        ("surround.mp4", "eac3", "6", "4.1", 24),
        ("long-gop.mp4", "eac3", "6", "4.1", 240),
    ] {
        tone_source(&ffmpeg, &root.path().join(file), codec, channels, "8", level, gop).await;
    }
    let (base, server) = fixture_server(root.path()).await;
    let manager = PlaybackManager::new(Config {
        ffmpeg: ffmpeg.clone(),
        ffprobe: ffprobe.clone(),
        root: root.path().join("media"),
        max_sessions: 1,
        ttl: Duration::from_secs(60),
    });
    let caps = Capabilities {
        receiver: Some(stereo_ts_receiver()),
        ..stereo_caps()
    };
    let original = manager
        .start(
            format!("{base}/fit.mp4"),
            HashMap::new(),
            0.0,
            Some(caps.clone()),
            false,
        )
        .await
        .unwrap();
    assert_eq!(original.format, "mp4");
    assert_eq!(original.mode, "direct");
    assert!(manager.stop(&original.id).await);

    for (file, position, video_mode, audio_mode, level) in [
        ("high.mp4", 0.0, "encode", "copy", 40),
        ("surround.mp4", 4.25, "copy", "encode", 41),
    ] {
        let output = manager
            .start(
                format!("{base}/{file}"),
                HashMap::new(),
                position,
                Some(caps.clone()),
                false,
            )
            .await
            .unwrap();
        assert_eq!(output.format, "hls");
        assert_eq!(output.video_mode, video_mode);
        assert_eq!(output.audio_mode, audio_mode);
        if position > 0.0 {
            assert!((3.95..=4.05).contains(&output.position));
        }
        let playlist = String::from_utf8(served(&manager, &output, "index.m3u8").await).unwrap();
        assert!(!playlist.contains("#EXT-X-MAP:"));
        if video_mode == "copy" {
            assert!(playlist.contains("#EXT-X-INDEPENDENT-SEGMENTS"));
        }
        let segment = playlist.lines().find(|line| line.ends_with(".ts")).unwrap();
        let sample = root.path().join("output.ts");
        tokio::fs::write(&sample, served(&manager, &output, segment).await)
            .await
            .unwrap();
        let probe = Command::new(&ffprobe)
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(&sample)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        let inspected: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = inspected["streams"].as_array().unwrap();
        let video = streams.iter().find(|stream| stream["codec_type"] == "video").unwrap();
        let audio = streams.iter().find(|stream| stream["codec_type"] == "audio").unwrap();
        assert_eq!(video["codec_name"], "h264");
        assert_eq!(video["level"], level);
        assert_eq!(audio["codec_name"], "aac");
        assert_eq!(audio["profile"], "LC");
        assert_eq!(audio["channels"], 2);
        decoded_tone(&ffmpeg, &sample, 880.0).await;
        assert!(manager.stop(&output.id).await);
    }

    let audio_only = TrackSelection {
        conversion_reason: Some("audio-codec".into()),
        ..TrackSelection::default()
    };
    let long_seek = manager
        .prepare_with_selection(
            format!("{base}/long-gop.mp4"),
            HashMap::new(),
            6.75,
            Some(caps.clone()),
            true,
            false,
            None,
            audio_only,
        )
        .await
        .unwrap();
    assert!(long_seek.plan.is_none());
    drop(long_seek);

    let mut receiver = stereo_ts_receiver();
    receiver.video[0].max_level = Some(31);
    let refused = manager
        .prepare_with_selection(
            format!("{base}/fit.mp4"),
            HashMap::new(),
            0.0,
            Some(Capabilities {
                receiver: Some(receiver),
                ..caps
            }),
            false,
            false,
            None,
            TrackSelection::default(),
        )
        .await
        .unwrap();
    assert!(refused.plan.is_none());
    drop(refused);
    manager.shutdown().await;
    server.abort();
}

#[tokio::test]
#[ignore = "requires real FFmpeg/libx264/eac3 and ffprobe; loopback fixtures only"]
async fn stereo_policy_inspects_original_mp4_before_receiver_passthrough() {
    let ffmpeg = PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").unwrap());
    let ffprobe = PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").unwrap());
    let root = tempfile::tempdir().unwrap();
    tone_source(&ffmpeg, &root.path().join("tone.mp4"), "eac3", "6", "8", "3.0", 24).await;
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
    tokio::fs::write(
        &audio,
        rendition(&manager, &response, "audio.m3u8", 1).await,
    )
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

#[tokio::test]
#[ignore = "requires real FFmpeg/libx264/aac and ffprobe; loopback fixtures only"]
async fn stereo_policy_rejects_hls_with_no_audio_packets_after_seek() {
    let ffmpeg = PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").unwrap());
    let ffprobe = PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").unwrap());
    let root = tempfile::tempdir().unwrap();
    tone_source(
        &ffmpeg,
        &root.path().join("short-audio.mkv"),
        "aac",
        "2",
        "1",
        "3.0",
        24,
    )
    .await;
    let (base, server) = fixture_server(root.path()).await;
    let manager = PlaybackManager::new(Config {
        ffmpeg: ffmpeg.clone(),
        ffprobe,
        root: root.path().join("media"),
        max_sessions: 1,
        ttl: Duration::from_secs(60),
    });
    let selection = TrackSelection {
        conversion_reason: Some("audio-codec".into()),
        ..TrackSelection::default()
    };
    let url = format!("{base}/short-audio.mkv");
    for (receiver, format) in [(None, "ts"), (Some(Receiver::default()), "mp4")] {
        let caps = Capabilities {
            receiver,
            direct_mp4: Some(false),
            ..stereo_caps()
        };
        let plan = manager
            .prepare_with_selection(
                url.clone(),
                HashMap::new(),
                4.25,
                Some(caps.clone()),
                true,
                false,
                None,
                TrackSelection::default(),
            )
            .await
            .unwrap();
        assert_eq!(plan.plan.as_ref().unwrap().audio_mode, "encode");
        assert!(
            plan.start().await.is_err(),
            "{format} HLS with a declared audio track and no packets must fail startup"
        );
        assert_eq!(manager.active_count().await, 0);

        let recovered = manager
            .start_with_selection(
                url.clone(),
                HashMap::new(),
                0.0,
                Some(caps),
                true,
                false,
                None,
                selection.clone(),
            )
            .await
            .unwrap();
        assert_eq!(recovered.video_mode, "copy");
        assert_eq!(recovered.audio_mode, "encode");
        let audio = root.path().join(format!("decoded-audio.{format}"));
        tokio::fs::write(
            &audio,
            rendition(&manager, &recovered, "index.m3u8", 1).await,
        )
        .await
        .unwrap();
        decoded_tone(&ffmpeg, &audio, 880.0).await;
        assert!(manager.stop(&recovered.id).await);
    }
    manager.shutdown().await;
    server.abort();
}

#[tokio::test]
#[ignore = "requires real FFmpeg/libx264/flac and ffprobe; loopback fixtures only"]
async fn stereo_policy_publishes_the_delayed_selected_track_across_hls_paths() {
    let ffmpeg = PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").unwrap());
    let ffprobe = PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").unwrap());
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("two-tracks.mkv");
    let output = timeout(
        Duration::from_secs(20),
        Command::new(&ffmpeg)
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
                "sine=frequency=440:sample_rate=48000:duration=8",
                "-itsoffset",
                "3.25",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000:duration=4.75",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:a",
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
                "-g",
                "24",
                "-c:a",
                "flac",
                "-ac:a:1",
                "6",
                "-metadata:s:a:0",
                "language=eng",
                "-metadata:s:a:1",
                "language=ita",
                "-disposition:a:0",
                "default",
                "-disposition:a:1",
                "0",
            ])
            .arg(&source)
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
    tokio::fs::rename(&source, root.path().join("two-tracks.mp4"))
        .await
        .unwrap();
    let (base, server) = fixture_server(root.path()).await;
    let manager = PlaybackManager::new(Config {
        ffmpeg: ffmpeg.clone(),
        ffprobe: ffprobe.clone(),
        root: root.path().join("media"),
        max_sessions: 1,
        ttl: Duration::from_secs(60),
    });
    let url = format!("{base}/two-tracks.mp4");
    for (receiver, live, video_failure, playlist, extension) in [
        (None, true, false, "index.m3u8", "ts"),
        (Some(stereo_ts_receiver()), true, false, "index.m3u8", "ts"),
        (Some(stereo_ts_receiver()), false, false, "index.m3u8", "ts"),
        (stereo_caps().receiver, false, false, "audio.m3u8", "mp4"),
        (stereo_caps().receiver, false, true, "audio.m3u8", "mp4"),
    ] {
        let caps = Capabilities {
            receiver,
            ..stereo_caps()
        };
        let response = manager
            .start_with_selection(
                url.clone(),
                HashMap::new(),
                0.0,
                Some(caps),
                video_failure,
                live,
                None,
                TrackSelection {
                    required_audio_index: Some(1),
                    ..TrackSelection::default()
                },
            )
            .await
            .unwrap_or_else(|error| panic!("live={live}, video_failure={video_failure}: {error}"));
        assert_eq!(response.live, live);
        assert_eq!(response.format, "hls");
        assert_eq!(
            response.video_mode,
            if video_failure { "encode" } else { "copy" }
        );
        assert_eq!(response.audio_mode, "encode");
        let selected = response.selected_audio.as_ref().unwrap();
        assert_eq!(selected.input_index, 2);
        assert_eq!(selected.language.as_deref(), Some("ita"));
        let sample = root.path().join(format!("output.{extension}"));
        tokio::fs::write(
            &sample,
            rendition(&manager, &response, playlist, if extension == "ts" { 5 } else { 1 }).await,
        )
        .await
        .unwrap();
        decoded_tone(&ffmpeg, &sample, 880.0).await;
        if live {
            let inspected = Command::new(&ffprobe)
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type,start_time",
                    "-of",
                    "json",
                ])
                .arg(&sample)
                .output()
                .await
                .unwrap();
            assert!(inspected.status.success());
            let facts: serde_json::Value = serde_json::from_slice(&inspected.stdout).unwrap();
            let starts = |kind| {
                facts["streams"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|stream| stream["codec_type"] == kind)
                    .unwrap()["start_time"]
                    .as_str()
                    .unwrap()
                    .parse::<f64>()
                    .unwrap()
            };
            let delay = starts("audio") - starts("video");
            assert!(
                (3.1..=3.4).contains(&delay),
                "startup media must preserve the source audio delay, got {delay}"
            );
        }
        assert!(manager.stop(&response.id).await);
        assert_eq!(manager.upstream_connections(), 0);
        assert_eq!(manager.available_output_slots(), 1);
    }
    manager.shutdown().await;
    server.abort();
}

#[tokio::test]
#[ignore = "requires real FFmpeg/libx264/aac and ffprobe; loopback fixtures only"]
async fn stereo_policy_preserves_inspected_original_aac_and_video_only_hls() {
    let ffmpeg = PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").unwrap());
    let ffprobe = PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").unwrap());
    let root = tempfile::tempdir().unwrap();
    let tone = root.path().join("stereo.mp4");
    tone_source(&ffmpeg, &tone, "aac", "2", "8", "3.0", 24).await;
    let alternate = Command::new(&ffmpeg)
        .kill_on_drop(true)
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(&tone)
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=8",
            "-map",
            "0:v",
            "-map",
            "0:a",
            "-map",
            "1:a",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=ita",
            "-disposition:a:0",
            "0",
            "-disposition:a:1",
            "default",
        ])
        .arg(root.path().join("two-audio.mp4"))
        .output()
        .await
        .unwrap();
    assert!(alternate.status.success());
    let delayed = Command::new(&ffmpeg)
        .kill_on_drop(true)
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(&tone)
        .args(["-itsoffset", "3.25", "-i"])
        .arg(&tone)
        .args(["-map", "0:v", "-map", "1:a", "-c", "copy", "-t", "8"])
        .arg(root.path().join("delayed.mp4"))
        .output()
        .await
        .unwrap();
    assert!(delayed.status.success());
    let output = Command::new(&ffmpeg)
        .kill_on_drop(true)
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(&tone)
        .args(["-an", "-c:v", "copy"])
        .arg(root.path().join("video-only.mp4"))
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let (base, server) = fixture_server(root.path()).await;
    let manager = PlaybackManager::new(Config {
        ffmpeg: ffmpeg.clone(),
        ffprobe,
        root: root.path().join("media"),
        max_sessions: 1,
        ttl: Duration::from_secs(60),
    });
    let direct = manager
        .start_with_selection(
            format!("{base}/stereo.mp4"),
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
    assert_eq!(direct.mode, "direct");
    assert_eq!(direct.audio_mode, "copy");
    let original = root.path().join("served-original.mp4");
    let capability = direct.url.split('/').nth(3).unwrap();
    let response = manager
        .serve_original(
            &direct.id,
            capability,
            "source.stream",
            axum::http::Method::GET,
            axum::http::HeaderMap::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    tokio::fs::write(&original, bytes).await.unwrap();
    decoded_tone(&ffmpeg, &original, 880.0).await;
    assert!(manager.stop(&direct.id).await);

    let selected = manager
        .start_with_selection(
            format!("{base}/two-audio.mp4"),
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
    assert_eq!(selected.format, "hls");
    assert_eq!(selected.audio_mode, "copy");
    assert_eq!(selected.selected_audio.as_ref().unwrap().input_index, 1);
    let sample = root.path().join("selected.mp4");
    tokio::fs::write(
        &sample,
        rendition(&manager, &selected, "audio.m3u8", 1).await,
    )
    .await
    .unwrap();
    decoded_tone(&ffmpeg, &sample, 880.0).await;
    assert!(manager.stop(&selected.id).await);

    let delayed = manager
        .start_with_selection(
            format!("{base}/delayed.mp4"),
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
    assert_eq!(
        delayed.format, "hls",
        "codec metadata is insufficient for original delivery"
    );
    assert_eq!(delayed.video_mode, "copy");
    assert_eq!(delayed.audio_mode, "copy");
    tokio::fs::write(
        &sample,
        rendition(&manager, &delayed, "audio.m3u8", 1).await,
    )
    .await
    .unwrap();
    decoded_tone(&ffmpeg, &sample, 880.0).await;
    assert!(manager.stop(&delayed.id).await);

    let browser = manager
        .start_with_selection(
            format!("{base}/stereo.mp4"),
            HashMap::new(),
            0.0,
            Some(Capabilities {
                receiver: None,
                direct_play: false,
                browser: Some(types::BrowserCapabilities {
                    version: 1,
                    inspect_original: true,
                    local_remux: true,
                    fmp4: true,
                    engines: Vec::new(),
                }),
                ..stereo_caps()
            }),
            true,
            false,
            None,
            TrackSelection {
                conversion_reason: Some("audio-codec".into()),
                ..TrackSelection::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(browser.format, "hls");
    assert_eq!(browser.video_mode, "copy");
    assert_eq!(browser.audio_mode, "encode");
    tokio::fs::write(
        &sample,
        rendition(&manager, &browser, "index.m3u8", 1).await,
    )
    .await
    .unwrap();
    decoded_tone(&ffmpeg, &sample, 880.0).await;
    assert!(manager.stop(&browser.id).await);

    for stereo_aac in [false, true] {
        let retry = manager
            .start_with_selection(
                format!("{base}/stereo.mp4"),
                HashMap::new(),
                4.25,
                Some(Capabilities {
                    stereo_aac,
                    receiver: None,
                    direct_mp4: Some(false),
                    direct_hls: Some(true),
                    direct_audio_codecs: Some(vec!["aac".into()]),
                    ..stereo_caps()
                }),
                true,
                false,
                None,
                TrackSelection {
                    conversion_reason: Some("audio-codec".into()),
                    ..TrackSelection::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(retry.video_mode, "copy");
        assert_eq!(retry.audio_mode, "encode");
        assert!(
            (3.9..=4.25).contains(&retry.position),
            "actual H.264 seek origin was {}",
            retry.position
        );
        let sample = root.path().join("after-seek.ts");
        tokio::fs::write(&sample, rendition(&manager, &retry, "index.m3u8", 1).await)
            .await
            .unwrap();
        decoded_tone(&ffmpeg, &sample, 880.0).await;
        assert!(manager.stop(&retry.id).await);
    }

    let no_audio = format!("{base}/video-only.mp4");
    let retry = manager
        .start_with_selection(
            no_audio.clone(),
            HashMap::new(),
            0.0,
            Some(stereo_caps()),
            true,
            false,
            None,
            TrackSelection {
                conversion_reason: Some("audio-codec".into()),
                ..TrackSelection::default()
            },
        )
        .await;
    assert!(
        retry.is_err(),
        "an audio-only retry requires a selected audio track"
    );

    for receiver in [stereo_caps().receiver, Some(stereo_ts_receiver())] {
        let video_only = manager
            .start_with_selection(
                no_audio.clone(),
                HashMap::new(),
                0.0,
                Some(Capabilities {
                    receiver,
                    direct_mp4: Some(false),
                    ..stereo_caps()
                }),
                false,
                false,
                None,
                TrackSelection::default(),
            )
            .await
            .unwrap();
        assert_eq!(video_only.format, "hls");
        assert_eq!(video_only.video_mode, "copy");
        assert_eq!(video_only.audio_mode, "none");
        assert!(video_only.selected_audio.is_none());
        assert!(video_only.url.ends_with("/index.m3u8"));
        assert!(!rendition(&manager, &video_only, "index.m3u8", 1)
            .await
            .is_empty());
        assert!(manager.stop(&video_only.id).await);
    }
    manager.shutdown().await;
    server.abort();
}
