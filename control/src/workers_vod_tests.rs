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

#[tokio::test]
async fn the_segment_ceiling_applies_before_the_first_playlist_is_published() {
    let (root, workers, principal) = tests::fixture(false).await;
    producer(&root, r#"truncate -s 33554433 "$segment""#, "target=2");
    let viewer = workers.create(&principal, &vod(), "large", 0).await.unwrap();
    let delivery = workers.delivery(&principal, &viewer, 1).unwrap().unwrap();
    assert_eq!(delivery.video_mode, "encode");
    assert_eq!(attempts(&root), "ce");
    assert_eq!(workers.engine.active_count().await, 1);
    workers.shutdown().await;
}
