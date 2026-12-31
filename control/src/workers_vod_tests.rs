use super::*;

fn vod() -> CreateSession {
    let mut request = tests::request(640);
    request.input.live = false;
    request
}

fn producer(root: &tempfile::TempDir, copy: &str, encode: &str) {
    crate::scripts::install_script(
        &root.path().join("encoder"),
        format!(
            r#"#!/bin/sh
set -eu
for last do :; done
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
    for wait_for_watchdog in [false, true] {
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
        if wait_for_watchdog {
            tokio::time::timeout(Duration::from_secs(10), async {
                while workers.engine.available_output_slots() == 0 {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap();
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
            _ => {
                request.output.receiver = Some(crate::protocol::Receiver {
                    video: vec![crate::protocol::ReceiverVideo {
                        codec: "h264".into(),
                        max_width: Some(640),
                        max_height: 360,
                        max_level: Some(31),
                        ten_bit: false,
                        hdr: false,
                        hdr_formats: vec![],
                    }],
                    ..Default::default()
                })
            }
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
