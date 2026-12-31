use super::*;

#[test]
fn throttle_tracks_only_fetched_av_segments_and_uses_hysteresis() {
    let mut throttle = Throttle::on_demand();
    // Playlists, captions and malformed names never move the resume point.
    for file in ["index.m3u8", "index_vtt.m3u8", "index7.vtt", "segment-1.ts"] {
        throttle.observe(file);
    }
    assert_eq!(segment_number("segment-000000012.ts"), Some(12));
    assert_eq!(segment_number("segment-1.ts"), None);
    assert_eq!(throttle.transition(HLS_THROTTLE_AHEAD_SEGMENTS), None);
    assert_eq!(
        throttle.transition(HLS_THROTTLE_AHEAD_SEGMENTS + 1),
        Some(true),
        "an encoder past the throttle point must be suspended"
    );
    throttle.observe("segment-000000040.ts");
    // An older fetch (another viewer, a retry) never moves the point back.
    throttle.observe("segment-000000003.ts");
    assert_eq!(throttle.transition(40 + HLS_THROTTLE_AHEAD_SEGMENTS), None);
    assert_eq!(
        throttle.transition(40 + HLS_THROTTLE_AHEAD_SEGMENTS + 1),
        Some(true)
    );
    // The pause point stays inside the advertised rolling window, and resuming
    // needs real catch-up, not a single fetch.
    const {
        assert!(HLS_THROTTLE_AHEAD_SEGMENTS < (HLS_WINDOW_SECONDS / HLS_SEGMENT_SECONDS) as u64);
        assert!(HLS_THROTTLE_RESUME_SEGMENTS < HLS_THROTTLE_AHEAD_SEGMENTS);
    }
    assert!(!Throttle::default().holding());
}

#[cfg(target_os = "linux")]
fn child_state(pid: u32) -> char {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    stat.rsplit_once(") ").unwrap().1.chars().next().unwrap()
}

#[cfg(target_os = "linux")]
async fn wait_state(pid: u32, reached: impl Fn(char) -> bool, expected: &str) {
    timeout(Duration::from_secs(10), async {
        while !reached(child_state(pid)) {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the encoder must be {expected}"));
}

/// SIGSTOP/SIGCONT really suspend the child, the stall watchdog is told to
/// wait, and a suspended child still dies on the normal cleanup path.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn throttle_suspends_resumes_and_still_kills_the_encoder() {
    let mut child = Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();
    let mut throttle = Throttle::on_demand();
    throttle.apply(&child, HLS_THROTTLE_AHEAD_SEGMENTS + 1);
    assert!(throttle.holding());
    wait_state(pid, |state| state == 'T', "stopped").await;
    throttle.observe("segment-000000100.ts");
    throttle.apply(&child, 100 + HLS_THROTTLE_RESUME_SEGMENTS);
    wait_state(pid, |state| state != 'T', "running again").await;
    assert!(
        throttle.holding(),
        "a resumed input gets a grace period before the stall watchdog"
    );
    throttle.apply(&child, 200 + HLS_THROTTLE_AHEAD_SEGMENTS);
    wait_state(pid, |state| state == 'T', "stopped again").await;
    child.start_kill().unwrap();
    assert!(!timeout(Duration::from_secs(3), child.wait())
        .await
        .expect("a suspended encoder must still die on cleanup")
        .unwrap()
        .success());
}

/// A long on-demand source remuxes far faster than realtime. The encoder must
/// pause near the viewer instead of rolling the window past it, survive the
/// stall watchdog while paused, resume as soon as the viewer catches up and
/// pause again with the viewer's next segment still listed.
#[cfg(unix)]
#[tokio::test]
#[ignore = "requires real FFmpeg/ffprobe binaries"]
async fn on_demand_encoding_pauses_ahead_of_the_viewer_and_resumes() {
    let ffmpeg =
        PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").expect("PLAYBACK_TEST_FFMPEG"));
    let ffprobe =
        PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").expect("PLAYBACK_TEST_FFPROBE"));
    let root = tempfile::tempdir().unwrap();
    let fixture = root.path().join("movie.mkv");
    let status = Command::new(&ffmpeg)
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x180:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "150",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "24",
            // A realistic 2 Mbit/s, so buffered socket data is a realistic
            // number of seconds when a suspended encoder resumes.
            "-b:v",
            "2M",
            "-minrate",
            "2M",
            "-maxrate",
            "2M",
            "-bufsize",
            "2M",
            "-x264-params",
            "nal-hrd=cbr",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-shortest",
        ])
        .arg(&fixture)
        .status()
        .await
        .unwrap();
    assert!(status.success());
    let bytes = tokio::fs::read(&fixture).await.unwrap();
    // A network-bound source (~1.6 MB/s, about six times realtime for this
    // fixture) rather than an instant local read.
    let router = axum::Router::new().route(
        "/movie.mkv",
        axum::routing::get(move || {
            let bytes = bytes.clone();
            async move {
                axum::body::Body::from_stream(async_stream::stream! {
                    for chunk in bytes.chunks(16 * 1024) {
                        sleep(Duration::from_millis(10)).await;
                        yield Ok::<_, std::io::Error>(axum::body::Bytes::copy_from_slice(chunk));
                    }
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/movie.mkv", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let arguments = root.path().join("ffmpeg-arguments.txt");
    let wrapper = root.path().join("ffmpeg-wrapper.sh");
    crate::scripts::install_script(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nexec \"{}\" \"$@\"\n",
            arguments.display(),
            ffmpeg.display()
        ),
    );
    let media = root.path().join("media");
    let manager = PlaybackManager::new(Config {
        ffmpeg: wrapper,
        ffprobe,
        root: media.clone(),
        max_sessions: 1,
        // The reaper ticks at min(ttl, 1s); keep the production cadence.
        ttl: Duration::from_secs(60),
    });
    let response = manager
        .start_with_permit(url, HashMap::new(), 0.0, None, false, false, None)
        .await
        .unwrap();
    assert_eq!(response.video_mode, "copy");
    let args = tokio::fs::read_to_string(&arguments).await.unwrap();
    let args: Vec<_> = args.lines().collect();
    assert!(
        !args.contains(&"-re"),
        "on-demand input is paced by its viewer, not by realtime: {args:?}"
    );
    let dir = media.join(&response.id);
    let capability = response.url.split('/').nth(3).unwrap().to_owned();
    let newest = || async { newest_segment(&dir).await.unwrap_or(0) };
    // Nobody fetches anything: the encoder must stop near the throttle point
    // instead of racing through the source.
    let paused = timeout(Duration::from_secs(30), async {
        loop {
            let before = newest().await;
            sleep(Duration::from_millis(2500)).await;
            let after = newest().await;
            if after > HLS_THROTTLE_AHEAD_SEGMENTS && after == before {
                return after;
            }
        }
    })
    .await
    .expect("the encoder must pause ahead of an idle viewer");
    assert!(
        paused < (HLS_WINDOW_SECONDS / HLS_SEGMENT_SECONDS) as u64,
        "the viewer's first segment must still be listed: {paused}"
    );
    // Longer than the 20s stall watchdog: a suspended encoder is not stalled.
    sleep(Duration::from_secs(21)).await;
    assert!(
        manager.input_running(&response.id).await,
        "the stall watchdog must not close a throttled session"
    );
    assert_eq!(newest().await, paused, "the encoder must stay suspended");
    let playlist = tokio::fs::read_to_string(dir.join("index.m3u8"))
        .await
        .unwrap();
    assert!(
        playlist.contains("#EXT-X-MEDIA-SEQUENCE:0") || !playlist.contains("#EXT-X-MEDIA-SEQUENCE"),
        "no segment may have left the window while paused"
    );
    // The viewer catches up: fetching near the edge resumes the encoder.
    let file = format!("segment-{paused:09}.ts");
    assert!(manager
        .serve(&response.id, &capability, &file)
        .await
        .is_ok());
    let repaused = timeout(Duration::from_secs(30), async {
        loop {
            let before = newest().await;
            sleep(Duration::from_millis(2500)).await;
            let after = newest().await;
            if after > paused && after == before {
                return after;
            }
        }
    })
    .await
    .expect("the encoder must resume once the viewer catches up, then pause again");
    assert!(
        repaused - paused < (HLS_WINDOW_SECONDS / HLS_SEGMENT_SECONDS) as u64,
        "the viewer's next segment must still be listed: {paused} -> {repaused}"
    );
    assert!(manager.input_running(&response.id).await);
    assert!(manager.stop(&response.id).await);
    manager.shutdown().await;
    server.abort();
    let _ = server.await;
}

#[test]
fn vod_prefix_cleanup_trails_the_furthest_fetch_without_repeats() {
    let mut throttle = Throttle::on_demand();
    let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    for i in 0..100u64 {
        playlist.push_str(&format!("#EXTINF:2.000000,\nsegment-{i:09}.ts\n"));
    }
    throttle.apply_playlist(&playlist);
    assert!(
        throttle.take_pending_deletions().is_empty(),
        "nothing is reclaimed before the viewer fetches"
    );
    // A deep fetch marks ~162s consumed; only media ending more than the
    // grace period behind it (end < 102s, segments 0..=49) is reclaimed.
    throttle.observe("segment-000000080.ts");
    throttle.apply_playlist(&playlist);
    let pending = throttle.take_pending_deletions();
    assert_eq!(pending.len(), 50);
    assert_eq!(
        pending.first().map(String::as_str),
        Some("segment-000000000.ts")
    );
    assert_eq!(
        pending.last().map(String::as_str),
        Some("segment-000000049.ts")
    );
    // Re-applying the same playlist must not queue the same files again.
    throttle.apply_playlist(&playlist);
    assert!(throttle.take_pending_deletions().is_empty());
    // Catching up reclaims the next contiguous prefix only.
    throttle.observe("segment-000000090.ts");
    throttle.apply_playlist(&playlist);
    let pending = throttle.take_pending_deletions();
    assert_eq!(
        pending.first().map(String::as_str),
        Some("segment-000000050.ts")
    );
}

#[test]
fn fragmented_mp4_segments_count_toward_throttle_and_cleanup() {
    assert_eq!(segment_number("segment-000000012.m4s"), Some(12));
    assert_eq!(segment_number("init.mp4"), None);
    let mut throttle = Throttle::on_demand();
    let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    for i in 0..80u64 {
        playlist.push_str(&format!("#EXTINF:2.000000,\nsegment-{i:09}.m4s\n"));
    }
    throttle.observe("segment-000000070.m4s");
    throttle.apply_playlist(&playlist);
    assert!(
        !throttle.take_pending_deletions().is_empty(),
        "fMP4 VOD sessions reclaim the watched prefix too"
    );
}

#[test]
fn completed_long_features_still_reclaim_after_a_deep_seek() {
    let mut throttle = Throttle::on_demand();
    // A two-hour feature is thousands of segments; the timeline must outlive
    // any fixed tail window or a deep seek in a completed playlist would stall
    // prefix cleanup for the rest of the session.
    let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-ENDLIST\n");
    let mut body = String::new();
    for i in 0..4000u64 {
        body.push_str(&format!("#EXTINF:2.000000,\nsegment-{i:09}.ts\n"));
    }
    playlist.push_str(&body);
    throttle.apply_playlist(&playlist);
    throttle.observe("segment-000000200.ts");
    throttle.apply_playlist(&playlist);
    let pending = throttle.take_pending_deletions();
    assert_eq!(
        pending.len(),
        170,
        "ends 2..=340s lie behind the 342s watermark"
    );
    assert_eq!(
        pending.last().map(String::as_str),
        Some("segment-000000169.ts")
    );
}

#[test]
fn caption_cleanup_uses_caption_durations_and_retains_the_current_grace_window() {
    let mut throttle = Throttle::on_demand();
    let av = (0..100).fold(String::from("#EXTM3U\n"), |mut s, i| {
        s.push_str(&format!("#EXTINF:2,\nsegment-{i:09}.ts\n"));
        s
    });
    throttle.apply_playlist(&av);
    throttle.observe("segment-000000080.ts");
    throttle.apply_playlist(&av);
    throttle.take_pending_deletions();
    let captions =
        "#EXTM3U\n#EXTINF:0.5,\nindex0.vtt\n#EXTINF:4,\nindex1.vtt\n#EXTINF:100,\nindex2.vtt\n";
    throttle.apply_caption_playlist(captions);
    assert_eq!(
        throttle.take_pending_deletions(),
        ["index0.vtt", "index1.vtt"]
    );
    throttle.apply_caption_playlist(captions);
    assert!(throttle.take_pending_deletions().is_empty());
}

#[tokio::test]
async fn subtitle_enabled_vod_stays_inside_the_cache_watchdog_during_long_consumption() {
    let dir = tempfile::tempdir().unwrap();
    let mut throttle = Throttle::on_demand();
    let mut produced = 0;
    let mut av = String::from("#EXTM3U\n");
    let mut captions = av.clone();
    for consumed in 0..600u64 {
        while produced <= (consumed + 20).min(599) {
            let video = format!("segment-{produced:09}.ts");
            let text = format!("index{produced}.vtt");
            tokio::fs::write(dir.path().join(&video), [0x47; 188])
                .await
                .unwrap();
            tokio::fs::write(dir.path().join(&text), "WEBVTT\n\n")
                .await
                .unwrap();
            av.push_str(&format!("#EXTINF:2,\n{video}\n"));
            captions.push_str(&format!("#EXTINF:2,\n{text}\n"));
            produced += 1;
        }
        tokio::fs::write(dir.path().join("index.m3u8"), &av)
            .await
            .unwrap();
        tokio::fs::write(dir.path().join("index_vtt.m3u8"), &captions)
            .await
            .unwrap();
        throttle.observe(&format!("segment-{consumed:09}.ts"));
        hls::reclaim_vod_prefix(dir.path(), &mut throttle).await;
        assert!(
            cache_safe(dir.path(), None).await,
            "AV/VTT cache exceeded the unchanged watchdog at segment {consumed}"
        );
        assert!(
            dir.path().join(format!("index{consumed}.vtt")).exists(),
            "current caption was deleted"
        );
    }
    assert!(!dir.path().join("index0.vtt").exists());
    assert!(dir.path().join("index599.vtt").exists());
}

#[test]
fn caption_cleanup_does_not_delete_current_vtt_when_av_buffers_75s_ahead() {
    // Reproduces the live ~2-minute failure: hls.js prefetches AV up to 75s
    // ahead (segment 100 = 202s) while its subtitle loader is at ~128s
    // (index64.vtt). index64.vtt must NOT be deleted out from under it.
    let mut throttle = Throttle::on_demand();
    let av = (0..120).fold(String::from("#EXTM3U\n"), |mut s, i| {
        s.push_str(&format!("#EXTINF:2,\nsegment-{i:09}.ts\n"));
        s
    });
    let captions = (0..120).fold(String::from("#EXTM3U\n"), |mut s, i| {
        s.push_str(&format!("#EXTINF:2,\nindex{i}.vtt\n"));
        s
    });
    throttle.apply_playlist(&av);
    throttle.observe("segment-000000100.ts"); // 202s AV buffered
    throttle.observe("index63.vtt"); // 128s captions consumed
    throttle.apply_playlist(&av);
    throttle.take_pending_deletions();
    throttle.apply_caption_playlist(&captions);
    let deleted = throttle.take_pending_deletions();
    assert!(
        !deleted.iter().any(|f| f == "index64.vtt"),
        "next caption segment index64.vtt must not be deleted when AV is buffered 75s ahead: {deleted:?}"
    );
    assert!(
        throttle.caption_deleted_below() <= 64,
        "caption_deleted_below {} must remain <= 64",
        throttle.caption_deleted_below()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn buffered_vod_can_reload_its_six_second_segment_after_crossing_the_soft_limit() {
    for (mbps, fetched) in [(34, 15), (34, 25), (50, 20), (4, 25)] {
        let root = tempfile::tempdir().unwrap();
        let manager = scripted_probe(
            root.path(),
            r#"printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360,"pix_fmt":"yuv420p","profile":"High","level":31,"avg_frame_rate":"25/1","r_frame_rate":"25/1","field_order":"progressive"}],"format":{"format_name":"mov,mp4","duration":"86"}}'"#,
        );
        let bytes = mbps * 250_000;
        crate::scripts::install_script(
            &root.path().join("missing-ffmpeg"),
            format!(
                r#"#!/bin/sh
set -eu
for last do :; done
dir=${{last%/*}}
printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n' > "$last.tmp"
i=0
while test "$i" -lt 43; do
    name=$(printf 'segment-%09d.m4s' "$i")
    truncate -s {bytes} "$dir/$name"
    printf '#EXTINF:2.0,\n%s\n' "$name" >> "$last.tmp"
    i=$((i+1))
done
printf '#EXT-X-ENDLIST\n' >> "$last.tmp"
mv "$last.tmp" "$last"
"#
            ),
        );
        let output = manager
            .start(
                "https://fixture.invalid/input".into(),
                HashMap::new(),
                0.0,
                Some(Capabilities {
                    receiver: Some(Receiver::default()),
                    ..Default::default()
                }),
                false,
            )
            .await
            .unwrap();
        let capability = output.url.split('/').nth(3).unwrap();
        for i in 0..fetched {
            let file = format!("segment-{i:09}.m4s");
            assert!(manager.serve(&output.id, capability, &file).await.is_ok());
        }
        manager.throttle().await;
        let file = manager
            .serve(&output.id, capability, "segment-000000003.m4s")
            .await;
        assert!(
            file.is_ok(),
            "{mbps} Mbps, {} seconds prefetched",
            fetched * 2
        );
        let playlist = super::audio_policy::served(&manager, &output, "index.m3u8").await;
        assert!(String::from_utf8(playlist)
            .unwrap()
            .contains("#EXT-X-MEDIA-SEQUENCE:0\n"));
        manager
            .serve(&output.id, capability, "segment-000000042.m4s")
            .await
            .unwrap();
        manager.throttle().await;
        assert!(!manager.timeline_origin_available(&output.id).await);
        assert!(manager.stop(&output.id).await);
        manager.shutdown().await;
    }
}

#[tokio::test]
async fn soft_pressure_keeps_buffered_video_and_captions_when_storage_is_available() {
    let dir = tempfile::tempdir().unwrap();
    let mut throttle = Throttle::on_demand();
    let segment_bytes = 16 * 1024 * 1024u64;
    let mut av = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    let mut captions = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    for i in 0..30u64 {
        let video = format!("segment-{i:09}.ts");
        let file = std::fs::File::create(dir.path().join(&video)).unwrap();
        file.set_len(segment_bytes).unwrap();
        av.push_str(&format!("#EXTINF:2.000000,\n{video}\n"));

        let text = format!("index{i}.vtt");
        tokio::fs::write(dir.path().join(&text), "WEBVTT\n\n")
            .await
            .unwrap();
        captions.push_str(&format!("#EXTINF:2.000000,\n{text}\n"));
    }
    tokio::fs::write(dir.path().join("index.m3u8"), &av)
        .await
        .unwrap();
    tokio::fs::write(dir.path().join("index_vtt.m3u8"), &captions)
        .await
        .unwrap();

    throttle.observe("segment-000000024.ts");
    hls::reclaim_vod_prefix(dir.path(), &mut throttle).await;

    let mut remaining_bytes = 0u64;
    for i in 0..30u64 {
        let path = dir.path().join(format!("segment-{i:09}.ts"));
        if let Ok(meta) = tokio::fs::metadata(&path).await {
            remaining_bytes += meta.len();
        }
        assert!(
            dir.path().join(format!("index{i}.vtt")).exists(),
            "byte-pressure trim must not delete caption index{i}.vtt"
        );
    }
    assert_eq!(remaining_bytes, 30 * segment_bytes);
    assert!(cache_safe(dir.path(), None).await);
    assert!(dir.path().join("segment-000000000.ts").exists());
}

#[tokio::test]
async fn byte_pressure_stops_at_min_delete_grace_under_80mbps_load() {
    let dir = tempfile::tempdir().unwrap();
    let mut throttle = Throttle::on_demand();
    let segment_bytes = 20 * 1024 * 1024u64;
    let mut av = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    let mut captions = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    for i in 0..8u64 {
        let video = format!("segment-{i:09}.ts");
        let file = std::fs::File::create(dir.path().join(&video)).unwrap();
        file.set_len(segment_bytes).unwrap();
        av.push_str(&format!("#EXTINF:2.000000,\n{video}\n"));

        let text = format!("index{i}.vtt");
        tokio::fs::write(dir.path().join(&text), "WEBVTT\n\n")
            .await
            .unwrap();
        captions.push_str(&format!("#EXTINF:2.000000,\n{text}\n"));
    }
    tokio::fs::write(dir.path().join("index.m3u8"), &av)
        .await
        .unwrap();
    tokio::fs::write(dir.path().join("index_vtt.m3u8"), &captions)
        .await
        .unwrap();

    throttle.observe("segment-000000007.ts");
    hls::reclaim_vod_with_space(dir.path(), &mut throttle, |_| {
        Some(hls::MediaSpace {
            capacity: 256 * 1024 * 1024,
            available: 0,
        })
    })
    .await;

    let min_preserved = 1;
    for i in 0..min_preserved {
        assert!(
            !dir.path().join(format!("segment-{i:09}.ts")).exists(),
            "watched segment {i} older than min delete grace should be trimmed"
        );
    }
    let mut remaining_bytes = 0u64;
    for i in min_preserved..8u64 {
        let path = dir.path().join(format!("segment-{i:09}.ts"));
        assert!(
            path.exists(),
            "12s tail and unconsumed segment {i} must be preserved"
        );
        remaining_bytes += tokio::fs::metadata(&path).await.unwrap().len();
    }
    for i in 0..8u64 {
        assert!(dir.path().join(format!("index{i}.vtt")).exists());
    }
    assert_eq!(remaining_bytes, 7 * segment_bytes);
    assert!(remaining_bytes < hls::HLS_CACHE_MAX_BYTES);
    assert!(cache_safe(dir.path(), None).await);
}
