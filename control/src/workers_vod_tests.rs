use super::*;

fn vod() -> CreateSession {
    let mut request = tests::request(640);
    request.input.live = false;
    request
}

fn receiver_vod(width: u32, level: u32) -> CreateSession {
    let mut request = tests::request(width);
    request.input.live = false;
    request.output.receiver = Some(crate::protocol::Receiver {
        video: vec![crate::protocol::ReceiverVideo {
            codec: "h264".into(),
            max_width: Some(width),
            max_height: request.output.max_height,
            max_level: Some(level),
            ten_bit: false,
            hdr: false,
            hdr_formats: vec![],
        }],
        ..Default::default()
    });
    request
}

async fn wait_for_watchdog(workers: &Workers) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while workers.engine.available_output_slots() == 0 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
}

fn producer(root: &tempfile::TempDir, copy: &str, encode: &str) {
    crate::scripts::install_script(
        &root.path().join("encoder"),
        format!(
            r#"#!/bin/sh
set -eu
case " $* " in
    *" framecrc "*) printf '#tb 0: 1/1000\n#media_type 0: video\n0, 4000, 4000, 40, 5000, 0x1234\n'; exit 0 ;;
esac
for last do :; done
if [ "${{last##*/}}" = "%v.m3u8" ]; then
    last=${{last%/*}}/index.m3u8
    printf audio > "${{last%/*}}/segment-audio-000000000.m4s"
    printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsegment-audio-000000000.m4s\n' > "${{last%/*}}/audio.m3u8"
fi
segment=${{last%/*}}/segment-000000000.ts
target=6
printf 'fixture' > "$segment"
case " $* " in
    *" -c:v copy "*) printf c >> "$0.count"; {copy} ;;
    *) printf e >> "$0.count"; {encode} ;;
esac
printf '#EXTM3U\n#EXT-X-TARGETDURATION:%s\n#EXTINF:%s,\nsegment-000000000.ts\n' "$target" "$target" > "$last.tmp"
mv "$last.tmp" "$last"
exec sleep 30
"#
        ),
    );
}

fn attempts(root: &tempfile::TempDir) -> String {
    std::fs::read_to_string(root.path().join("encoder.count")).unwrap()
}

fn output_dir(root: &tempfile::TempDir) -> std::path::PathBuf {
    std::fs::read_dir(root.path().join("media"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}

async fn fetch(workers: &Arc<Workers>, url: &str, method: &str) -> (u16, String) {
    use tower::ServiceExt;
    let app = crate::api::router(crate::api::Api {
        workers: workers.clone(),
        ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        media_healthy: true,
        media_origins: Arc::from([]),
    });
    let request = axum::http::Request::builder()
        .method(method)
        .uri(url)
        .body(axum::body::Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn late_gop_growth_retires_the_shared_copy_and_the_next_viewer_skips_it() {
    let (root, workers, principal) = tests::fixture(false).await;
    producer(&root, "target=6", "target=2");
    let now = crate::key_api::now().unwrap() as u64;
    let first = workers
        .create(&principal, &vod(), "first", now)
        .await
        .unwrap();
    let second = workers
        .create(&principal, &vod(), "second", now)
        .await
        .unwrap();
    let output = workers.delivery(&principal, &first, now).unwrap().unwrap();
    let other = workers.delivery(&principal, &second, now).unwrap().unwrap();
    let (status, text) = fetch(&workers, &output.url, "GET").await;
    assert_eq!(status, 200);
    assert!(text.contains("#EXT-X-TARGETDURATION:6\n"));
    let dir = output_dir(&root);
    std::fs::write(dir.join("segment-000000001.ts"), "fixture").unwrap();
    std::fs::write(dir.join("index.m3u8"), "#EXTM3U\n#EXT-X-TARGETDURATION:9\n#EXTINF:6,\nsegment-000000000.ts\n#EXTINF:9,\nsegment-000000001.ts\n").unwrap();
    let (status, body) = fetch(&workers, &output.url, "GET").await;
    assert_eq!(status, 406);
    assert!(body.contains("compatible_delivery_required"));
    workers.reap(now).await.unwrap();
    for id in [&first.id, &second.id] {
        let failed = workers
            .sessions
            .lock()
            .unwrap()
            .get(&principal, id, now)
            .unwrap();
        assert_eq!(failed.status, Status::Failed);
        assert_eq!(
            failed.error_code.as_deref(),
            Some("compatible_delivery_required")
        );
    }
    for method in ["HEAD", "GET"] {
        assert_eq!(fetch(&workers, &output.url, method).await.0, 406);
        let foreign = other.url.replace(&second.id, &first.id);
        assert_eq!(fetch(&workers, &foreign, method).await.0, 401);
    }
    workers
        .sessions
        .lock()
        .unwrap()
        .release(&principal, &second.id, now)
        .unwrap();
    assert_eq!(fetch(&workers, &other.url, "GET").await.0, 401);
    let next = workers
        .create(&principal, &vod(), "retry", now)
        .await
        .unwrap();
    let recovery = workers.delivery(&principal, &next, now).unwrap().unwrap();
    assert_ne!(next.job_id, first.job_id);
    assert_eq!(recovery.video_mode, "encode");
    let (status, text) = fetch(&workers, &recovery.url, "GET").await;
    assert_eq!(status, 200);
    assert!(text.contains("#EXT-X-TARGETDURATION:2\n"));
    assert_eq!(attempts(&root), "ce");
    let token = output.url.split('/').nth(3).unwrap();
    assert_eq!(
        workers
            .media_target(&first.id, token, first.expires_at)
            .await
            .unwrap_err(),
        "media_unauthorized"
    );
    workers
        .credentials
        .revoke(tests::BOOTSTRAP, &principal.key.id)
        .unwrap();
    assert_eq!(fetch(&workers, &output.url, "HEAD").await.0, 401);
    workers.shutdown().await;
}

#[tokio::test]
async fn the_segment_ceiling_applies_before_the_first_playlist_is_published() {
    let (root, workers, principal) = tests::fixture(false).await;
    producer(&root, r#"truncate -s 33554433 "$segment""#, "target=2");
    let viewer = workers
        .create(&principal, &vod(), "large", 0)
        .await
        .unwrap();
    let delivery = workers.delivery(&principal, &viewer, 1).unwrap().unwrap();
    assert_eq!(delivery.video_mode, "encode");
    assert_eq!(attempts(&root), "ce");
    assert_eq!(workers.engine.active_count().await, 1);
    workers.shutdown().await;
}

#[tokio::test]
async fn late_oversized_segments_require_compatible_delivery_even_after_the_watchdog_runs() {
    for wait in [false, true] {
        let (root, workers, principal) = tests::fixture(false).await;
        producer(&root, "target=6", "target=2");
        let now = crate::key_api::now().unwrap() as u64;
        let first = workers
            .create(&principal, &vod(), "first", now)
            .await
            .unwrap();
        let output = workers.delivery(&principal, &first, now).unwrap().unwrap();
        let dir = output_dir(&root);
        std::fs::File::create(dir.join("segment-000000001.ts"))
            .unwrap()
            .set_len(33554433)
            .unwrap();
        std::fs::write(dir.join("index.m3u8"), "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nsegment-000000000.ts\n#EXTINF:6,\nsegment-000000001.ts\n").unwrap();
        if wait {
            wait_for_watchdog(&workers).await;
            workers.reap(now + 1).await.unwrap();
        }
        assert_eq!(fetch(&workers, &output.url, "HEAD").await.0, 406);
        workers.reap(now + 1).await.unwrap();
        let next = workers
            .create(&principal, &vod(), "next", now + 2)
            .await
            .unwrap();
        assert_eq!(
            workers
                .delivery(&principal, &next, now + 2)
                .unwrap()
                .unwrap()
                .video_mode,
            "encode"
        );
        assert_eq!(attempts(&root), "ce");
        workers.shutdown().await;
    }
}

#[tokio::test]
async fn recovery_requires_automatic_conversion_an_accepted_h264_level_and_an_encoder_slot() {
    for (case, expected) in [
        ("audio", "unsupported_output"),
        ("capacity", "encoder_capacity"),
        ("level", "unsupported_output"),
    ] {
        let (root, workers, principal) = tests::fixture(false).await;
        let mut request = vod();
        match case {
            "audio" => request.output.conversion = Conversion::Audio,
            "capacity" => workers
                .sessions
                .lock()
                .unwrap()
                .limit_video_encodes(Some(0)),
            _ => request = receiver_vod(640, 31),
        }
        producer(&root, "target=9", "target=2");
        for key in ["first", "again"] {
            let error = workers
                .create(&principal, &request, key, 0)
                .await
                .unwrap_err();
            assert_eq!(error, expected, "{case}");
            workers.reap(1).await.unwrap();
            assert_eq!(attempts(&root), "c", "{case}");
            assert_eq!(workers.available(&principal, 1).unwrap().outputs, 1);
        }
        workers.shutdown().await;
    }
}

#[tokio::test]
async fn cancelling_a_shared_recovery_reaps_its_only_producer_before_releasing_quota() {
    let (root, workers, principal) = tests::fixture(false).await;
    producer(&root, "target=8", "exec sleep 30");
    let prepared = workers
        .create_prepared(&principal, &vod(), "start", 0)
        .await
        .unwrap();
    let activation = {
        let workers = workers.clone();
        let principal = principal.clone();
        tokio::spawn(async move { workers.activate(&principal, &prepared.id, 0).await })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while std::fs::read_to_string(root.path().join("encoder.count"))
            .as_deref()
            .ok()
            != Some("ce")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let joined = workers.create(&principal, &vod(), "join", 1).await.unwrap();
    assert_eq!(joined.status, Status::Starting);
    assert_eq!(workers.engine.upstream_connections(), 1);
    activation.abort();
    assert!(activation.await.unwrap_err().is_cancelled());
    assert_eq!(workers.available(&principal, 1).unwrap().outputs, 0);
    workers.reap(2).await.unwrap();
    assert_eq!(workers.available(&principal, 2).unwrap().outputs, 1);
    assert_eq!(workers.engine.upstream_connections(), 0);
    assert_eq!(
        std::fs::read_dir(root.path().join("media"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(attempts(&root), "ce");
    workers.shutdown().await;
}

#[tokio::test]
async fn a_failed_encode_stops_after_one_retry_and_copy_can_return_after_the_evidence_expires() {
    let (root, workers, principal) = tests::fixture(false).await;
    producer(&root, "target=8", "exit 7");
    let error = workers
        .create(&principal, &vod(), "first", 0)
        .await
        .unwrap_err();
    assert_eq!(error, "processing_failed");
    assert_eq!(attempts(&root), "ce");
    workers.reap(1).await.unwrap();
    producer(&root, "target=6", "exit 7");
    let viewer = workers
        .create(&principal, &vod(), "fresh", 301)
        .await
        .unwrap();
    assert_eq!(
        workers
            .delivery(&principal, &viewer, 301)
            .unwrap()
            .unwrap()
            .video_mode,
        "copy"
    );
    assert_eq!(attempts(&root), "cec");
    workers.shutdown().await;
}

#[tokio::test]
async fn auto_recovers_into_the_matching_encode_even_at_the_encoder_limit() {
    for release in [false, true] {
        let (root, workers, mut principal) = tests::fixture_with_outputs(false, 2).await;
        principal.key.spec.quotas.inputs = 2;
        workers
            .sessions
            .lock()
            .unwrap()
            .limit_video_encodes(Some(1));
        producer(&root, "target=8", "target=2");
        let mut explicit = vod();
        explicit.output.conversion = Conversion::Video;
        let existing = workers
            .create(&principal, &explicit, "video", 0)
            .await
            .unwrap();
        if release {
            workers
                .sessions
                .lock()
                .unwrap()
                .release(&principal, &existing.id, 1)
                .unwrap();
        }
        let viewer = workers.create(&principal, &vod(), "auto", 2).await.unwrap();
        assert_eq!(viewer.job_id, existing.job_id);
        assert_eq!(viewer.status, Status::Ready);
        assert_eq!(
            workers
                .delivery(&principal, &viewer, 2)
                .unwrap()
                .unwrap()
                .video_mode,
            "encode"
        );
        assert_eq!(attempts(&root), "ec");
        workers.reap(3).await.unwrap();
        assert_eq!(workers.available(&principal, 3).unwrap().outputs, 1);
        assert_eq!(workers.available(&principal, 3).unwrap().inputs, 1);
        assert_eq!(workers.engine.active_count().await, 1);
        workers.shutdown().await;
    }
}

#[tokio::test]
async fn a_new_viewer_cannot_join_a_copy_after_unread_video_or_audio_target_growth() {
    for (name, wait) in [
        ("index.m3u8", false),
        ("audio.m3u8", false),
        ("index.m3u8", true),
        ("audio.m3u8", true),
    ] {
        let (root, workers, principal) = tests::fixture(false).await;
        producer(&root, "target=6", "target=2");
        let mut request = vod();
        request.output.receiver = Some(crate::protocol::Receiver {
            demuxed_audio: true,
            ..Default::default()
        });
        let first = workers
            .create(&principal, &request, "first", 0)
            .await
            .unwrap();
        let path = output_dir(&root).join(name);
        let text = std::fs::read_to_string(&path).unwrap();
        let changed = text
            .replace("#EXT-X-TARGETDURATION:2", "#EXT-X-TARGETDURATION:9")
            .replace("#EXT-X-TARGETDURATION:6", "#EXT-X-TARGETDURATION:9");
        std::fs::write(path, changed).unwrap();
        if wait {
            wait_for_watchdog(&workers).await;
        }
        let next = workers
            .create(&principal, &request, "next", 1)
            .await
            .unwrap();
        assert_ne!(first.job_id, next.job_id);
        let original = workers
            .sessions
            .lock()
            .unwrap()
            .get(&principal, &first.id, 1)
            .unwrap();
        assert_eq!(
            original.error_code.as_deref(),
            Some("compatible_delivery_required")
        );
        assert_eq!(
            workers
                .delivery(&principal, &next, 1)
                .unwrap()
                .unwrap()
                .video_mode,
            "encode"
        );
        assert_eq!(attempts(&root), "ce");
        workers.shutdown().await;
    }
}

#[tokio::test]
async fn equal_copy_origins_skip_the_rejected_copy_but_preserve_distinct_seek_positions() {
    let (root, workers, mut principal) = tests::fixture_with_outputs(false, 2).await;
    principal.key.spec.quotas.inputs = 2;
    let mut request = vod();
    request.output.receiver = Some(crate::protocol::Receiver {
        hls_ts_only: true,
        ..Default::default()
    });
    producer(&root, "target=8", "target=2");
    for (key, position) in [("first", 4.5), ("next", 5.0)] {
        request.position_seconds = position;
        let viewer = workers.create(&principal, &request, key, 0).await.unwrap();
        let delivery = workers.delivery(&principal, &viewer, 0).unwrap().unwrap();
        assert_eq!(delivery.video_mode, "encode");
        assert_eq!(delivery.position, position);
    }
    assert_eq!(attempts(&root), "cee");
    workers.shutdown().await;
}

#[tokio::test]
async fn a_cached_join_checks_the_shared_copy_at_its_actual_keyframe() {
    let (root, workers, principal) = tests::fixture(false).await;
    let mut request = receiver_vod(640, 41);
    producer(&root, "target=6", "target=2");
    request.position_seconds = 4.5;
    let first = workers
        .create(&principal, &request, "first", 0)
        .await
        .unwrap();
    request.position_seconds = 5.0;
    let joined = workers
        .create(&principal, &request, "joined", 0)
        .await
        .unwrap();
    assert_eq!(first.job_id, joined.job_id);
    let path = output_dir(&root).join("index.m3u8");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(path, text.replace("DURATION:6", "DURATION:9")).unwrap();
    let fresh = workers
        .create(&principal, &request, "fresh", 1)
        .await
        .unwrap();
    assert_ne!(fresh.job_id, first.job_id);
    let delivery = workers.delivery(&principal, &fresh, 1).unwrap().unwrap();
    assert_eq!(delivery.video_mode, "encode");
    assert_eq!(delivery.position, 5.0);
    assert_eq!(attempts(&root), "ce");
    workers.shutdown().await;
}

#[tokio::test]
async fn viewers_with_different_receiver_maxima_share_a_recovery_that_fits_both() {
    let (root, workers, principal) = tests::fixture(false).await;
    producer(
        &root,
        r#"while ! test -f "$0.publish"; do sleep 0.01; done; target=9"#,
        "target=2",
    );
    let start = {
        let workers = workers.clone();
        let principal = principal.clone();
        tokio::spawn(async move {
            workers
                .create(&principal, &receiver_vod(640, 41), "first", 0)
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while !root.path().join("encoder.count").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let wider = receiver_vod(1920, 41);
    let second = workers
        .create(&principal, &wider, "second", 0)
        .await
        .unwrap();
    assert_eq!(second.status, Status::Starting);
    let limited = workers
        .create(&principal, &receiver_vod(1280, 31), "limited", 0)
        .await
        .unwrap();
    assert_eq!(limited.status, Status::Starting);
    let released = workers
        .create(&principal, &receiver_vod(1920, 31), "released", 0)
        .await
        .unwrap();
    workers
        .sessions
        .lock()
        .unwrap()
        .release(&principal, &released.id, 0)
        .unwrap();
    std::fs::write(root.path().join("encoder.publish"), "").unwrap();
    let first = start.await.unwrap().unwrap();
    let joined = workers
        .sessions
        .lock()
        .unwrap()
        .get(&principal, &second.id, 1)
        .unwrap();
    assert_eq!(first.job_id, joined.job_id);
    let denied = workers
        .sessions
        .lock()
        .unwrap()
        .get(&principal, &limited.id, 1)
        .unwrap();
    assert_eq!(denied.status, Status::Failed);
    assert_eq!(denied.error_code.as_deref(), Some("unsupported_output"));
    for (width, key) in [(1280, "limited-again"), (1920, "released-again")] {
        let retry = workers
            .create(&principal, &receiver_vod(width, 31), key, 2)
            .await;
        assert_eq!(retry.unwrap_err(), "unsupported_output");
    }
    assert_eq!(
        workers
            .delivery(&principal, &joined, 1)
            .unwrap()
            .unwrap()
            .video_mode,
        "encode"
    );
    assert_eq!(attempts(&root), "ce");
    workers.shutdown().await;
}

#[tokio::test]
async fn a_recovery_can_reclaim_an_unrelated_idle_encode_at_the_encoder_limit() {
    let (root, workers, mut principal) = tests::fixture_with_outputs(false, 2).await;
    principal.key.spec.quotas.inputs = 2;
    workers
        .sessions
        .lock()
        .unwrap()
        .limit_video_encodes(Some(1));
    producer(&root, "target=8", "target=2");
    let mut explicit = vod();
    explicit.output.conversion = Conversion::Video;
    explicit.input.url.push_str("/other");
    let old = workers
        .create(&principal, &explicit, "explicit", 0)
        .await
        .unwrap();
    workers
        .sessions
        .lock()
        .unwrap()
        .release(&principal, &old.id, 1)
        .unwrap();
    let next = workers.create(&principal, &vod(), "auto", 2).await.unwrap();
    assert_ne!(old.job_id, next.job_id);
    assert_eq!(next.status, Status::Ready);
    assert_eq!(workers.engine.active_count().await, 1);
    assert_eq!(attempts(&root), "ece");
    workers.shutdown().await;
}

#[tokio::test]
async fn live_copied_hls_absorbs_6s_gops_and_recovers_on_excessive_growth() {
    let (root, workers, principal) = tests::fixture(false).await;
    crate::scripts::install_script(
        &root.path().join("encoder"),
        r#"#!/bin/sh
set -eu
for last do :; done
dir=${last%/*}
case " $* " in
    *" -c copy "*)
        printf 'fixture' > "$dir/segment-000000000.ts"
        printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsegment-000000000.ts\n' > "$last.tmp"
        mv "$last.tmp" "$last"
        exec sleep 30
        ;;
    *" -c:v copy "*)
        printf c >> "$0.count"
        for n in 000000000 000000001 000000002; do
            printf 'fixture' > "$dir/segment-$n.ts"
        done
        printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsegment-000000000.ts\n#EXTINF:2,\nsegment-000000001.ts\n#EXTINF:2,\nsegment-000000002.ts\n' > "$last.tmp"
        mv "$last.tmp" "$last"
        printf '%s' "$dir" > "$0.live_dir"
        exec sleep 30
        ;;
    *)
        printf e >> "$0.count"
        for n in 000000000 000000001; do
            printf 'fixture' > "$dir/segment-$n.ts"
        done
        printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsegment-000000000.ts\n#EXTINF:2,\nsegment-000000001.ts\n' > "$last.tmp"
        mv "$last.tmp" "$last"
        exec sleep 30
        ;;
esac
"#,
    );
    let live_req = tests::request(640);
    assert!(live_req.input.live);
    let now = crate::key_api::now().unwrap() as u64;
    let first = workers
        .create(&principal, &live_req, "live-first", now)
        .await
        .unwrap();
    let output = workers.delivery(&principal, &first, now).unwrap().unwrap();
    assert_eq!(output.video_mode, "copy");
    let (status, text) = fetch(&workers, &output.url, "GET").await;
    assert_eq!(status, 200);
    assert!(text.contains("#EXT-X-TARGETDURATION:6\n"), "{text}");
    let dir = std::path::PathBuf::from(
        std::fs::read_to_string(root.path().join("encoder.live_dir")).unwrap(),
    );
    std::fs::write(dir.join("segment-000000003.ts"), "fixture").unwrap();
    std::fs::write(
        dir.join("index.m3u8"),
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:2,\nsegment-000000000.ts\n#EXTINF:2,\nsegment-000000001.ts\n#EXTINF:2,\nsegment-000000002.ts\n#EXTINF:4,\nsegment-000000003.ts\n",
    )
    .unwrap();
    let (status, text) = fetch(&workers, &output.url, "GET").await;
    assert_eq!(status, 200);
    assert!(text.contains("#EXT-X-TARGETDURATION:6\n"), "{text}");
    std::fs::write(
        dir.join("index.m3u8"),
        "#EXTM3U\n#EXT-X-TARGETDURATION:9\n#EXTINF:2,\nsegment-000000000.ts\n#EXTINF:9,\nsegment-000000003.ts\n",
    )
    .unwrap();
    let (status, body) = fetch(&workers, &output.url, "GET").await;
    assert_eq!(status, 406);
    assert!(body.contains("compatible_delivery_required"), "{body}");
    workers.reap(now).await.unwrap();
    let failed = workers
        .sessions
        .lock()
        .unwrap()
        .get(&principal, &first.id, now)
        .unwrap();
    assert_eq!(failed.status, Status::Failed);
    assert_eq!(
        failed.error_code.as_deref(),
        Some("compatible_delivery_required")
    );
    assert_eq!(fetch(&workers, &output.url, "HEAD").await.0, 406);
    let next = workers
        .create(&principal, &live_req, "live-retry", now + 1)
        .await
        .unwrap();
    let recovery = workers
        .delivery(&principal, &next, now + 1)
        .unwrap()
        .unwrap();
    assert_eq!(recovery.video_mode, "encode");
    assert_eq!(attempts(&root), "ce");
    workers.shutdown().await;
}
