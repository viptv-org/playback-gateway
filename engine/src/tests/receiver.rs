use super::*;

fn probe(video: serde_json::Value, audio: serde_json::Value) -> Probe {
    serde_json::from_value(serde_json::json!({
        "streams": [video, audio],
        "format": {"format_name": "matroska,webm"}
    }))
    .unwrap()
}

fn hevc(pix_fmt: &str, transfer: Option<&str>) -> serde_json::Value {
    serde_json::json!({"codec_type":"video","codec_name":"hevc","width":3840,"height":2160,
        "pix_fmt":pix_fmt,"profile":if pix_fmt == "yuv420p" {"Main"} else {"Main 10"},"level":153,
        "avg_frame_rate":"24000/1001","r_frame_rate":"24000/1001","color_transfer":transfer})
}

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[test]
fn receivers_copy_only_the_video_they_declare_and_can_decode() {
    let sdr = Receiver::default();
    let ten_bit = Receiver {
        ten_bit: true,
        hdr: false,
    };
    let hdr = Receiver {
        ten_bit: true,
        hdr: true,
    };
    let audio = serde_json::json!({"codec_type":"audio","codec_name":"dts","channels":6});
    let hevc_receiver = names(&["h264", "hevc"]);
    let h264_receiver = names(&["h264"]);
    for (video, receiver, declared, width, height, copy) in [
        (hevc("yuv420p", None), sdr, &hevc_receiver, 3840, 2160, true),
        (hevc("yuv420p", None), sdr, &h264_receiver, 3840, 2160, false),
        (hevc("yuv420p", None), sdr, &hevc_receiver, 1920, 1080, false),
        (hevc("yuv420p10le", None), sdr, &hevc_receiver, 3840, 2160, false),
        (hevc("yuv420p10le", None), ten_bit, &hevc_receiver, 3840, 2160, true),
        (hevc("yuv420p10le", Some("smpte2084")), ten_bit, &hevc_receiver, 3840, 2160, false),
        (hevc("yuv420p10le", Some("smpte2084")), hdr, &hevc_receiver, 3840, 2160, true),
    ] {
        let probe = probe(video, audio.clone());
        assert_eq!(
            probe.receiver_video(&receiver, declared, width, height),
            copy,
            "{receiver:?} {declared:?} {width}x{height}"
        );
    }
    for (codec, profile, declared, copy) in [
        ("vp9", "Profile 0", names(&["vp9"]), true),
        ("vp9", "Profile 0", names(&["h264"]), false),
        ("av1", "Main", names(&["av1"]), true),
        ("av1", "Main", names(&["h264", "hevc"]), false),
        ("mpeg2video", "Main", names(&["mpeg2video"]), false),
    ] {
        let probe = probe(
            serde_json::json!({"codec_type":"video","codec_name":codec,"profile":profile,
                "width":1920,"height":1080,"pix_fmt":"yuv420p",
                "avg_frame_rate":"25/1","r_frame_rate":"25/1"}),
            audio.clone(),
        );
        assert_eq!(
            probe.receiver_video(&sdr, &declared, 1920, 1080),
            copy,
            "{codec} {declared:?}"
        );
    }
}

#[test]
fn receivers_copy_ac3_only_when_declared_and_within_its_channels() {
    let video = hevc("yuv420p", None);
    for (codec, channels, declared, copy) in [
        ("ac3", 6, names(&["aac", "ac3"]), true),
        ("ac3", 6, names(&["aac"]), false),
        ("eac3", 8, names(&["aac", "eac3"]), true),
        ("eac3", 8, names(&["aac", "ac3"]), false),
        ("dts", 6, names(&["aac", "ac3", "dts"]), false),
        ("truehd", 8, names(&["aac", "ac3", "eac3"]), false),
    ] {
        let probe = probe(
            video.clone(),
            serde_json::json!({"codec_type":"audio","codec_name":codec,"channels":channels}),
        );
        assert_eq!(
            probe.receiver_audio(probe.streams.get(1), &declared),
            copy,
            "{codec} {declared:?}"
        );
    }
}

#[test]
fn receivers_never_get_original_hevc_hls() {
    let mut probe = probe(
        hevc("yuv420p", None),
        serde_json::json!({"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}),
    );
    probe.streams[0].level = Some(120);
    let browser = Capabilities {
        direct_play: true,
        hevc: true,
        hevc_sdr: true,
        max_width: 3840,
        max_height: 2160,
        ..Capabilities::default()
    };
    let receiver = Capabilities {
        receiver: Some(Receiver::default()),
        ..browser.clone()
    };
    let selection = TrackSelection::default();
    for (format, browser_format, receiver_format) in [
        ("hls", Some("hls"), None),
        ("mov,mp4", Some("mp4"), Some("mp4")),
    ] {
        probe.format["format_name"] = serde_json::json!(format);
        assert_eq!(
            direct_format(&probe, &browser, probe.streams.get(1), &selection),
            browser_format
        );
        assert_eq!(
            direct_format(&probe, &receiver, probe.streams.get(1), &selection),
            receiver_format
        );
    }
}

#[test]
fn ass_drawings_are_dropped_from_webvtt_and_dialogue_is_kept() {
    let vtt = "WEBVTT\n\n00:00.500 --> 00:02.000\nFirst line\nSecond line\n\n00:04.500 --> 00:05.500\nm 0 0 l 100 0 100 100 0 100\n\n00:05.600 --> 00:06.500\n<i>Italic</i> and <b>bold</b>\n";
    let kept = String::from_utf8(hls::without_drawing_cues(vtt.as_bytes().to_vec())).unwrap();
    assert_eq!(
        kept,
        "WEBVTT\n\n00:00.500 --> 00:02.000\nFirst line\nSecond line\n\n00:05.600 --> 00:06.500\n<i>Italic</i> and <b>bold</b>\n"
    );
    for untouched in [
        "WEBVTT\n\n00:00.500 --> 00:02.000\nm is for mouse\n",
        "WEBVTT\n\n00:00.500 --> 00:02.000\nm 3\n",
        "WEBVTT\n",
    ] {
        assert_eq!(
            hls::without_drawing_cues(untouched.as_bytes().to_vec()),
            untouched.as_bytes()
        );
    }
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires real FFmpeg with libx265/ac3 and ffprobe; loopback fixtures only"]
async fn cast_receivers_remux_what_they_decode_and_transcode_the_rest() {
    use std::os::unix::fs::PermissionsExt;
    let ffmpeg = PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").unwrap());
    let ffprobe = PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").unwrap());
    let root = tempfile::tempdir().unwrap();
    let subtitles = root.path().join("dialogue.ass");
    std::fs::write(
        &subtitles,
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,20,20,20,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.50,0:00:02.00,Default,,0,0,0,,{\\pos(640,100)\\fs60\\c&H00FF00&}First line\\NSecond line\nDialogue: 0,0:00:02.50,0:00:03.50,Default,,0,0,0,,{\\p1}m 0 0 l 100 0 100 100 0 100{\\p0}\nDialogue: 0,0:00:04.00,0:00:05.50,Default,,0,0,0,,{\\k20}Ka{\\k30}ra{\\k40}oke\n",
    )
    .unwrap();
    let fixture = root.path().join("episode.mkv");
    let status = Command::new(&ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=24"])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000", "-i"])
        .arg(&subtitles)
        .args(["-t", "8", "-map", "0:v", "-map", "1:a", "-map", "2:s"])
        .args(["-c:v", "libx265", "-preset", "ultrafast", "-pix_fmt", "yuv420p10le"])
        .args(["-x265-params", "log-level=error:keyint=24:min-keyint=24"])
        .args(["-c:a", "ac3", "-ac", "6", "-c:s", "ass"])
        .arg(&fixture)
        .status()
        .await
        .unwrap();
    assert!(status.success());
    let bytes = tokio::fs::read(&fixture).await.unwrap();
    let router = axum::Router::new().route(
        "/episode.mkv",
        axum::routing::get(move || {
            let bytes = bytes.clone();
            async move { bytes }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/episode.mkv", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    for (case, receiver, video, audio, video_mode, audio_mode) in [
        (
            "google-tv-4k",
            Receiver {
                ten_bit: true,
                hdr: false,
            },
            names(&["h264", "hevc"]),
            names(&["aac", "ac3"]),
            "copy",
            "copy",
        ),
        (
            "chromecast-2nd-gen",
            Receiver::default(),
            names(&["h264"]),
            names(&["aac"]),
            "encode",
            "encode",
        ),
    ] {
        let arguments = root.path().join(format!("{case}.args"));
        let wrapper = root.path().join(format!("{case}.sh"));
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nexec \"{}\" \"$@\"\n",
                arguments.display(),
                ffmpeg.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let manager = PlaybackManager::new(Config {
            ffmpeg: wrapper,
            ffprobe: ffprobe.clone(),
            root: root.path().join(case),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        });
        let caps = Capabilities {
            direct_play: true,
            direct_mp4: Some(false),
            direct_hls: Some(true),
            max_width: 1920,
            max_height: 1080,
            direct_video_codecs: Some(video),
            direct_audio_codecs: Some(audio),
            receiver: Some(receiver),
            ..Capabilities::default()
        };
        let response = manager
            .start_with_selection(
                url.clone(),
                HashMap::new(),
                0.0,
                Some(caps),
                false,
                false,
                None,
                TrackSelection {
                    subtitle_track_index: Some(2),
                    ..TrackSelection::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(response.video_mode, video_mode, "{case}");
        assert_eq!(response.audio_mode, audio_mode, "{case}");
        let args = tokio::fs::read_to_string(&arguments).await.unwrap();
        let args: Vec<_> = args.lines().collect();
        let value_after = |name: &str| {
            args.iter()
                .position(|arg| *arg == name)
                .map(|index| args[index + 1])
        };
        assert_eq!(value_after("-hls_segment_type"), Some("fmp4"), "{case}");
        assert!(!args.contains(&"mpegts_copyts=1"), "{case}");
        if video_mode == "copy" {
            assert_eq!(value_after("-tag:v"), Some("hvc1"));
            assert_eq!(value_after("-c:a"), Some("copy"));
        } else {
            assert_eq!(value_after("-c:a"), Some("aac"));
            assert_eq!(value_after("-ac"), Some("2"));
        }
        let cap = response.url.split('/').nth(3).unwrap();
        assert!(response.url.ends_with("master.m3u8"), "{case}");
        let master = manager.serve(&response.id, cap, "master.m3u8").await.unwrap();
        let master = axum::body::to_bytes(master.into_body(), 1024 * 1024).await.unwrap();
        assert!(String::from_utf8_lossy(&master).contains("index_vtt.m3u8"));
        let index = manager.serve(&response.id, cap, "index.m3u8").await.unwrap();
        let index = axum::body::to_bytes(index.into_body(), 1024 * 1024).await.unwrap();
        let index = String::from_utf8_lossy(&index).into_owned();
        assert!(index.contains("#EXT-X-MAP:URI=\"init.mp4\""), "{case}: {index}");
        assert!(index.contains(".m4s"), "{case}: {index}");
        let mut vtt = String::new();
        for _ in 0..100 {
            let playlist = manager.serve(&response.id, cap, "index_vtt.m3u8").await.unwrap();
            let playlist = axum::body::to_bytes(playlist.into_body(), 1024 * 1024)
                .await
                .unwrap();
            vtt.clear();
            for file in String::from_utf8_lossy(&playlist)
                .lines()
                .filter(|line| line.ends_with(".vtt"))
            {
                let served = manager.serve(&response.id, cap, file).await.unwrap();
                let served = axum::body::to_bytes(served.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
                vtt.push_str(&String::from_utf8_lossy(&served));
            }
            if vtt.contains("Karaoke") {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
        assert!(vtt.contains("First line\nSecond line"), "{case}: {vtt}");
        assert!(vtt.contains("Karaoke"), "{case}: {vtt}");
        assert!(!vtt.contains("m 0 0 l"), "{case}: {vtt}");
        assert!(!vtt.contains("pos("), "{case}: {vtt}");
        manager.stop(&response.id).await;
    }
    server.abort();
}
