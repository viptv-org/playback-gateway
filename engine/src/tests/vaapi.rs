use super::*;

#[cfg(unix)]
fn scripted(root: &std::path::Path, probe: &str, fails_on: &str) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let ffprobe = root.join("probe");
    std::fs::write(&ffprobe, format!("#!/bin/sh\nprintf '%s' '{probe}'\n")).unwrap();
    let ffmpeg = root.join("encoder");
    std::fs::write(
        &ffmpeg,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.attempts"
case "$*" in
 *"{fails_on}"*) exit 1 ;;
esac
for last do :; done
dir=${{last%/*}}
printf x > "$dir/segment-000000000.ts"
printf '#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nsegment-000000000.ts\n#EXT-X-ENDLIST\n' > "$last"
"#
        ),
    )
    .unwrap();
    for path in [&ffprobe, &ffmpeg] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    (ffprobe, ffmpeg)
}

const HDR10_HEVC: &str = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc","profile":"Main 10","width":3840,"height":1600,"pix_fmt":"yuv420p10le","sample_aspect_ratio":"1:1","field_order":"progressive","color_transfer":"smpte2084","avg_frame_rate":"24000/1001","r_frame_rate":"24000/1001"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"format_name":"matroska,webm","duration":"10"}}"#;

#[cfg(unix)]
#[tokio::test]
async fn software_hdr_conversion_retains_encoder_color_metadata() {
    let root = tempfile::tempdir().unwrap();
    let (ffprobe, ffmpeg) = scripted(root.path(), HDR10_HEVC, "never-matches");
    let manager = PlaybackManager::new(Config {
        ffmpeg: ffmpeg.clone(),
        ffprobe,
        root: root.path().join("media"),
        max_sessions: 1,
        ttl: Duration::from_secs(60),
    });
    manager
        .filters
        .set(["zscale", "tonemap", "sidedata"].map(String::from).into())
        .unwrap();
    let result = manager
        .start_with_permit(
            "http://fixture.invalid/video".into(),
            HashMap::new(),
            0.0,
            Some(Capabilities {
                max_width: 1920,
                max_height: 1080,
                ..Default::default()
            }),
            false,
            false,
            None,
        )
        .await
        .unwrap();
    let attempts = std::fs::read_to_string(ffmpeg.with_extension("attempts")).unwrap();
    assert!(attempts.contains("-c:v libx264"));
    assert!(attempts
        .contains("-color_primaries bt709 -color_trc bt709 -colorspace bt709 -color_range tv"));
    assert!(attempts.contains("sidedata=mode=delete"));
    assert!(!attempts.contains("setparams="));
    assert!(manager.stop(&result.id).await);
    manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn software_hdr_uses_cached_mobius_lut_when_available_for_pq_and_hlg() {
    const HLG_HEVC: &str = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc","profile":"Main 10","width":3840,"height":1600,"pix_fmt":"yuv420p10le","sample_aspect_ratio":"1:1","field_order":"progressive","color_transfer":"arib-std-b67","avg_frame_rate":"24000/1001","r_frame_rate":"24000/1001"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"format_name":"matroska,webm","duration":"10"}}"#;

    for (probe_json, expected_lut) in [(HDR10_HEVC, "pq-mobius-33.cube"), (HLG_HEVC, "hlg-mobius-33.cube")] {
        let root = tempfile::tempdir().unwrap();
        let (ffprobe, ffmpeg) = scripted(root.path(), probe_json, "never-matches");
        let manager = PlaybackManager::new(Config {
            ffmpeg: ffmpeg.clone(),
            ffprobe,
            root: root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        });
        manager.bgra_cache_ready.set(true).unwrap();
        manager
            .filters
            .set(["zscale", "tonemap", "sidedata", "lut3d"].map(String::from).into())
            .unwrap();
        let result = manager
            .start_with_permit(
                "http://fixture.invalid/video".into(),
                HashMap::new(),
                0.0,
                Some(Capabilities {
                    max_width: 1920,
                    max_height: 1080,
                    ..Default::default()
                }),
                false,
                false,
                None,
            )
            .await
            .unwrap();
        let attempts = std::fs::read_to_string(ffmpeg.with_extension("attempts")).unwrap();
        assert!(attempts.contains("-c:v libx264"), "{attempts}");
        assert!(attempts.contains(expected_lut), "{attempts}");
        assert!(attempts.contains(":interp=tetrahedral:bgra_cache=1"), "{attempts}");
        assert!(
            attempts.contains("setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709"),
            "{attempts}"
        );
        assert!(attempts.contains("sidedata=mode=delete"), "{attempts}");
        assert!(!attempts.contains("tonemap=tonemap=mobius"), "{attempts}");
        assert!(manager.stop(&result.id).await);
        manager.shutdown().await;
    }

    let root = tempfile::tempdir().unwrap();
    let (ffprobe, ffmpeg) = scripted(root.path(), HDR10_HEVC, "never-matches");
    let manager = PlaybackManager::new(Config {
        ffmpeg: ffmpeg.clone(),
        ffprobe,
        root: root.path().join("media"),
        max_sessions: 1,
        ttl: Duration::from_secs(60),
    });
    manager.bgra_cache_ready.set(false).unwrap();
    manager
        .filters
        .set(["zscale", "tonemap", "sidedata", "lut3d"].map(String::from).into())
        .unwrap();
    let result = manager
        .start_with_permit(
            "http://fixture.invalid/video".into(),
            HashMap::new(),
            0.0,
            Some(Capabilities {
                max_width: 1920,
                max_height: 1080,
                ..Default::default()
            }),
            false,
            false,
            None,
        )
        .await
        .unwrap();
    let attempts = std::fs::read_to_string(ffmpeg.with_extension("attempts")).unwrap();
    assert!(attempts.contains("tonemap=tonemap=mobius"), "{attempts}");
    assert!(!attempts.contains("lut3d="), "{attempts}");
    assert!(manager.stop(&result.id).await);
    manager.shutdown().await;
}

/// A Quick Sync host whose VPP tone maps: HDR plans directly on the qualified
/// Quick Sync pipeline with CPU tone mapping inside it — VAAPI is never
/// attempted while Quick Sync is proven, so a VAAPI device whose startup probe
/// misrepresents real-stream capability cannot drag the start through failing
/// pipelines. The scripted failure trigger never even fires.
#[cfg(unix)]
#[tokio::test]
async fn failing_gpu_tone_mapping_keeps_a_qualified_qsv_encoder() {
    let root = tempfile::tempdir().unwrap();
    let (ffprobe, ffmpeg) = scripted(root.path(), HDR10_HEVC, "tonemap_vaapi");
    let manager = PlaybackManager::new_with_qsv(
        Config {
            ffmpeg: ffmpeg.clone(),
            ffprobe,
            root: root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        },
        Some("/dev/dri/renderD128".into()),
    );
    manager.qsv_ready.set(hardware::Qsv::baseline()).unwrap();
    manager
        .vaapi_ready
        .set(hardware::Vaapi {
            encode: false,
            tonemap: true,
            ..Default::default()
        })
        .unwrap();
    manager
        .filters
        .set(["zscale", "tonemap", "sidedata"].map(String::from).into())
        .unwrap();
    let result = manager
        .start_with_permit(
            "http://fixture.invalid/video".into(),
            HashMap::new(),
            0.0,
            Some(Capabilities {
                max_width: 1920,
                max_height: 1080,
                ..Default::default()
            }),
            false,
            false,
            None,
        )
        .await
        .unwrap();
    assert_eq!(result.video_mode, "encode");
    let attempts = std::fs::read_to_string(ffmpeg.with_extension("attempts")).unwrap();
    let attempts: Vec<_> = attempts.lines().collect();
    // One attempt: CPU tone mapping retains the qualified Quick Sync encoder,
    // and no VAAPI pipeline is ever started.
    assert_eq!(attempts.len(), 1, "{attempts:?}");
    assert!(attempts[0].contains("zscale=transfer=linear"));
    assert!(attempts[0].contains("h264_qsv"));
    assert!(attempts[0].contains("-c:v hevc_qsv"));
    assert!(attempts[0].contains("hwdownload,format=p010le,zscale=transfer=linear"));
    assert!(attempts[0].contains("-init_hw_device qsv=viptv,child_device=/dev/dri/renderD128"));
    assert!(!attempts[0].contains("-init_hw_device vaapi"));
    assert!(
        attempts[0].contains(
            "setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709"
        ),
        "GPU HDR frames must carry SDR metadata: {attempts:?}"
    );
    assert!(!attempts[0].contains("-color_primaries"), "output color options must not request an automatic software format conversion: {attempts:?}");
    assert!(attempts[0].contains("sidedata=mode=delete"));
    assert!(attempts[0].contains("-c:a copy"));
    assert!(attempts[0].contains("-async_depth 4"));
    assert!(attempts[0].contains("-filter_threads "));
    assert_eq!(manager.tone_mapping_status(), "software");
    assert!(manager.stop(&result.id).await);
    manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn qsv_pq_uses_lut3d_when_available_and_hlg_uses_prescaled_zscale() {
    const HLG_HEVC: &str = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc","profile":"Main 10","width":3840,"height":1600,"pix_fmt":"yuv420p10le","sample_aspect_ratio":"1:1","field_order":"progressive","color_transfer":"arib-std-b67","avg_frame_rate":"24000/1001","r_frame_rate":"24000/1001"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"format_name":"matroska,webm","duration":"10"}}"#;

    let root = tempfile::tempdir().unwrap();
    let media_root = root.path().join("media");
    let (ffprobe, ffmpeg) = scripted(root.path(), HDR10_HEVC, "never-matches");
    let manager = PlaybackManager::new_with_qsv(
        Config {
            ffmpeg: ffmpeg.clone(),
            ffprobe,
            root: media_root.clone(),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        },
        Some("/dev/dri/renderD128".into()),
    );
    manager.qsv_ready.set(hardware::Qsv::baseline()).unwrap();
    manager
        .filters
        .set(["zscale", "tonemap", "sidedata", "lut3d"].map(String::from).into())
        .unwrap();
    let result = manager
        .start_with_permit(
            "http://fixture.invalid/pq".into(),
            HashMap::new(),
            0.0,
            Some(Capabilities {
                max_width: 1920,
                max_height: 1080,
                ..Default::default()
            }),
            false,
            false,
            None,
        )
        .await
        .unwrap();
    let attempts = std::fs::read_to_string(ffmpeg.with_extension("attempts")).unwrap();
    assert!(attempts.contains("vpp_qsv=w=1920:h=800:format=p010le:scale_mode=low_power,hwdownload,format=p010le,scale=flags=fast_bilinear:in_color_matrix=bt2020:in_range=auto:out_range=pc,format=bgra,lut3d=file='"));
    assert!(attempts.contains("pq-mobius-33.cube':interp=tetrahedral,sidedata=mode=delete,setsar=1,scale=flags=fast_bilinear:in_range=pc:out_range=tv:out_color_matrix=bt709,format=nv12,hwupload=extra_hw_frames=64,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709,sidedata=mode=delete"));
    assert!(attempts.contains("-async_depth 4"));
    assert!(attempts.contains("-filter_threads "));
    assert!(media_root.join(".luts").join("pq-mobius-33.cube").is_file());
    assert!(manager.stop(&result.id).await);
    manager.shutdown().await;

    let hlg_root = tempfile::tempdir().unwrap();
    let (ffprobe, ffmpeg) = scripted(hlg_root.path(), HLG_HEVC, "never-matches");
    let manager = PlaybackManager::new_with_qsv(
        Config {
            ffmpeg: ffmpeg.clone(),
            ffprobe,
            root: hlg_root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        },
        Some("/dev/dri/renderD128".into()),
    );
    manager.qsv_ready.set(hardware::Qsv::baseline()).unwrap();
    manager
        .filters
        .set(["zscale", "tonemap", "sidedata", "lut3d"].map(String::from).into())
        .unwrap();
    let result = manager
        .start_with_permit(
            "http://fixture.invalid/hlg".into(),
            HashMap::new(),
            0.0,
            Some(Capabilities {
                max_width: 1920,
                max_height: 1080,
                ..Default::default()
            }),
            false,
            false,
            None,
        )
        .await
        .unwrap();
    let attempts = std::fs::read_to_string(ffmpeg.with_extension("attempts")).unwrap();
    assert!(!attempts.contains("lut3d="));
    assert!(attempts.contains("vpp_qsv=w=1920:h=800:format=p010le:scale_mode=low_power,hwdownload,format=p010le,zscale=transfer=linear:npl=100:primaries=bt709:dither=none,format=gbrpf32le,tonemap=tonemap=mobius:desat=2,zscale=transfer=bt709:matrix=bt709:range=limited:dither=ordered,format=nv12,sidedata=mode=delete,setsar=1,hwupload=extra_hw_frames=64,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709,sidedata=mode=delete"));
    assert!(manager.stop(&result.id).await);
    manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn failed_hdr_hardware_decode_retries_cpu_decode_with_the_same_qsv_encoder() {
    let root = tempfile::tempdir().unwrap();
    let (ffprobe, ffmpeg) = scripted(root.path(), HDR10_HEVC, "-hwaccel qsv");
    let manager = PlaybackManager::new_with_qsv(
        Config {
            ffmpeg: ffmpeg.clone(),
            ffprobe,
            root: root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        },
        Some("/dev/dri/renderD128".into()),
    );
    manager.qsv_ready.set(hardware::Qsv::baseline()).unwrap();
    manager
        .filters
        .set(["zscale", "tonemap", "sidedata"].map(String::from).into())
        .unwrap();
    let result = manager
        .start_with_permit(
            "http://fixture.invalid/video".into(),
            HashMap::new(),
            0.0,
            Some(Capabilities {
                max_width: 1920,
                max_height: 1080,
                ..Default::default()
            }),
            false,
            false,
            None,
        )
        .await
        .unwrap();
    let attempts = std::fs::read_to_string(ffmpeg.with_extension("attempts")).unwrap();
    let attempts: Vec<_> = attempts.lines().collect();
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    assert!(attempts[0].contains("-c:v hevc_qsv"));
    assert!(attempts[0].contains("hwdownload,format=p010le"));
    assert!(!attempts[1].contains("-hwaccel"));
    assert!(!attempts[1].contains("hwdownload"));
    for attempt in attempts {
        assert!(attempt.contains("-c:v h264_qsv"));
        assert!(attempt.contains("zscale=transfer=linear"));
        assert!(attempt.contains("setparams=range=limited:color_primaries=bt709"));
        assert!(!attempt.contains("libx264"));
    }
    assert_eq!(result.video_mode, "encode");
    assert_eq!(result.audio_mode, "copy");
    assert!(manager.stop(&result.id).await);
    manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn gen12_auto_qsv_runs_opencl_av1_hdr_and_gpu_deinterlace_without_profile() {
    const AV1_HDR10: &str = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"av1","profile":"Main","width":3840,"height":1606,"pix_fmt":"yuv420p10le","sample_aspect_ratio":"1:1","field_order":"progressive","color_transfer":"smpte2084","avg_frame_rate":"24000/1001","r_frame_rate":"24000/1001"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"format_name":"matroska,webm","duration":"10"}}"#;
    const INTERLACED_1080I: &str = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","profile":"High","width":1920,"height":1080,"pix_fmt":"yuv420p","sample_aspect_ratio":"1:1","field_order":"tt","avg_frame_rate":"30000/1001","r_frame_rate":"30000/1001"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"format_name":"mpegts","duration":"10"}}"#;

    let gen12_qsv = hardware::Qsv {
        encode: true,
        decode: hardware::DecodeCaps::extended(),
        opencl: true,
        placebo: true,
        bgra_cache: true,
        deinterlace: true,
    };

    let root = tempfile::tempdir().unwrap();
    let (ffprobe, ffmpeg) = scripted(root.path(), AV1_HDR10, "tonemap_opencl");
    let manager = PlaybackManager::new_with_qsv(
        Config {
            ffmpeg: ffmpeg.clone(),
            ffprobe,
            root: root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        },
        Some("/dev/dri/renderD128".into()),
    );
    manager.qsv_ready.set(gen12_qsv).unwrap();
    manager
        .filters
        .set(
            ["zscale", "tonemap", "sidedata", "lut3d", "libplacebo"]
                .map(String::from)
                .into(),
        )
        .unwrap();
    assert_eq!(manager.acceleration_status(), "qsv");
    assert_eq!(manager.tone_mapping_status(), "opencl");
    let result = manager
        .start_with_permit(
            "http://fixture.invalid/av1-hdr".into(),
            HashMap::new(),
            0.0,
            Some(Capabilities {
                max_width: 1920,
                max_height: 1080,
                ..Default::default()
            }),
            false,
            false,
            None,
        )
        .await
        .unwrap();
    let attempts = std::fs::read_to_string(ffmpeg.with_extension("attempts")).unwrap();
    let attempts: Vec<_> = attempts.lines().collect();
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    assert!(attempts[0].contains("-c:v av1_qsv"));
    assert!(attempts[0].contains("tonemap_opencl=viptv_lut=1"));
    assert!(attempts[0].contains("-preset medium"));
    assert!(attempts[1].contains("-c:v av1_qsv"));
    assert!(attempts[1].contains("libplacebo="));
    assert!(attempts[1].contains("pq-mobius-33.cube"));
    assert!(!attempts[1].contains("vpp_qsv=format=nv12"));
    assert!(manager.stop(&result.id).await);
    manager.shutdown().await;

    let root = tempfile::tempdir().unwrap();
    let (ffprobe, ffmpeg) = scripted(root.path(), INTERLACED_1080I, "never-matches");
    let manager = PlaybackManager::new_with_qsv(
        Config {
            ffmpeg: ffmpeg.clone(),
            ffprobe,
            root: root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        },
        Some("/dev/dri/renderD128".into()),
    );
    manager.qsv_ready.set(gen12_qsv).unwrap();
    manager
        .filters
        .set(["bwdif", "zscale", "tonemap", "sidedata"].map(String::from).into())
        .unwrap();
    let result = manager
        .start_with_permit(
            "http://fixture.invalid/live-1080i".into(),
            HashMap::new(),
            0.0,
            Some(Capabilities {
                max_width: 1920,
                max_height: 1080,
                ..Default::default()
            }),
            false,
            false,
            None,
        )
        .await
        .unwrap();
    let attempts = std::fs::read_to_string(ffmpeg.with_extension("attempts")).unwrap();
    assert!(attempts.contains("-c:v h264_qsv"));
    assert!(attempts.contains("vpp_qsv=deinterlace=2:w=1920:h=1080:format=nv12:scale_mode=hq"));
    assert!(attempts.contains("-preset medium"));
    assert!(!attempts.contains("bwdif"));
    assert!(manager.stop(&result.id).await);
    manager.shutdown().await;
}

/// An explicit VAAPI device (e.g. AMD) transcodes SDR on the GPU and falls
/// back to CPU decode + upload, then software.
#[cfg(unix)]
#[tokio::test]
async fn vaapi_device_transcodes_sdr_on_the_gpu_with_cpu_fallback() {
    let root = tempfile::tempdir().unwrap();
    let (ffprobe, ffmpeg) = scripted(
        root.path(),
        r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc","profile":"Main 10","width":3840,"height":2160,"pix_fmt":"yuv420p10le","sample_aspect_ratio":"1:1","field_order":"progressive","avg_frame_rate":"24/1","r_frame_rate":"24/1"},{"index":1,"codec_type":"audio","codec_name":"eac3","channels":6}],"format":{"format_name":"matroska,webm","duration":"10"}}"#,
        "-hwaccel vaapi",
    );
    let manager = PlaybackManager::new_with_hardware(
        Config {
            ffmpeg: ffmpeg.clone(),
            ffprobe,
            root: root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        },
        None,
        Some("/dev/dri/renderD128".into()),
    );
    manager
        .vaapi_ready
        .set(hardware::Vaapi {
            encode: true,
            decode: hardware::DecodeCaps::baseline(),
            tonemap: false,
            placebo: true,
            ..Default::default()
        })
        .unwrap();
    let result = manager
        .start_with_permit(
            "http://fixture.invalid/video".into(),
            HashMap::new(),
            0.0,
            Some(Capabilities {
                max_width: 1920,
                max_height: 1080,
                ..Default::default()
            }),
            false,
            false,
            None,
        )
        .await;
    let attempts = std::fs::read_to_string(ffmpeg.with_extension("attempts")).unwrap();
    let result = result.unwrap_or_else(|error| panic!("{error}: {attempts}"));
    assert_eq!(
        (result.video_mode.as_str(), result.audio_mode.as_str()),
        ("encode", "encode")
    );
    let attempts = std::fs::read_to_string(ffmpeg.with_extension("attempts")).unwrap();
    let attempts: Vec<_> = attempts.lines().collect();
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    assert!(attempts[0].contains("-vf scale_vaapi=w=1920:h=1080:format=nv12"));
    assert!(attempts[1].contains("fast_bilinear,setsar=1,format=nv12,hwupload -"));
    assert!(attempts[1].contains("-c:v h264_vaapi"));
    assert_eq!(manager.acceleration_status(), "vaapi");
    assert_eq!(manager.tone_mapping_status(), "libplacebo");
    assert!(manager.stop(&result.id).await);
    manager.shutdown().await;
}

/// Run with PLAYBACK_TEST_FFMPEG/PLAYBACK_TEST_FFPROBE and PLAYBACK_TEST_VAAPI_DEVICE
/// (a render node) on a machine with a GPU; skipped without the device.
/// Proves the real probes and a real HDR10 session: GPU tone mapping (VPP or
/// libplacebo) producing BT.709 H.264 from a PQ HEVC Main 10 source.
#[cfg(unix)]
#[tokio::test]
#[ignore = "requires real FFmpeg/ffprobe binaries"]
async fn real_vaapi_hdr10_session_is_tone_mapped_on_the_gpu() {
    real_hdr_session("smpte2084").await;
    real_hdr_session("arib-std-b67").await;
}

#[cfg(unix)]
async fn real_hdr_session(transfer: &str) {
    let Some(device) = std::env::var_os("PLAYBACK_TEST_VAAPI_DEVICE").map(PathBuf::from) else {
        return;
    };
    let ffmpeg =
        PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").expect("PLAYBACK_TEST_FFMPEG"));
    let ffprobe =
        PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").expect("PLAYBACK_TEST_FFPROBE"));
    let vaapi = hardware::vaapi(&ffmpeg, &device, true).await;
    assert!(vaapi.encode, "the device must encode H.264");
    assert!(
        vaapi.tonemap || vaapi.placebo,
        "the device must tone map on the GPU: {vaapi:?}"
    );
    let root = tempfile::tempdir().unwrap();
    let fixture = root.path().join("hdr10.mkv");
    let source = format!("testsrc2=size=1280x720:rate=24,format=yuv420p10le,setparams=color_primaries=bt2020:color_trc={transfer}:colorspace=bt2020nc:range=tv");
    let mut params = format!("profile=main10:repeat-headers=1:colorprim=bt2020:transfer={transfer}:colormatrix=bt2020nc:keyint=24:log-level=error");
    if transfer == "smpte2084" {
        params.push_str(":hdr10=1:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,50):max-cll=1000,400");
    }
    let status = Command::new(&ffmpeg)
        .args([
            "-v", "error", "-f", "lavfi", "-i",
            &source,
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000", "-t", "4",
            "-map", "0:v:0", "-map", "1:a:0", "-c:v", "libx265", "-preset", "ultrafast", "-x265-params",
            &params,
            "-c:a", "aac",
        ])
        .arg(&fixture)
        .status()
        .await
        .unwrap();
    assert!(status.success());
    let bytes = tokio::fs::read(&fixture).await.unwrap();
    let router = axum::Router::new().route(
        "/hdr10.mkv",
        axum::routing::get(move || {
            let bytes = bytes.clone();
            async move { bytes }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hdr10.mkv", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let media = root.path().join("media");
    let wrapper = root.path().join("ffmpeg-wrapper.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.attempts\"\nexec \"{}\" \"$@\"\n",
            ffmpeg.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let manager = PlaybackManager::new_with_hardware(
        Config {
            ffmpeg: wrapper.clone(),
            ffprobe: ffprobe.clone(),
            root: media.clone(),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        },
        None,
        Some(device),
    );
    manager.vaapi_ready.set(vaapi).unwrap();
    let response = manager
        .start_with_permit(url, HashMap::new(), 0.0, None, false, false, None)
        .await
        .unwrap();
    assert_eq!(response.video_mode, "encode");
    let attempts = std::fs::read_to_string(wrapper.with_extension("sh.attempts")).unwrap();
    // Exclude device probes using the embedded bitstream.
    let attempts = attempts
        .lines()
        .filter(|line| line.contains(" -i ") && !line.contains(" -i pipe:0"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(attempts.lines().count(), 1, "no fallback: {attempts}");
    let use_vulkan = vaapi.vulkan_hevc
        && std::env::var("VAAPI_PROFILE").as_deref() != Ok("vaapi");
    if use_vulkan {
        assert!(attempts.contains("-init_hw_device drm=dr:"), "{attempts}");
        assert!(attempts.contains("-init_hw_device vulkan=viptv@dr"), "{attempts}");
        assert!(attempts.contains("-c:v h264_vulkan"), "{attempts}");
        if matches!(
            std::env::var("VAAPI_PROFILE").as_deref(),
            Ok("throughput" | "rx7900xt-throughput")
        ) {
            assert!(attempts.contains("-threads 12"));
            assert!(attempts.contains("-async_depth 6"));
            assert!(!attempts.contains("-hwaccel vulkan"));
        } else {
            assert!(attempts.contains("-hwaccel vulkan"));
        }
        assert!(attempts.contains("lut_type=normalized"));
        assert!(attempts.contains(if transfer == "smpte2084" { "pq-mobius" } else { "hlg-mobius" }));
        assert!(!attempts.contains("hwdownload"));
    } else {
        assert!(attempts.contains("-c:v h264_vaapi"));
    }
    assert!(
        attempts.contains("tonemap_vaapi") || attempts.contains("libplacebo"),
        "{attempts}"
    );
    let dir = media.join(&response.id);
    let segment = dir.join("segment-000000000.ts");
    let output = Command::new(&ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,profile,level,pix_fmt,color_transfer,color_primaries,color_space",
            "-of",
            "json",
        ])
        .arg(&segment)
        .output()
        .await
        .unwrap();
    let probed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let stream = &probed["streams"][0];
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(stream["profile"], "Main");
    assert_eq!(stream["level"], 40);
    assert!(Command::new(&ffmpeg)
        .args(["-v", "error", "-xerror", "-i"])
        .arg(&segment)
        .args(["-f", "null", "-"])
        .status().await.unwrap().success());
    assert_eq!(stream["pix_fmt"], "yuv420p");
    assert_eq!(stream["color_transfer"], "bt709");
    assert_eq!(stream["color_primaries"], "bt709");
    assert!(manager.stop(&response.id).await);
    manager.shutdown().await;
    server.abort();
    let _ = server.await;
}
