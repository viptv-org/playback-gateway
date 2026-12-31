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

async fn playlist(workers: &Workers, output: &PlaybackResponse) -> Result<String, &'static str> {
    let token = output.url.split('/').nth(3).unwrap();
    let response = workers
        .media(
            &output.id,
            token,
            "index.m3u8",
            2,
            axum::http::Method::GET,
            axum::http::HeaderMap::new(),
        )
        .await?;
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    Ok(String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn late_gop_growth_retires_the_shared_copy_and_the_next_viewer_skips_it() {
    let (root, workers, principal) = tests::fixture(false).await;
    producer(&root, "target=6", "target=2");
    let first = workers
        .create(&principal, &vod(), "first", 0)
        .await
        .unwrap();
    let second = workers
        .create(&principal, &vod(), "second", 1)
        .await
        .unwrap();
    let output = workers.delivery(&principal, &first, 1).unwrap().unwrap();
    assert!(playlist(&workers, &output)
        .await
        .unwrap()
        .contains("#EXT-X-TARGETDURATION:6\n"));
    let dir = std::fs::read_dir(root.path().join("media"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(dir.join("segment-000000001.ts"), "fixture").unwrap();
    std::fs::write(dir.join("index.m3u8"), "#EXTM3U\n#EXT-X-TARGETDURATION:9\n#EXTINF:6,\nsegment-000000000.ts\n#EXTINF:9,\nsegment-000000001.ts\n").unwrap();
    assert_eq!(
        playlist(&workers, &output).await.unwrap_err(),
        "compatible_delivery_required"
    );
    workers.reap(3).await.unwrap();
    for id in [&first.id, &second.id] {
        let failed = workers
            .sessions
            .lock()
            .unwrap()
            .get(&principal, id, 3)
            .unwrap();
        assert_eq!(failed.status, Status::Failed);
        assert_eq!(
            failed.error_code.as_deref(),
            Some("compatible_delivery_required")
        );
    }
    assert_eq!(
        playlist(&workers, &output).await.unwrap_err(),
        "compatible_delivery_required"
    );
    let next = workers
        .create(&principal, &vod(), "retry", 4)
        .await
        .unwrap();
    let recovery = workers.delivery(&principal, &next, 4).unwrap().unwrap();
    assert_ne!(next.job_id, first.job_id);
    assert_eq!(recovery.video_mode, "encode");
    assert!(playlist(&workers, &recovery)
        .await
        .unwrap()
        .contains("#EXT-X-TARGETDURATION:2\n"));
    assert_eq!(attempts(&root), "ce");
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
