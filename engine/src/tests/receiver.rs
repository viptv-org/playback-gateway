use super::*;

#[cfg(unix)]
#[tokio::test]
async fn stereo_audio_policy_encodes_surround_without_encoding_compatible_video() {
    let root = tempfile::tempdir().unwrap();
    let manager = scripted_probe(root.path(), r#"printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360,"pix_fmt":"yuv420p","profile":"High","level":31,"avg_frame_rate":"24/1","r_frame_rate":"24/1","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"eac3","channels":6,"sample_rate":"48000"}],"format":{"format_name":"matroska","duration":"10"}}'"#);
    let mut caps = serde_json::to_value(Capabilities {
        receiver: Some(Receiver::default()),
        direct_audio_codecs: Some(names(&["aac", "eac3"])),
        ..Capabilities::default()
    }).unwrap();
    caps["stereo_aac"] = true.into();
    let prepared = manager.prepare_with_selection(
        "https://fixture.invalid/source".into(), HashMap::new(), 0.0,
        Some(serde_json::from_value(caps).unwrap()), false, false, None,
        TrackSelection::default(),
    ).await.unwrap();
    let plan = prepared.plan.as_ref().unwrap();
    assert_eq!(plan.video_mode, "copy");
    assert_eq!(plan.audio_mode, "encode");
    assert_eq!(plan.audio_codec.as_deref(), Some("aac"));
    drop(prepared);
    manager.shutdown().await;
}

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

fn h264(width: u32, height: u32, level: u32) -> serde_json::Value {
    serde_json::json!({"index":0,"codec_type":"video","codec_name":"h264","width":width,"height":height,
        "pix_fmt":"yuv420p","profile":"High","level":level,"field_order":"progressive",
        "avg_frame_rate":"24000/1001","r_frame_rate":"24000/1001"})
}

fn video_limit(
    codec: &str,
    max_width: Option<u32>,
    max_height: u32,
    ten_bit: bool,
    hdr: bool,
) -> ReceiverVideo {
    ReceiverVideo {
        codec: codec.into(),
        max_width,
        max_height,
        ten_bit,
        hdr,
        hdr_formats: Vec::new(),
        max_level: None,
    }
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
        video: Vec::new(),
        demuxed_audio: false,
        hls_ts_only: false,
        eac3_channels: None,
    };
    let hdr = Receiver {
        ten_bit: true,
        hdr: true,
        video: Vec::new(),
        demuxed_audio: false,
        hls_ts_only: false,
        eac3_channels: None,
    };
    let audio = serde_json::json!({"codec_type":"audio","codec_name":"dts","channels":6});
    let hevc_receiver = names(&["h264", "hevc"]);
    let h264_receiver = names(&["h264"]);
    for (video, receiver, declared, width, height, copy) in [
        (hevc("yuv420p", None), &sdr, &hevc_receiver, 3840, 2160, true),
        (hevc("yuv420p", None), &sdr, &h264_receiver, 3840, 2160, false),
        (hevc("yuv420p", None), &sdr, &hevc_receiver, 1920, 1080, false),
        (hevc("yuv420p10le", None), &sdr, &hevc_receiver, 3840, 2160, false),
        (hevc("yuv420p10le", None), &ten_bit, &hevc_receiver, 3840, 2160, true),
        (hevc("yuv420p10le", Some("smpte2084")), &ten_bit, &hevc_receiver, 3840, 2160, false),
        (hevc("yuv420p10le", Some("smpte2084")), &hdr, &hevc_receiver, 3840, 2160, true),
    ] {
        let probe = probe(video, audio.clone());
        assert_eq!(
            probe.receiver_video(receiver, declared, width, height),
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
    let stereo_receiver = Receiver::default();
    let eight_channel_receiver = Receiver {
        eac3_channels: Some(8),
        ..Receiver::default()
    };
    for (codec, channels, receiver, declared, copy) in [
        ("ac3", 6, &stereo_receiver, names(&["aac", "ac3"]), true),
        ("ac3", 6, &stereo_receiver, names(&["aac"]), false),
        ("eac3", 8, &stereo_receiver, names(&["aac", "eac3"]), false),
        ("eac3", 8, &eight_channel_receiver, names(&["aac", "eac3"]), true),
        ("eac3", 6, &stereo_receiver, names(&["aac", "eac3"]), true),
        ("eac3", 8, &eight_channel_receiver, names(&["aac", "ac3"]), false),
        (
            "dts",
            6,
            &stereo_receiver,
            names(&["aac", "ac3", "dts"]),
            false,
        ),
        (
            "truehd",
            8,
            &stereo_receiver,
            names(&["aac", "ac3", "eac3"]),
            false,
        ),
    ] {
        let probe = probe(
            video.clone(),
            serde_json::json!({"codec_type":"audio","codec_name":codec,"channels":channels}),
        );
        assert_eq!(
            probe.receiver_audio(probe.streams.get(1), &declared, receiver),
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
fn per_codec_limits_gate_each_codec_by_its_own_size_bit_depth_and_hdr() {
    let audio = serde_json::json!({"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2});
    let mixed = Receiver {
        ten_bit: true,
        hdr: true,
        video: vec![
            video_limit("h264", Some(1920), 1080, false, false),
            video_limit("hevc", Some(3840), 2160, true, true),
        ],
        demuxed_audio: false,
        hls_ts_only: false,
        eac3_channels: None,
    };
    let declared = names(&["h264", "hevc", "vp9"]);
    assert!(!probe(h264(3840, 2160, 51), audio.clone()).receiver_h264(&mixed, 3840, 2160));
    assert!(probe(h264(1920, 1080, 41), audio.clone()).receiver_h264(&mixed, 3840, 2160));
    assert!(probe(hevc("yuv420p10le", Some("smpte2084")), audio.clone()).receiver_video(&mixed, &declared, 3840, 2160));
    assert!(probe(hevc("yuv420p", None), audio.clone()).receiver_video(&mixed, &declared, 3840, 2160));
    let vp9_1080 = serde_json::json!({"codec_type":"video","codec_name":"vp9","profile":"Profile 0",
        "width":1920,"height":1080,"pix_fmt":"yuv420p","avg_frame_rate":"25/1","r_frame_rate":"25/1"});
    assert!(!probe(vp9_1080, audio.clone()).receiver_video(&mixed, &declared, 3840, 2160));

    let per_codec_hdr = Receiver {
        ten_bit: true,
        hdr: true,
        video: vec![
            video_limit("h264", Some(1920), 1080, false, false),
            video_limit("hevc", Some(3840), 2160, false, false),
            video_limit("vp9", Some(3840), 2160, true, true),
        ],
        demuxed_audio: false,
        hls_ts_only: false,
        eac3_channels: None,
    };
    assert!(probe(hevc("yuv420p", None), audio.clone()).receiver_video(&per_codec_hdr, &declared, 3840, 2160));
    assert!(!probe(hevc("yuv420p10le", None), audio.clone()).receiver_video(&per_codec_hdr, &declared, 3840, 2160));
    assert!(!probe(hevc("yuv420p10le", Some("smpte2084")), audio.clone()).receiver_video(&per_codec_hdr, &declared, 3840, 2160));
    let vp9_hdr = serde_json::json!({"codec_type":"video","codec_name":"vp9","profile":"Profile 2",
        "width":3840,"height":2160,"pix_fmt":"yuv420p10le","color_transfer":"smpte2084",
        "avg_frame_rate":"24000/1001","r_frame_rate":"24000/1001"});
    assert!(probe(vp9_hdr, audio.clone()).receiver_video(&per_codec_hdr, &declared, 3840, 2160));

    let sdr_10bit_hevc = Receiver {
        ten_bit: true,
        hdr: true,
        video: vec![
            video_limit("h264", None, 1080, false, false),
            video_limit("H265", None, 2160, true, false),
        ],
        demuxed_audio: false,
        hls_ts_only: false,
        eac3_channels: None,
    };
    assert!(probe(hevc("yuv420p10le", None), audio.clone()).receiver_video(&sdr_10bit_hevc, &declared, 3840, 2160));
    assert!(!probe(hevc("yuv420p10le", Some("smpte2084")), audio.clone()).receiver_video(&sdr_10bit_hevc, &declared, 3840, 2160));
    assert!(probe(h264(1920, 1080, 41), audio.clone()).receiver_h264(&sdr_10bit_hevc, 3840, 2160));
    assert!(!probe(h264(2560, 1080, 50), audio.clone()).receiver_h264(&sdr_10bit_hevc, 3840, 2160));

    let flat = Receiver {
        ten_bit: true,
        hdr: true,
        video: Vec::new(),
        demuxed_audio: false,
        hls_ts_only: false,
        eac3_channels: None,
    };
    assert!(!probe(h264(3840, 2160, 51), audio.clone()).receiver_h264(&flat, 3840, 2160));
    assert!(probe(h264(1920, 1080, 41), audio.clone()).receiver_h264(&flat, 3840, 2160));
    assert!(probe(hevc("yuv420p10le", Some("smpte2084")), audio).receiver_video(&flat, &declared, 3840, 2160));
}

#[test]
fn direct_format_respects_receiver_per_codec_limits() {
    let audio = serde_json::json!({"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2});
    let selection = TrackSelection::default();
    let base_caps = Capabilities {
        direct_play: true,
        hevc: true,
        hevc_sdr: true,
        max_width: 3840,
        max_height: 2160,
        direct_video_codecs: Some(names(&["h264", "hevc"])),
        direct_audio_codecs: Some(names(&["aac"])),
        receiver: Some(Receiver {
            ten_bit: true,
            hdr: true,
            video: vec![
                video_limit("h264", Some(1920), 1080, false, false),
                video_limit("hevc", Some(3840), 2160, true, true),
            ],
            demuxed_audio: false,
            hls_ts_only: false,
            eac3_channels: None,
        }),
        ..Capabilities::default()
    };

    for format in ["mov,mp4", "hls"] {
        let mut h264_4k = probe(h264(3840, 2160, 51), audio.clone());
        h264_4k.format["format_name"] = serde_json::json!(format);
        assert_eq!(
            direct_format(&h264_4k, &base_caps, h264_4k.streams.get(1), &selection),
            None,
            "{format}"
        );
        let mut h264_1080 = probe(h264(1920, 1080, 41), audio.clone());
        h264_1080.format["format_name"] = serde_json::json!(format);
        assert_eq!(
            direct_format(&h264_1080, &base_caps, h264_1080.streams.get(1), &selection),
            Some(if format == "hls" { "hls" } else { "mp4" }),
            "{format}"
        );
    }

    let mut hevc_4k_mp4 = probe(hevc("yuv420p", None), audio.clone());
    hevc_4k_mp4.streams[0].level = Some(150);
    hevc_4k_mp4.format["format_name"] = serde_json::json!("mov,mp4");
    assert_eq!(
        direct_format(&hevc_4k_mp4, &base_caps, hevc_4k_mp4.streams.get(1), &selection),
        Some("mp4")
    );
    let hevc_1080_caps = Capabilities {
        receiver: Some(Receiver {
            ten_bit: false,
            hdr: false,
            video: vec![
                video_limit("h264", Some(3840), 2160, false, false),
                video_limit("hevc", Some(1920), 1080, false, false),
            ],
            demuxed_audio: false,
            hls_ts_only: false,
            eac3_channels: None,
        }),
        ..base_caps.clone()
    };
    assert_eq!(
        direct_format(&hevc_4k_mp4, &hevc_1080_caps, hevc_4k_mp4.streams.get(1), &selection),
        None
    );

    let flat_caps = Capabilities {
        receiver: Some(Receiver {
            ten_bit: true,
            hdr: true,
            video: Vec::new(),
            demuxed_audio: false,
            hls_ts_only: false,
            eac3_channels: None,
        }),
        ..base_caps
    };
    let mut h264_4k_mp4 = probe(h264(3840, 2160, 51), audio.clone());
    h264_4k_mp4.format["format_name"] = serde_json::json!("mov,mp4");
    assert_eq!(
        direct_format(&h264_4k_mp4, &flat_caps, h264_4k_mp4.streams.get(1), &selection),
        None
    );
    let mut h264_1080_mp4 = probe(h264(1920, 1080, 41), audio);
    h264_1080_mp4.format["format_name"] = serde_json::json!("mov,mp4");
    assert_eq!(
        direct_format(&h264_1080_mp4, &flat_caps, h264_1080_mp4.streams.get(1), &selection),
        Some("mp4")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn dolby_vision_profile_5_is_refused_without_dv_receiver_and_copied_without_hvc1_tag() {
    let audio = serde_json::json!({"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2});
    let dv5_video = serde_json::json!({
        "index": 0, "codec_type": "video", "codec_name": "hevc",
        "width": 3840, "height": 2160, "pix_fmt": "yuv420p10le",
        "profile": "Main 10", "level": 153,
        "avg_frame_rate": "24000/1001", "r_frame_rate": "24000/1001",
        "field_order": "progressive",
        "side_data_list": [{"side_data_type": "DOVI configuration record", "dv_profile": 5, "dv_bl_signal_compatibility_id": 0}]
    });
    let dv81_video = serde_json::json!({
        "index": 0, "codec_type": "video", "codec_name": "hevc",
        "width": 3840, "height": 2160, "pix_fmt": "yuv420p10le",
        "profile": "Main 10", "level": 153, "color_transfer": "smpte2084",
        "avg_frame_rate": "24000/1001", "r_frame_rate": "24000/1001",
        "field_order": "progressive",
        "side_data_list": [{"side_data_type": "DOVI configuration record", "dv_profile": 8, "dv_bl_signal_compatibility_id": 1}]
    });

    let hdr10_only_receiver = Receiver {
        ten_bit: true,
        hdr: false,
        video: vec![ReceiverVideo {
            codec: "hevc".into(),
            max_width: Some(3840),
            max_height: 2160,
            ten_bit: true,
            hdr: false,
            hdr_formats: names(&["hdr10", "hlg"]),
            max_level: Some(153),
        }],
        demuxed_audio: false,
        hls_ts_only: false,
        eac3_channels: None,
    };
    let dv_receiver = Receiver {
        ten_bit: true,
        hdr: false,
        video: vec![ReceiverVideo {
            codec: "hevc".into(),
            max_width: Some(3840),
            max_height: 2160,
            ten_bit: true,
            hdr: false,
            hdr_formats: names(&["hdr10", "dolby_vision"]),
            max_level: Some(153),
        }],
        demuxed_audio: false,
        hls_ts_only: false,
        eac3_channels: None,
    };

    // 1. DV Profile 5 without a Dolby Vision receiver must fail with a clear error instead of tone-mapping.
    for receiver in [
        None,
        Some(hdr10_only_receiver.clone()),
        Some(Receiver { ten_bit: true, hdr: true, video: Vec::new(), demuxed_audio: false, hls_ts_only: false, eac3_channels: None }),
    ] {
        let root = tempfile::tempdir().unwrap();
        let facts = serde_json::json!({
            "streams": [dv5_video.clone(), audio.clone()],
            "format": {"duration": "180", "format_name": "matroska,webm"}
        });
        let manager = scripted_probe(root.path(), &format!("printf '%s' '{facts}'"));
        let caps = Capabilities {
            direct_play: true,
            direct_mp4: Some(false),
            direct_hls: Some(true),
            max_width: 3840,
            max_height: 2160,
            hevc: true,
            hevc_sdr: true,
            direct_video_codecs: Some(names(&["h264", "hevc"])),
            direct_audio_codecs: Some(names(&["aac"])),
            receiver,
            ..Capabilities::default()
        };
        let error = match manager
            .prepare_with_selection(
                "https://fixture.invalid/dv5.mkv".into(),
                HashMap::new(),
                0.0,
                Some(caps),
                false,
                false,
                None,
                TrackSelection::default(),
            )
            .await
        {
            Ok(_) => panic!("DV Profile 5 without DV receiver must be rejected"),
            Err(error) => error,
        };
        assert_eq!(
            error,
            "Dolby Vision Profile 5 requires a Dolby Vision display; select an HDR10 or SDR source"
        );
    }

    // 2. DV Profile 5 with a DV receiver copies into fMP4 HLS without forcing `-tag:v hvc1`;
    //    DV Profile 8.1 with an HDR10-only receiver copies into fMP4 HLS WITH `-tag:v hvc1`.
    for (case, video, receiver, expect_hvc1_tag) in [
        ("dv5-copies-without-hvc1", dv5_video, dv_receiver, false),
        ("dv81-copies-with-hvc1", dv81_video, hdr10_only_receiver, true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let facts = serde_json::json!({
            "streams": [video, audio.clone()],
            "format": {"duration": "180", "format_name": "matroska,webm"}
        });
        let probe_bin = root.path().join("probe");
        crate::scripts::install_script(&probe_bin, format!("#!/bin/sh\nprintf '%s' '{facts}'\n"));
        let args_file = root.path().join("ffmpeg.args");
        let ffmpeg_bin = root.path().join("ffmpeg");
        crate::scripts::install_script(
            &ffmpeg_bin,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
for last do :; done
dir=${{last%/*}}
printf 'init' > "$dir/init.mp4"
printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI="init.mp4"\n' > "$last.tmp"
for n in 000000000 000000001 000000002; do
    printf 'fixture' > "$dir/segment-$n.m4s"
    printf '#EXTINF:2,\nsegment-%s.m4s\n' "$n" >> "$last.tmp"
done
mv "$last.tmp" "$last"
exec sleep 30
"#,
                args_file.display()
            ),
        );
        let manager = PlaybackManager::new(Config {
            ffmpeg: ffmpeg_bin,
            ffprobe: probe_bin,
            root: root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        });
        let caps = Capabilities {
            direct_play: true,
            direct_mp4: Some(false),
            direct_hls: Some(true),
            max_width: 3840,
            max_height: 2160,
            hevc: true,
            hevc_sdr: true,
            direct_video_codecs: Some(names(&["h264", "hevc"])),
            direct_audio_codecs: Some(names(&["aac"])),
            receiver: Some(receiver),
            ..Capabilities::default()
        };
        let response = manager
            .start_with_selection(
                format!("https://fixture.invalid/{case}.mkv"),
                HashMap::new(),
                0.0,
                Some(caps),
                false,
                false,
                None,
                TrackSelection::default(),
            )
            .await
            .unwrap();
        assert_eq!(response.video_mode, "copy", "{case}");
        let args = std::fs::read_to_string(&args_file).unwrap();
        assert!(args.contains("-c:v\ncopy\n"), "{case}: {args}");
        assert_eq!(
            args.contains("-tag:v\nhvc1\n"),
            expect_hvc1_tag,
            "{case}: {args}"
        );
        manager.stop(&response.id).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cast_receiver_plans_output_against_each_codecs_own_limit() {
    let audio = serde_json::json!({"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2});
    let subtitle = serde_json::json!({"index":2,"codec_type":"subtitle","codec_name":"subrip","tags":{"language":"eng"}});
    let receiver_1080_h264_4k_hevc = Receiver {
        ten_bit: true,
        hdr: true,
        video: vec![
            video_limit("h264", Some(1920), 1080, false, false),
            video_limit("hevc", Some(3840), 2160, true, true),
        ],
        demuxed_audio: false,
        hls_ts_only: false,
        eac3_channels: None,
    };
    let receiver_720_h264_4k_hevc_8bit = Receiver {
        ten_bit: false,
        hdr: false,
        video: vec![
            video_limit("h264", Some(1280), 720, false, false),
            video_limit("hevc", Some(3840), 2160, false, false),
        ],
        demuxed_audio: false,
        hls_ts_only: false,
        eac3_channels: None,
    };
    let receiver_flat_4k = Receiver {
        ten_bit: true,
        hdr: true,
        video: Vec::new(),
        demuxed_audio: false,
        hls_ts_only: false,
        eac3_channels: None,
    };
    let mut hevc_4k_hdr = hevc("yuv420p10le", Some("smpte2084"));
    hevc_4k_hdr["index"] = serde_json::json!(0);
    let mut hevc_4k_10bit_sdr = hevc("yuv420p10le", None);
    hevc_4k_10bit_sdr["index"] = serde_json::json!(0);
    let mut hevc_4k_8bit_sdr = hevc("yuv420p", None);
    hevc_4k_8bit_sdr["index"] = serde_json::json!(0);

    for (case, video, receiver, live, subtitle_index, mode, codec, dims, seg_prefix) in [
        (
            "4k-h264-on-1080p-h264-4k-hevc-encodes-1080p",
            h264(3840, 2160, 51),
            receiver_1080_h264_4k_hevc.clone(),
            false,
            None,
            "encode",
            "h264",
            (1920, 1080),
            "fmp4:",
        ),
        (
            "1080p-h264-on-1080p-h264-4k-hevc-copies",
            h264(1920, 1080, 41),
            receiver_1080_h264_4k_hevc.clone(),
            false,
            None,
            "copy",
            "h264",
            (1920, 1080),
            "fmp4:",
        ),
        (
            "4k-hevc-hdr-on-1080p-h264-4k-hevc-copies",
            hevc_4k_hdr.clone(),
            receiver_1080_h264_4k_hevc.clone(),
            false,
            None,
            "copy",
            "hevc",
            (3840, 2160),
            "fmp4:",
        ),
        (
            "4k-h264-on-720p-h264-4k-hevc-scales-to-720p",
            h264(3840, 2160, 51),
            receiver_720_h264_4k_hevc_8bit.clone(),
            false,
            None,
            "encode",
            "h264",
            (1280, 720),
            "fmp4:",
        ),
        (
            "4k-hevc-10bit-on-8bit-hevc-encodes-to-h264-720p",
            hevc_4k_10bit_sdr,
            receiver_720_h264_4k_hevc_8bit.clone(),
            false,
            None,
            "encode",
            "h264",
            (1280, 720),
            "fmp4:",
        ),
        (
            "4k-hevc-8bit-on-720p-h264-4k-hevc-copies",
            hevc_4k_8bit_sdr,
            receiver_720_h264_4k_hevc_8bit,
            false,
            None,
            "copy",
            "hevc",
            (3840, 2160),
            "fmp4:",
        ),
        (
            "4k-h264-level-51-on-flat-receiver-encodes-1080p",
            h264(3840, 2160, 51),
            receiver_flat_4k.clone(),
            false,
            None,
            "encode",
            "h264",
            (1920, 1080),
            "fmp4:",
        ),
        (
            "1080p-h264-level-41-on-flat-receiver-copies",
            h264(1920, 1080, 41),
            receiver_flat_4k,
            false,
            None,
            "copy",
            "h264",
            (1920, 1080),
            "fmp4:",
        ),
        (
            "live-subtitle-4k-h264-on-1080p-h264-encodes-mpegts",
            h264(3840, 2160, 51),
            receiver_1080_h264_4k_hevc.clone(),
            true,
            Some(2),
            "encode",
            "h264",
            (1920, 1080),
            "mpegts:",
        ),
        (
            "live-subtitle-1080p-h264-on-1080p-h264-copies-mpegts",
            h264(1920, 1080, 41),
            receiver_1080_h264_4k_hevc,
            true,
            Some(2),
            "copy",
            "h264",
            (1920, 1080),
            "mpegts:",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut streams = vec![video, audio.clone()];
        if subtitle_index.is_some() {
            streams.push(subtitle.clone());
        }
        let facts = serde_json::json!({
            "streams": streams,
            "format": {"duration": "180", "format_name": "matroska,webm"}
        });
        let manager = scripted_probe(root.path(), &format!("printf '%s' '{facts}'"));
        let caps = Capabilities {
            direct_play: true,
            direct_mp4: Some(false),
            direct_hls: Some(true),
            max_width: 3840,
            max_height: 2160,
            hevc: true,
            hevc_sdr: true,
            direct_video_codecs: Some(names(&["h264", "hevc"])),
            direct_audio_codecs: Some(names(&["aac"])),
            receiver: Some(receiver),
            ..Capabilities::default()
        };
        let prepared = manager
            .prepare_with_selection(
                "https://fixture.invalid/cast.mkv".into(),
                HashMap::new(),
                0.0,
                Some(caps),
                false,
                live,
                None,
                TrackSelection {
                    subtitle_track_index: subtitle_index,
                    ..TrackSelection::default()
                },
            )
            .await
            .unwrap();
        let plan = prepared.plan.as_ref().unwrap();
        assert_eq!(plan.video_mode, mode, "{case}");
        assert_eq!(plan.video_codec, codec, "{case}");
        assert_eq!((plan.width, plan.height), dims, "{case}");
        assert!(
            plan.segmentation.starts_with(seg_prefix),
            "{case}: {}",
            plan.segmentation
        );
        drop(prepared);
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
                video: Vec::new(),
                demuxed_audio: false,
                hls_ts_only: false,
                eac3_channels: None,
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
        crate::scripts::install_script(
            &wrapper,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nexec \"{}\" \"$@\"\n",
                arguments.display(),
                ffmpeg.display()
            ),
        );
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

#[tokio::test]
#[ignore = "requires real FFmpeg/libx264 and ffprobe binaries"]
async fn receiver_copy_seek_keeps_audio_synced_from_segment_zero() {
    let ffmpeg = PathBuf::from(
        std::env::var("PLAYBACK_TEST_FFMPEG").unwrap_or_else(|_| "/usr/bin/ffmpeg".into()),
    );
    let ffprobe = PathBuf::from(
        std::env::var("PLAYBACK_TEST_FFPROBE").unwrap_or_else(|_| "/usr/bin/ffprobe".into()),
    );
    if !ffmpeg.exists() || !ffprobe.exists() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("seek_ac3.mkv");
    // 25s H.264 + AC3 MKV with 5s GOPs (-g 120 @ 24fps): seeking to 14.0s lands on the 10.0s keyframe
    // (4.0s before the target). Without -noaccurate_seek, copied video starts at 10.0s while AAC audio
    // discards 4.0s and starts silent in segment 2 with a 4.0s A/V desync.
    let status = Command::new(&ffmpeg)
        .args([
            "-v", "error", "-y",
            "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=24",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
            "-t", "25",
            "-c:v", "libx264", "-preset", "ultrafast",
            "-g", "120", "-keyint_min", "120", "-sc_threshold", "0",
            "-c:a", "ac3", "-ac", "2",
        ])
        .arg(&file)
        .status()
        .await
        .unwrap();
    assert!(status.success());

    let bytes = tokio::fs::read(&file).await.unwrap();
    let router = axum::Router::new().route(
        "/seek_ac3.mkv",
        axum::routing::get(move |headers: axum::http::HeaderMap| {
            let bytes = bytes.clone();
            async move {
                if let Some(range) = headers.get(axum::http::header::RANGE).and_then(|v| v.to_str().ok()) {
                    if let Some(spec) = range.strip_prefix("bytes=") {
                        let (a, b) = spec.split_once('-').unwrap_or(("0", ""));
                        let start: usize = a.parse().unwrap_or(0);
                        let end: usize = b.parse().unwrap_or(bytes.len().saturating_sub(1)).min(bytes.len().saturating_sub(1));
                        if start <= end && start < bytes.len() {
                            return axum::response::Response::builder()
                                .status(axum::http::StatusCode::PARTIAL_CONTENT)
                                .header(axum::http::header::ACCEPT_RANGES, "bytes")
                                .header(axum::http::header::CONTENT_RANGE, format!("bytes {start}-{end}/{}", bytes.len()))
                                .body(axum::body::Body::from(bytes[start..=end].to_vec()))
                                .unwrap();
                        }
                    }
                }
                axum::response::Response::builder()
                    .status(axum::http::StatusCode::OK)
                    .header(axum::http::header::ACCEPT_RANGES, "bytes")
                    .header(axum::http::header::CONTENT_LENGTH, bytes.len())
                    .body(axum::body::Body::from(bytes))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/seek_ac3.mkv", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let manager = PlaybackManager::new(Config {
        ffmpeg: ffmpeg.clone(),
        ffprobe: ffprobe.clone(),
        root: root.path().join("media"),
        max_sessions: 1,
        ttl: Duration::from_secs(60),
    });
    let caps = Capabilities {
        direct_play: false,
        max_width: 1920,
        max_height: 1080,
        direct_video_codecs: Some(names(&["h264"])),
        direct_audio_codecs: Some(names(&["aac"])),
        receiver: Some(Receiver {
            ten_bit: false,
            hdr: false,
            video: vec![video_limit("h264", Some(1920), 1080, false, false)],
            demuxed_audio: false,
            hls_ts_only: false,
            eac3_channels: None,
        }),
        ..Capabilities::default()
    };
    let response = manager
        .start(url, HashMap::new(), 14.0, Some(caps), false)
        .await
        .unwrap();
    assert_eq!(response.video_mode, "copy");
    assert_eq!(response.audio_mode, "encode");
    assert!(
        response.position >= 9.5 && response.position <= 10.5,
        "expected landed keyframe near 10.0s, got {}",
        response.position
    );

    let cap = response.url.split('/').nth(3).unwrap();
    // Wait until at least 4 segments exist
    let mut segs = Vec::new();
    for _ in 0..50 {
        let idx = manager.serve(&response.id, cap, "index.m3u8").await.unwrap();
        let bytes = axum::body::to_bytes(idx.into_body(), 1024 * 1024).await.unwrap();
        segs = String::from_utf8_lossy(&bytes)
            .lines()
            .filter(|l| l.ends_with(".m4s"))
            .map(str::to_owned)
            .collect();
        if segs.len() >= 4 {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert!(segs.len() >= 4, "expected >=4 segments, got {:?}", segs);
    let init = manager.serve(&response.id, cap, "init.mp4").await.unwrap();
    let init_bytes = axum::body::to_bytes(init.into_body(), 1024 * 1024).await.unwrap();

    for (i, seg_name) in segs.iter().take(4).enumerate() {
        let seg = manager.serve(&response.id, cap, seg_name).await.unwrap();
        let seg_bytes = axum::body::to_bytes(seg.into_body(), 4 * 1024 * 1024).await.unwrap();
        let combined = root.path().join(format!("check_{i}.mp4"));
        let mut buf = Vec::with_capacity(init_bytes.len() + seg_bytes.len());
        buf.extend_from_slice(&init_bytes);
        buf.extend_from_slice(&seg_bytes);
        tokio::fs::write(&combined, &buf).await.unwrap();

        let out = Command::new(&ffprobe)
            .args([
                "-v", "error",
                "-show_entries", "stream=codec_type,start_time,nb_read_packets",
                "-count_packets", "-of", "json",
            ])
            .arg(&combined)
            .output()
            .await
            .unwrap();
        assert!(out.status.success());
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let streams = parsed["streams"].as_array().unwrap();
        let v = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
        let a = streams.iter().find(|s| s["codec_type"] == "audio").unwrap();
        let vp: u64 = v["nb_read_packets"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
        let ap: u64 = a["nb_read_packets"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
        let vs: f64 = v["start_time"].as_str().unwrap().parse().unwrap();
        let as_: f64 = a["start_time"].as_str().unwrap().parse().unwrap();
        assert!(vp > 0, "seg {i} missing video packets");
        assert!(ap > 0, "seg {i} missing audio packets (silent start!)");
        let skew = (vs - as_).abs();
        assert!(
            skew < 0.15,
            "seg {i} A/V skew too high: video={vs} audio={as_} diff={skew:.3}s"
        );
    }

    manager.stop(&response.id).await;
    server.abort();
}

#[test]
fn direct_mp4_allows_receiver_hdr_hevc_ac3_multi_audio_and_unmatched_subtitle_preference() {
    let hdr_receiver = Capabilities {
        direct_play: true,
        direct_mp4: Some(true),
        direct_hls: Some(false),
        hevc: true,
        hevc_sdr: true,
        max_width: 3840,
        max_height: 2160,
        direct_video_codecs: Some(names(&["h264", "hevc"])),
        direct_audio_codecs: Some(names(&["aac", "ac3", "eac3"])),
        receiver: Some(Receiver {
            ten_bit: true,
            hdr: true,
            video: vec![
                video_limit("h264", Some(1920), 1080, false, false),
                ReceiverVideo {
                    codec: "hevc".into(),
                    max_width: Some(3840),
                    max_height: 2160,
                    ten_bit: true,
                    hdr: true,
                    hdr_formats: vec!["hdr10".into(), "hlg".into()],
                    max_level: Some(153),
                },
            ],
            demuxed_audio: false,
            hls_ts_only: false,
            eac3_channels: None,
        }),
        ..Capabilities::default()
    };

    // 4K 10-bit HEVC HDR10 MP4 with EAC3 5.1 proxies directly even when preferred_subtitle_language
    // is populated on the user profile, as long as no matching embedded text subtitle exists.
    let mut hdr_eac3_mp4: Probe = serde_json::from_value(serde_json::json!({
        "streams": [
            hevc("yuv420p10le", Some("smpte2084")),
            {"index": 1, "codec_type": "audio", "codec_name": "eac3", "channels": 6, "tags": {"language": "eng"}}
        ],
        "format": {"format_name": "mov,mp4,m4a,3gp,3g2,mj2"}
    }))
    .unwrap();
    let pref_en_subs = TrackSelection {
        preferred_subtitle_language: Some("en".into()),
        ..Default::default()
    };
    assert_eq!(
        direct_format(&hdr_eac3_mp4, &hdr_receiver, hdr_eac3_mp4.streams.get(1), &pref_en_subs),
        Some("mp4")
    );

    hdr_eac3_mp4.streams.push(serde_json::from_value(serde_json::json!({
        "index": 2, "codec_type": "subtitle", "codec_name": "mov_text", "tags": {"language": "eng"}
    })).unwrap());
    assert_eq!(
        direct_format(&hdr_eac3_mp4, &hdr_receiver, hdr_eac3_mp4.streams.get(1), &pref_en_subs),
        None
    );
    assert_eq!(
        direct_format(
            &hdr_eac3_mp4,
            &hdr_receiver,
            hdr_eac3_mp4.streams.get(1),
            &TrackSelection {
                subtitle_track_index: Some(2),
                ..Default::default()
            }
        ),
        None
    );
    let mut non_native_mp4 = hdr_receiver.clone();
    non_native_mp4.direct_hls = Some(true);
    assert_eq!(
        direct_format(&hdr_eac3_mp4, &non_native_mp4, hdr_eac3_mp4.streams.get(1), &pref_en_subs),
        None
    );

    // 1080p H.264 + 6-channel AAC-LC MP4 proxies directly under NativeMp4 (5.1 AAC in MP4),
    // while direct HLS continues requiring stereo <= 2ch AAC.
    let aac51_mp4: Probe = serde_json::from_value(serde_json::json!({
        "streams": [
            {
                "index": 0, "codec_type": "video", "codec_name": "h264",
                "width": 1920, "height": 1080, "pix_fmt": "yuv420p",
                "profile": "High", "level": 41,
                "avg_frame_rate": "24000/1001", "r_frame_rate": "24000/1001",
                "field_order": "progressive"
            },
            {"index": 1, "codec_type": "audio", "codec_name": "aac", "profile": "LC", "channels": 6}
        ],
        "format": {"format_name": "mov,mp4,m4a,3gp,3g2,mj2"}
    }))
    .unwrap();
    let tv_1080p_mp4 = Capabilities {
        h264: true,
        aac: true,
        max_width: 1920,
        max_height: 1080,
        direct_play: true,
        direct_mp4: Some(true),
        direct_hls: Some(false),
        direct_video_codecs: Some(vec!["h264".into()]),
        direct_audio_codecs: Some(vec!["aac".into()]),
        ..Capabilities::default()
    };
    assert_eq!(
        direct_format(&aac51_mp4, &tv_1080p_mp4, aac51_mp4.streams.get(1), &TrackSelection::default()),
        Some("mp4")
    );
    let mut aac51_hls = aac51_mp4.clone();
    aac51_hls.format["format_name"] = serde_json::json!("hls");
    let mut tv_1080p_hls = tv_1080p_mp4.clone();
    tv_1080p_hls.direct_mp4 = Some(false);
    tv_1080p_hls.direct_hls = Some(true);
    assert_eq!(
        direct_format(&aac51_hls, &tv_1080p_hls, aac51_hls.streams.get(1), &TrackSelection::default()),
        None
    );

    // Multi-audio MP4 proxies directly when default selection picks the first non-commentary audio track,
    // and falls back to managed HLS when a secondary track or explicit audio_track_index is chosen.
    let multi_audio_mp4: Probe = serde_json::from_value(serde_json::json!({
        "streams": [
            hevc("yuv420p10le", Some("arib-std-b67")),
            {"index": 1, "codec_type": "audio", "codec_name": "ac3", "channels": 6, "tags": {"language": "eng"}},
            {"index": 2, "codec_type": "audio", "codec_name": "aac", "profile": "LC", "channels": 2, "tags": {"language": "spa"}}
        ],
        "format": {"format_name": "mov,mp4"}
    }))
    .unwrap();
    assert_eq!(
        direct_format(
            &multi_audio_mp4,
            &hdr_receiver,
            multi_audio_mp4.streams.get(1),
            &TrackSelection::default()
        ),
        Some("mp4")
    );
    assert_eq!(
        direct_format(
            &multi_audio_mp4,
            &hdr_receiver,
            multi_audio_mp4.streams.get(2),
            &TrackSelection::default()
        ),
        None
    );
    assert_eq!(
        direct_format(
            &multi_audio_mp4,
            &hdr_receiver,
            multi_audio_mp4.streams.get(1),
            &TrackSelection {
                audio_track_index: Some(1),
                ..Default::default()
            }
        ),
        None
    );

    // Receivers without Dolby Vision still reject DV Profile 5 MP4.
    let mut dv5_mp4 = probe(
        serde_json::json!({
            "index": 0, "codec_type": "video", "codec_name": "hevc",
            "width": 3840, "height": 2160, "pix_fmt": "yuv420p10le",
            "profile": "Main 10", "level": 153,
            "avg_frame_rate": "24000/1001", "r_frame_rate": "24000/1001",
            "field_order": "progressive",
            "side_data_list": [{"side_data_type": "DOVI configuration record", "dv_profile": 5, "dv_bl_signal_compatibility_id": 0}]
        }),
        serde_json::json!({"index": 1, "codec_type": "audio", "codec_name": "eac3", "channels": 6}),
    );
    dv5_mp4.format["format_name"] = serde_json::json!("mov,mp4");
    assert_eq!(
        direct_format(&dv5_mp4, &hdr_receiver, dv5_mp4.streams.get(1), &TrackSelection::default()),
        None
    );
    // And HEVC HLS still never goes direct for receivers.
    let mut hevc_hdr_hls = hdr_eac3_mp4.clone();
    hevc_hdr_hls.streams.pop();
    hevc_hdr_hls.format["format_name"] = serde_json::json!("hls");
    let mut hls_receiver = hdr_receiver.clone();
    hls_receiver.direct_hls = Some(true);
    assert_eq!(
        direct_format(&hevc_hdr_hls, &hls_receiver, hevc_hdr_hls.streams.get(1), &TrackSelection::default()),
        None
    );

    // Explicit NativeMp4 (direct_mp4=Some(true), direct_hls=Some(false)) stays enabled
    // even when PLAYBACK_DIRECT_PLAY=0 is set in container env; HLS still honors it.
    assert!(crate::start::direct_play_allowed(&hdr_receiver, Some("0")));
    assert!(!crate::start::direct_play_allowed(&hls_receiver, Some("0")));
    assert!(crate::start::direct_play_allowed(&hls_receiver, None));
    let mut default_hls = hdr_receiver.clone();
    default_hls.direct_hls = None;
    assert!(!crate::start::direct_play_allowed(&default_hls, Some("0")));
}

#[tokio::test]
#[ignore = "requires real FFmpeg/libx264/E-AC-3 and ffprobe; loopback fixture only"]
async fn receiver_demuxed_audio_emits_separate_fmp4_renditions_subtitles_and_reclaims_prefix() {
    let ffmpeg = PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").unwrap());
    let ffprobe = PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").unwrap());

    let root = tempfile::tempdir().unwrap();
    let srt_path = root.path().join("subs.srt");
    tokio::fs::write(&srt_path, "1\n00:00:00,500 --> 00:00:05,000\nHello Roku\n")
        .await
        .unwrap();
    let src_path = root.path().join("sample.mkv");
    let status = Command::new(&ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=24:duration=6",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=6",
            "-i",
        ])
        .arg(&srt_path)
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "48",
            "-c:a",
            "eac3",
            "-ac",
            "6",
            "-ar",
            "48000",
            "-b:a",
            "384k",
            "-c:s",
            "srt",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:s:0",
            "language=eng",
        ])
        .arg(&src_path)
        .status()
        .await
        .unwrap();
    assert!(status.success());

    let bytes = tokio::fs::read(&src_path).await.unwrap();
    let router = axum::Router::new().route(
        "/sample.mkv",
        axum::routing::get({
            let bytes = bytes.clone();
            move |headers: axum::http::HeaderMap| {
                let bytes = bytes.clone();
                async move {
                    if let Some(range) = headers
                        .get(axum::http::header::RANGE)
                        .and_then(|v| v.to_str().ok())
                    {
                        if let Some(spec) = range.strip_prefix("bytes=") {
                            let (a, b) = spec.split_once('-').unwrap_or(("0", ""));
                            let start: usize = a.parse().unwrap_or(0);
                            let end: usize = b
                                .parse()
                                .unwrap_or(bytes.len().saturating_sub(1))
                                .min(bytes.len().saturating_sub(1));
                            if start <= end && start < bytes.len() {
                                return axum::response::Response::builder()
                                    .status(axum::http::StatusCode::PARTIAL_CONTENT)
                                    .header(axum::http::header::ACCEPT_RANGES, "bytes")
                                    .header(
                                        axum::http::header::CONTENT_RANGE,
                                        format!("bytes {start}-{end}/{}", bytes.len()),
                                    )
                                    .body(axum::body::Body::from(bytes[start..=end].to_vec()))
                                    .unwrap();
                            }
                        }
                    }
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::OK)
                        .header(axum::http::header::ACCEPT_RANGES, "bytes")
                        .header(axum::http::header::CONTENT_LENGTH, bytes.len())
                        .body(axum::body::Body::from(bytes))
                        .unwrap()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sample.mkv", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let manager = PlaybackManager::new(Config {
        ffmpeg: ffmpeg.clone(),
        ffprobe: ffprobe.clone(),
        root: root.path().join("media"),
        max_sessions: 3,
        ttl: Duration::from_secs(60),
    });

    let roku_caps = Capabilities {
        direct_play: false,
        max_width: 1920,
        max_height: 1080,
        direct_video_codecs: Some(names(&["h264"])),
        direct_audio_codecs: Some(names(&["aac", "eac3"])),
        receiver: Some(Receiver {
            ten_bit: false,
            hdr: false,
            video: vec![video_limit("h264", Some(1920), 1080, false, false)],
            demuxed_audio: true,
            hls_ts_only: false,
            eac3_channels: None,
        }),
        ..Capabilities::default()
    };

    // 1. Demuxed audio without subtitles -> master.m3u8 + separate video/audio fMP4 tracks.
    let prepared = manager
        .prepare_with_selection(
            url.clone(),
            HashMap::new(),
            0.0,
            Some(roku_caps.clone()),
            false,
            false,
            None,
            TrackSelection::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        prepared.plan.as_ref().unwrap().segmentation,
        "fmp4_demuxed:keyframes"
    );
    let response = prepared.start().await.unwrap();
    assert_eq!(response.video_mode, "copy");
    assert_eq!(response.audio_mode, "copy");
    assert!(response.url.ends_with("/master.m3u8"), "url={}", response.url);
    let cap = response.url.split('/').nth(3).unwrap();

    let master_res = manager.serve(&response.id, cap, "master.m3u8").await.unwrap();
    let master = String::from_utf8(
        axum::body::to_bytes(master_res.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(master.contains("#EXT-X-VERSION:7"), "{master}");
    assert!(
        master.contains("#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",DEFAULT=YES,AUTOSELECT=YES,LANGUAGE=\"eng\",CHANNELS=\"6\",URI=\"audio.m3u8\""),
        "{master}"
    );
    assert!(master.contains("RESOLUTION=640x360"), "{master}");
    assert!(master.contains("CODECS=\"avc1."), "{master}");
    assert!(master.contains(",ec-3\""), "{master}");
    assert!(master.contains("VIDEO-RANGE=SDR"), "{master}");
    assert!(master.contains("AUDIO=\"aud\""), "{master}");
    assert!(master.lines().any(|l| l == "index.m3u8"), "{master}");

    let idx_res = manager.serve(&response.id, cap, "index.m3u8").await.unwrap();
    let idx = String::from_utf8(
        axum::body::to_bytes(idx_res.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(idx.contains("#EXT-X-MAP:URI=\"init-index.mp4\""), "{idx}");
    let v_seg_name = idx
        .lines()
        .find(|l| l.starts_with("segment-index-") && l.ends_with(".m4s"))
        .unwrap()
        .to_owned();

    let aud_res = manager.serve(&response.id, cap, "audio.m3u8").await.unwrap();
    let aud = String::from_utf8(
        axum::body::to_bytes(aud_res.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(aud.contains("#EXT-X-MAP:URI=\"init-audio.mp4\""), "{aud}");
    let a_seg_name = aud
        .lines()
        .find(|l| l.starts_with("segment-audio-") && l.ends_with(".m4s"))
        .unwrap()
        .to_owned();

    // Probe video rendition -> video-only (0 audio streams)
    let v_init = axum::body::to_bytes(
        manager
            .serve(&response.id, cap, "init-index.mp4")
            .await
            .unwrap()
            .into_body(),
        1024 * 1024,
    )
    .await
    .unwrap();
    let v_seg = axum::body::to_bytes(
        manager
            .serve(&response.id, cap, &v_seg_name)
            .await
            .unwrap()
            .into_body(),
        4 * 1024 * 1024,
    )
    .await
    .unwrap();
    let v_combined = root.path().join("v_check.mp4");
    tokio::fs::write(&v_combined, [&v_init[..], &v_seg[..]].concat())
        .await
        .unwrap();
    let v_probe = Command::new(&ffprobe)
        .args(["-v", "error", "-show_entries", "stream=codec_type,codec_name", "-of", "json"])
        .arg(&v_combined)
        .output()
        .await
        .unwrap();
    let v_json: serde_json::Value = serde_json::from_slice(&v_probe.stdout).unwrap();
    let v_streams = v_json["streams"].as_array().unwrap();
    assert_eq!(v_streams.len(), 1, "video rendition must be video-only: {v_json}");
    assert_eq!(v_streams[0]["codec_type"], "video");

    // Probe audio rendition -> audio-only eac3 (0 video streams)
    let a_init = axum::body::to_bytes(
        manager
            .serve(&response.id, cap, "init-audio.mp4")
            .await
            .unwrap()
            .into_body(),
        1024 * 1024,
    )
    .await
    .unwrap();
    let a_seg = axum::body::to_bytes(
        manager
            .serve(&response.id, cap, &a_seg_name)
            .await
            .unwrap()
            .into_body(),
        4 * 1024 * 1024,
    )
    .await
    .unwrap();
    let a_combined = root.path().join("a_check.mp4");
    tokio::fs::write(&a_combined, [&a_init[..], &a_seg[..]].concat())
        .await
        .unwrap();
    let a_probe = Command::new(&ffprobe)
        .args(["-v", "error", "-show_entries", "stream=codec_type,codec_name", "-of", "json"])
        .arg(&a_combined)
        .output()
        .await
        .unwrap();
    let a_json: serde_json::Value = serde_json::from_slice(&a_probe.stdout).unwrap();
    let a_streams = a_json["streams"].as_array().unwrap();
    assert_eq!(a_streams.len(), 1, "audio rendition must be audio-only: {a_json}");
    assert_eq!(a_streams[0]["codec_type"], "audio");
    assert_eq!(a_streams[0]["codec_name"], "eac3");

    // 2. Demuxed audio + embedded WebVTT subtitles -> master.m3u8 carries both AUDIO and SUBTITLES.
    let sub_response = manager
        .start_with_selection(
            url.clone(),
            HashMap::new(),
            0.0,
            Some(roku_caps.clone()),
            false,
            false,
            None,
            TrackSelection {
                subtitle_track_index: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(sub_response.url.ends_with("/master.m3u8"));
    let sub_cap = sub_response.url.split('/').nth(3).unwrap();
    let sub_master = String::from_utf8(
        axum::body::to_bytes(
            manager
                .serve(&sub_response.id, sub_cap, "master.m3u8")
                .await
                .unwrap()
                .into_body(),
            1024 * 1024,
        )
        .await
        .unwrap()
        .to_vec(),
    )
    .unwrap();
    assert!(sub_master.contains("TYPE=AUDIO") && sub_master.contains("URI=\"audio.m3u8\""), "{sub_master}");
    assert!(sub_master.contains("TYPE=SUBTITLES") && sub_master.contains("URI=\"index_vtt.m3u8\""), "{sub_master}");
    assert!(sub_master.contains("AUDIO=\"aud\",SUBTITLES=\"subs\""), "{sub_master}");
    let vtt_pl = manager
        .serve(&sub_response.id, sub_cap, "index_vtt.m3u8")
        .await
        .unwrap();
    assert_eq!(vtt_pl.status(), axum::http::StatusCode::OK);

    // 3. Non-demuxed receiver keeps muxed fMP4 plan distinct so sessions never cross-share.
    let mut muxed_caps = roku_caps;
    muxed_caps.receiver.as_mut().unwrap().demuxed_audio = false;
    let muxed_prepared = manager
        .prepare_with_selection(
            url,
            HashMap::new(),
            0.0,
            Some(muxed_caps),
            false,
            false,
            None,
            TrackSelection::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        muxed_prepared.plan.as_ref().unwrap().segmentation,
        "fmp4:keyframes"
    );
    drop(muxed_prepared);

    // 4. Throttle prefix reclamation deletes both watched video AND watched audio demuxed segments.
    let reclaim_dir = tempfile::tempdir().unwrap();
    let mut v_pl = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init-index.mp4\"\n".to_owned();
    let mut a_pl = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init-audio.mp4\"\n".to_owned();
    tokio::fs::write(reclaim_dir.path().join("init-index.mp4"), b"initv").await.unwrap();
    tokio::fs::write(reclaim_dir.path().join("init-audio.mp4"), b"inita").await.unwrap();
    for i in 0..50u64 {
        let vf = format!("segment-index-{i:09}.m4s");
        let af = format!("segment-audio-{i:09}.m4s");
        v_pl.push_str(&format!("#EXTINF:2.0,\n{vf}\n"));
        a_pl.push_str(&format!("#EXTINF:2.0,\n{af}\n"));
        tokio::fs::write(reclaim_dir.path().join(&vf), b"video").await.unwrap();
        tokio::fs::write(reclaim_dir.path().join(&af), b"audio").await.unwrap();
    }
    tokio::fs::write(reclaim_dir.path().join("index.m3u8"), &v_pl).await.unwrap();
    tokio::fs::write(reclaim_dir.path().join("audio.m3u8"), &a_pl).await.unwrap();
    let mut throttle = Throttle::on_demand();
    throttle.observe("segment-index-000000045.m4s");
    throttle.observe("segment-audio-000000045.m4s");
    hls::reclaim_vod_prefix(reclaim_dir.path(), &mut throttle).await;
    // Segments well behind the 60s delete grace window (e.g. index 0..10) are reclaimed for BOTH video and audio.
    assert!(!reclaim_dir.path().join("segment-index-000000000.m4s").exists());
    assert!(!reclaim_dir.path().join("segment-audio-000000000.m4s").exists());
    // Recent segments inside the grace window and init files remain intact.
    assert!(reclaim_dir.path().join("segment-index-000000045.m4s").exists());
    assert!(reclaim_dir.path().join("segment-audio-000000045.m4s").exists());
    assert!(reclaim_dir.path().join("init-index.mp4").exists());
    assert!(reclaim_dir.path().join("init-audio.mp4").exists());

    manager.shutdown().await;
    server.abort();
}

#[test]
fn native_mp4_gates_receiver_aac_channels_quicktime_and_safe_h264_level() {
    let audio = serde_json::json!({"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":6});
    let mut mp4 = probe(h264(1920, 1080, 41), audio);
    mp4.format["format_name"] = serde_json::json!("mov,mp4,m4a,3gp,3g2,mj2");
    let receiver_caps = Capabilities {
        direct_play: true,
        direct_mp4: Some(true),
        direct_hls: Some(false),
        max_width: 1920,
        max_height: 1080,
        direct_video_codecs: Some(names(&["h264"])),
        direct_audio_codecs: Some(names(&["aac"])),
        receiver: Some(Receiver::default()),
        ..Capabilities::default()
    };
    assert_eq!(
        direct_format(
            &mp4,
            &receiver_caps,
            mp4.streams.get(1),
            &TrackSelection::default()
        ),
        None
    );
    let mut stereo = mp4.clone();
    stereo.streams[1].channels = Some(2);
    assert_eq!(
        direct_format(
            &stereo,
            &receiver_caps,
            stereo.streams.get(1),
            &TrackSelection::default()
        ),
        Some("mp4")
    );

    let browser = Capabilities {
        direct_play: true,
        direct_mp4: Some(true),
        direct_hls: Some(false),
        max_width: 1920,
        max_height: 1080,
        direct_video_codecs: Some(names(&["h264"])),
        direct_audio_codecs: Some(names(&["aac"])),
        ..Capabilities::default()
    };
    let mut mov_only = stereo.clone();
    mov_only.format["format_name"] = serde_json::json!("mov");
    assert_eq!(
        direct_format(
            &mov_only,
            &browser,
            mov_only.streams.get(1),
            &TrackSelection::default()
        ),
        None,
        "a client that declared mp4 does not imply QuickTime support"
    );

    let mut level51 = stereo.clone();
    level51.streams[0].level = Some(51);
    assert_eq!(
        direct_format(
            &level51,
            &browser,
            level51.streams.get(1),
            &TrackSelection::default()
        ),
        Some("mp4")
    );
    let conservative = Capabilities {
        receiver: Some(Receiver {
            video: vec![video_limit("h264", Some(1920), 1080, false, false)],
            ..Receiver::default()
        }),
        ..receiver_caps.clone()
    };
    assert_eq!(
        direct_format(
            &level51,
            &conservative,
            level51.streams.get(1),
            &TrackSelection::default()
        ),
        None
    );
    let explicit_51 = Capabilities {
        receiver: Some(Receiver {
            video: vec![ReceiverVideo {
                max_level: Some(51),
                ..video_limit("h264", Some(1920), 1080, false, false)
            }],
            ..Receiver::default()
        }),
        ..receiver_caps
    };
    assert_eq!(
        direct_format(
            &level51,
            &explicit_51,
            level51.streams.get(1),
            &TrackSelection::default()
        ),
        Some("mp4")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn web_without_receiver_facts_copies_h264_51_while_conservative_receivers_default_to_41() {
    let facts = serde_json::json!({
        "streams": [
            h264(1920, 1080, 51),
            {"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}
        ],
        "format": {"duration": "180", "format_name": "matroska,webm"}
    });
    let conservative_receiver = Receiver {
        video: vec![video_limit("h264", Some(1920), 1080, false, false)],
        ..Receiver::default()
    };
    let flat_receiver = Receiver::default();
    let explicit_51_receiver = Receiver {
        video: vec![ReceiverVideo {
            max_level: Some(51),
            ..video_limit("h264", Some(1920), 1080, false, false)
        }],
        ..Receiver::default()
    };
    for (case, receiver, mode) in [
        ("web-no-receiver-facts", None, "copy"),
        (
            "conservative-receiver",
            Some(conservative_receiver),
            "encode",
        ),
        ("flat-receiver", Some(flat_receiver), "encode"),
        ("explicit-51-receiver", Some(explicit_51_receiver), "copy"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let manager = scripted_probe(root.path(), &format!("printf '%s' '{facts}'"));
        let prepared = manager
            .prepare_with_selection(
                "https://fixture.invalid/level51.mkv".into(),
                HashMap::new(),
                0.0,
                Some(Capabilities {
                    max_width: 1920,
                    max_height: 1080,
                    receiver,
                    ..Capabilities::default()
                }),
                false,
                false,
                None,
                TrackSelection::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            prepared.plan.as_ref().unwrap().video_mode,
            mode,
            "{case}"
        );
        drop(prepared);
    }
}

#[test]
fn inspected_receiver_fails_closed_for_unverified_original_h264() {
    for (level, profile, expected) in [
        (41, "High", Some("mp4")),
        (51, "High", None),
        (-99, "High", None),
        (41, "High 10", None),
    ] {
        let mut video = h264(1920, 1080, 41);
        video["level"] = serde_json::json!(level);
        video["profile"] = serde_json::json!(profile);
        let mut source = probe(
            video,
            serde_json::json!({
                "codec_type": "audio", "codec_name": "aac", "profile": "LC",
                "channels": 2, "sample_rate": "48000"
            }),
        );
        source.format["format_name"] = serde_json::json!("mov,mp4");
        source.streams[1].audio_frame_decoded = true;
        for (hls_ts_only, stereo_aac) in [(true, false), (false, true)] {
            let caps = Capabilities {
                max_width: 1920,
                max_height: 1080,
                direct_mp4: Some(true),
                stereo_aac,
                receiver: Some(Receiver {
                    hls_ts_only,
                    ..Receiver::default()
                }),
                ..Capabilities::default()
            };
            assert_eq!(
                direct_format(
                    &source,
                    &caps,
                    source.streams.get(1),
                    &TrackSelection::default(),
                ),
                expected,
                "level={level} profile={profile} hls_ts_only={hls_ts_only}"
            );
        }
    }
}

#[test]
fn demuxed_receivers_reject_vp9_av1_and_raw_dolby_vision_profile_7() {
    let mut hdr = Receiver {
        ten_bit: true,
        hdr: true,
        video: vec![
            video_limit("hevc", Some(3840), 2160, true, true),
            video_limit("vp9", Some(1920), 1080, false, false),
            video_limit("av1", Some(1920), 1080, false, false),
        ],
        demuxed_audio: true,
        hls_ts_only: false,
        eac3_channels: None,
    };
    let declared = names(&["hevc", "vp9", "av1"]);
    let dv7 = serde_json::json!({"codec_type":"video","codec_name":"hevc","width":3840,"height":2160,
        "pix_fmt":"yuv420p10le","profile":"Main 10","level":153,
        "avg_frame_rate":"24000/1001","r_frame_rate":"24000/1001","color_transfer":"smpte2084",
        "side_data_list":[{"side_data_type":"DOVI configuration record","dv_profile":7,"dv_bl_signal_compatibility_id":1}]});
    let dv7_probe = probe(
        dv7,
        serde_json::json!({"codec_type":"audio","codec_name":"eac3","channels":6}),
    );
    assert!(
        !dv7_probe.receiver_video(&hdr, &declared, 3840, 2160),
        "raw DV Profile 7 must not be copied to a demuxed-audio receiver"
    );
    hdr.demuxed_audio = false;
    assert!(dv7_probe.receiver_video(&hdr, &declared, 3840, 2160));

    hdr.demuxed_audio = true;
    for codec in ["vp9", "av1"] {
        let profile = if codec == "vp9" { "Profile 0" } else { "Main" };
        let probe = probe(
            serde_json::json!({"codec_type":"video","codec_name":codec,"profile":profile,
                "width":1920,"height":1080,"pix_fmt":"yuv420p",
                "avg_frame_rate":"25/1","r_frame_rate":"25/1"}),
            serde_json::json!({"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}),
        );
        assert!(
            !probe.receiver_video(&hdr, &declared, 1920, 1080),
            "{codec} must not be copied into demuxed fMP4 HLS"
        );
    }
}

#[test]
fn unknown_hevc_level_falls_back_to_resolution_bounds() {
    let receiver = Receiver {
        ten_bit: false,
        hdr: false,
        video: vec![ReceiverVideo {
            codec: "hevc".into(),
            max_width: Some(3840),
            max_height: 2160,
            ten_bit: false,
            hdr: false,
            hdr_formats: Vec::new(),
            max_level: Some(150),
        }],
        demuxed_audio: false,
        hls_ts_only: false,
        eac3_channels: None,
    };
    let declared = names(&["hevc"]);
    let mut probe = probe(
        hevc("yuv420p", None),
        serde_json::json!({"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}),
    );
    probe.streams[0].level = None;
    probe.streams[0].width = Some(1920);
    probe.streams[0].height = Some(1080);
    assert!(probe.receiver_video(&receiver, &declared, 3840, 2160));
    probe.streams[0].width = Some(3840);
    probe.streams[0].height = Some(2160);
    assert!(!probe.receiver_video(&receiver, &declared, 3840, 2160));
}

#[cfg(unix)]
#[tokio::test]
async fn copied_aac_into_fmp4_hls_adds_aac_adtstoasc_bitstream_filter() {
    for (case, audio, hls_ts_only, expects_bsf) in [
        (
            "aac-fmp4",
            serde_json::json!({"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2,"sample_rate":"48000"}),
            false,
            true,
        ),
        (
            "aac-mpegts",
            serde_json::json!({"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2,"sample_rate":"48000"}),
            true,
            false,
        ),
        (
            "ac3-fmp4",
            serde_json::json!({"index":1,"codec_type":"audio","codec_name":"ac3","channels":6,"sample_rate":"48000"}),
            false,
            false,
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let probe_json = serde_json::json!({
            "streams": [
                {"index":0,"codec_type":"video","codec_name":"h264","profile":"High","level":40,"pix_fmt":"yuv420p","width":1280,"height":720,"avg_frame_rate":"30/1","r_frame_rate":"30/1","field_order":"progressive"},
                audio
            ],
            "format": {"format_name": "mpegts"}
        });
        let ffprobe = root.path().join("ffprobe");
        crate::scripts::install_script(&ffprobe, format!("#!/bin/sh\nprintf '%s' '{probe_json}'\n"));
        let args_path = root.path().join("ffmpeg.args");
        let ffmpeg = root.path().join("ffmpeg");
        crate::scripts::install_script(
            &ffmpeg,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
out=""
for a do out="$a"; done
dir=$(dirname "$out")
if [ "${{out##*.}}" = "m3u8" ]; then
    if printf '%s\n' "$@" | grep -q '^fmp4$'; then
        printf 'init' > "$dir/init.mp4"
        printf 'seg0' > "$dir/segment-000000000.m4s"
        printf 'seg1' > "$dir/segment-000000001.m4s"
        printf 'seg2' > "$dir/segment-000000002.m4s"
        printf '#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:6\n#EXT-X-MAP:URI="init.mp4"\n#EXTINF:2.0,\nsegment-000000000.m4s\n#EXTINF:2.0,\nsegment-000000001.m4s\n#EXTINF:2.0,\nsegment-000000002.m4s\n#EXT-X-ENDLIST\n' > "$out"
    else
        printf 'seg0' > "$dir/segment-000000000.ts"
        printf 'seg1' > "$dir/segment-000000001.ts"
        printf 'seg2' > "$dir/segment-000000002.ts"
        printf '#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXTINF:2.0,\nsegment-000000000.ts\n#EXTINF:2.0,\nsegment-000000001.ts\n#EXTINF:2.0,\nsegment-000000002.ts\n#EXT-X-ENDLIST\n' > "$out"
    fi
fi
exec sleep 5
"#,
                args_path.display()
            ),
        );
        let manager = PlaybackManager::new(Config {
            ffmpeg,
            ffprobe,
            root: root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        });
        let caps = Capabilities {
            direct_play: false,
            direct_mp4: Some(false),
            direct_hls: Some(true),
            max_width: 1920,
            max_height: 1080,
            direct_video_codecs: Some(names(&["h264"])),
            direct_audio_codecs: Some(names(&["aac", "ac3"])),
            receiver: Some(Receiver {
                ten_bit: false,
                hdr: false,
                video: vec![ReceiverVideo {
                    codec: "h264".into(),
                    max_width: Some(1920),
                    max_height: 1080,
                    ten_bit: false,
                    hdr: false,
                    hdr_formats: Vec::new(),
                    max_level: Some(51),
                }],
                demuxed_audio: false,
                hls_ts_only,
                eac3_channels: None,
            }),
            ..Capabilities::default()
        };
        let response = manager
            .start_with_selection(
                "https://fixture.invalid/live.ts".into(),
                HashMap::new(),
                0.0,
                Some(caps),
                false,
                true,
                None,
                TrackSelection::default(),
            )
            .await
            .unwrap();
        assert_eq!(response.audio_mode, "copy", "{case}");
        let raw = tokio::fs::read_to_string(&args_path).await.unwrap();
        let args: Vec<_> = raw.lines().collect();
        let bsf = args
            .iter()
            .position(|a| *a == "-bsf:a")
            .and_then(|i| args.get(i + 1).copied());
        assert_eq!(
            bsf,
            expects_bsf.then_some("aac_adtstoasc"),
            "{case}: args={args:?}"
        );
        assert!(manager.stop(&response.id).await);
        manager.shutdown().await;
    }
}
