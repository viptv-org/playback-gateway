use super::*;
use serde_json::{json, Value};
use std::{fs::Metadata, future::Future, io::ErrorKind, path::Path};
use tokio::{fs::File, io::AsyncWriteExt, process::ChildStdin};

pub const MAX_AUDIO_SECONDS: usize = 120;
const MAX_INPUT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_SEGMENT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_PLAYLIST_BYTES: usize = 256 * 1024;
const TS_PACKET_BYTES: u64 = 188;
const MAX_TRAILING_AUDIO_GAP_US: i64 = 1_000_000;

impl PlaybackManager {
    pub async fn retained_subtitle_activity(
        &self,
        id: &str,
        vad: &std::path::Path,
    ) -> Result<Value, String> {
        let _slot = self
            .subtitle_analysis
            .clone()
            .try_acquire_owned()
            .map_err(|_| "analysis_busy")?;
        let dir = {
            let sessions = self.sessions.lock().await;
            let session = sessions
                .get(id)
                .filter(|s| s.touched.elapsed() < self.config.ttl)
                .ok_or("analysis_expired")?;
            if !session.throttle.enabled
                || session.direct.is_some()
                || session.stream.is_some()
                || session.ingest.is_some()
            {
                return Err("retained_vod_audio_unavailable".into());
            }
            session.dir.clone()
        };
        if let Some((_, frames)) = self
            .subtitle_activity_cache
            .lock()
            .await
            .as_ref()
            .filter(|(job, _)| job == id)
        {
            return Ok(observation_json(frames));
        }
        let (snapshot, duration_us) = retained_snapshot(&dir).await?;
        let mut probe = Command::new(&self.config.ffprobe);
        probe.args([
            "-v",
            "error",
            "-protocol_whitelist",
            "pipe",
            "-f",
            "mpegts",
            "-read_intervals",
            "%+0.1",
            "-show_entries",
            "format=start_time",
            "-of",
            "json",
            "-i",
            "pipe:0",
        ]);
        let info = run_with_input(
            probe,
            |stdin| feed_segments(&snapshot, stdin, true),
            16 * 1024,
            16 * 1024,
        )
        .await?;
        let info: Value = serde_json::from_slice(&info.0).map_err(|_| "analysis_timestamps")?;
        let origin: f64 = info["format"]["start_time"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .filter(|v: &f64| v.is_finite())
            .ok_or("analysis_timestamps")?;
        let mut decode = Command::new(&self.config.ffmpeg);
        decode.args(["-hide_banner","-loglevel","info","-xerror","-nostdin","-threads","1","-filter_threads","1","-protocol_whitelist","pipe","-f","mpegts","-copyts","-i","pipe:0","-map","0:a:0","-vn","-sn","-dn","-af","aformat=sample_fmts=s16:sample_rates=16000:channel_layouts=mono,atrim=duration=120,asetnsamples=n=320:p=0,ashowinfo","-f","s16le","pipe:1"]);
        let (decisions, log, forwarded) =
            decode_activity(decode, vad, |stdin| feed_segments(&snapshot, stdin, false)).await?;
        for segment in &snapshot {
            let current = tokio::fs::symlink_metadata(&segment.path)
                .await
                .map_err(|_| "analysis_gap")?;
            if !same_file(&segment.metadata, &current) {
                return Err("analysis_gap".into());
            }
        }
        let frames = String::from_utf8(log).map_err(|_| "analysis_timestamps")?;
        let times = frame_times(&frames, origin)?;
        let covers_end = times
            .last()
            .is_some_and(|time| *time >= duration_us - MAX_TRAILING_AUDIO_GAP_US - 20_000);
        if times.len() != decisions.len()
            || times.len() < 1000
            || times.len() != forwarded
            || !covers_end
        {
            return Err("analysis_incomplete".into());
        }
        let frames = times
            .into_iter()
            .zip(decisions)
            .map(|(time, speech)| {
                if speech > 1 {
                    return Err("analysis_vad_protocol");
                }
                Ok((time, speech == 1))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let result = observation_json(&frames);
        *self.subtitle_activity_cache.lock().await = Some((id.to_owned(), frames));
        Ok(result)
    }
}

struct RetainedSegment {
    path: PathBuf,
    metadata: Metadata,
}

fn same_file(expected: &Metadata, current: &Metadata) -> bool {
    if !current.is_file() || current.len() != expected.len() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        expected.dev() == current.dev()
            && expected.ino() == current.ino()
            && expected.mtime() == current.mtime()
            && expected.mtime_nsec() == current.mtime_nsec()
            && expected.ctime() == current.ctime()
            && expected.ctime_nsec() == current.ctime_nsec()
    }
    #[cfg(not(unix))]
    {
        expected
            .modified()
            .ok()
            .zip(expected.created().ok())
            .is_some_and(|(modified, created)| {
                current.modified().ok() == Some(modified) && current.created().ok() == Some(created)
            })
    }
}

async fn open_retained_file(path: &Path, expected: &Metadata) -> Result<File, &'static str> {
    if !expected.is_file() {
        return Err("analysis_gap");
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options.open(path).await.map_err(|_| "analysis_gap")?;
    let current = file.metadata().await.map_err(|_| "analysis_gap")?;
    if !same_file(expected, &current) {
        return Err("analysis_gap");
    }
    Ok(file)
}

async fn retained_snapshot(dir: &Path) -> Result<(Vec<RetainedSegment>, i64), String> {
    let path = dir.join("index.m3u8");
    let metadata = tokio::fs::symlink_metadata(&path)
        .await
        .map_err(|_| "retained_vod_audio_unavailable")?;
    let mut file = open_retained_file(&path, &metadata).await?;
    let playlist = probe_output(&mut file, MAX_PLAYLIST_BYTES)
        .await
        .map_err(|_| "analysis_timeline_unavailable")?;
    let current = file.metadata().await.map_err(|_| "analysis_gap")?;
    if playlist.len() as u64 != metadata.len() || !same_file(&metadata, &current) {
        return Err("analysis_gap".into());
    }
    let playlist = std::str::from_utf8(&playlist).map_err(|_| "analysis_timeline_unavailable")?;
    let (names, duration) = segment_window(playlist)?;
    let mut total = 0;
    let mut snapshot = Vec::with_capacity(names.len());
    for name in names {
        let path = dir.join(name);
        let metadata = tokio::fs::symlink_metadata(&path)
            .await
            .map_err(|_| "analysis_gap")?;
        if !metadata.is_file() {
            return Err("analysis_gap".into());
        }
        if metadata.len() > MAX_SEGMENT_BYTES || total + metadata.len() > MAX_INPUT_BYTES {
            return Err("analysis_byte_budget".into());
        }
        if metadata.len() == 0 || metadata.len() % TS_PACKET_BYTES != 0 {
            return Err("analysis_gap".into());
        }
        total += metadata.len();
        snapshot.push(RetainedSegment { path, metadata });
    }
    Ok((snapshot, (duration * 1_000_000.0).round() as i64))
}

async fn feed_segments(
    snapshot: &[RetainedSegment],
    mut stdin: ChildStdin,
    allow_early_close: bool,
) -> Result<(), String> {
    let mut buffer = [0u8; 32 * 1024];
    for segment in snapshot {
        let mut file = open_retained_file(&segment.path, &segment.metadata).await?;
        let mut remaining = segment.metadata.len() as usize;
        while remaining > 0 {
            let count = remaining.min(buffer.len());
            file.read_exact(&mut buffer[..count])
                .await
                .map_err(|_| "analysis_gap")?;
            if let Err(error) = stdin.write_all(&buffer[..count]).await {
                return if error.kind() == ErrorKind::BrokenPipe && allow_early_close {
                    Ok(())
                } else {
                    Err("analysis_incomplete".into())
                };
            }
            remaining -= count;
        }
        if !same_file(
            &segment.metadata,
            &file.metadata().await.map_err(|_| "analysis_gap")?,
        ) {
            return Err("analysis_gap".into());
        }
    }
    Ok(())
}

fn observation_json(frames: &[(i64, bool)]) -> Value {
    json!(frames.iter().map(|(time, speech)| json!({"startUs":time,"endUs":time + 20_000,"activity":if *speech {"speech"} else {"silence"}})).collect::<Vec<_>>())
}
fn segment_window(playlist: &str) -> Result<(Vec<&str>, f64), String> {
    if playlist.len() > MAX_PLAYLIST_BYTES
        || playlist.contains("#EXT-X-DISCONTINUITY")
        || playlist.contains("#EXT-X-MAP")
        || playlist.contains("#EXT-X-KEY")
    {
        return Err("analysis_timeline_unavailable".into());
    }
    let mut names = Vec::new();
    let mut duration = 0.0;
    let mut pending = None;
    for line in playlist.lines() {
        if let Some(raw) = line.strip_prefix("#EXTINF:") {
            pending = raw
                .split(',')
                .next()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0 && *v <= 10.0);
        } else if !line.is_empty() && !line.starts_with('#') {
            let index = hls::segment_number(line).filter(|_| line.ends_with(".ts"));
            if index != Some(names.len() as u64) {
                return Err("analysis_gap".into());
            }
            let next = pending.take().ok_or("analysis_timestamps")?;
            if duration + next > MAX_AUDIO_SECONDS as f64 {
                break;
            }
            duration += next;
            names.push(line);
        }
    }
    if duration < 62.0 || names.is_empty() || names.len() > 120 {
        return Err("analysis_observing".into());
    }
    Ok((names, duration))
}
fn frame_times(log: &str, origin: f64) -> Result<Vec<i64>, String> {
    let mut times = Vec::new();
    for line in log.lines().filter(|l| l.contains("Parsed_ashowinfo")) {
        let field = |key: &str| line.split_whitespace().find_map(|s| s.strip_prefix(key));
        let samples = field("nb_samples:")
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or("analysis_timestamps")?;
        if samples != 320 {
            continue;
        }
        let time = field("pts_time:")
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .ok_or("analysis_timestamps")?;
        let mut time = ((time - origin) * 1_000_000.0).round() as i64;
        if time < -1_000 || times.last().is_some_and(|last: &i64| time < *last + 19_000) {
            return Err("analysis_timestamps".into());
        }
        if let Some(last) = times.last() {
            if time <= *last + 21_000 {
                time = *last + 20_000;
            }
        }
        times.push(time.max(0));
        if times.len() > 6000 {
            return Err("analysis_frame_budget".into());
        }
    }
    Ok(times)
}
async fn decode_activity<F: Future<Output = Result<(), String>>>(
    mut command: Command,
    vad: &Path,
    write_input: impl FnOnce(ChildStdin) -> F,
) -> Result<(Vec<u8>, Vec<u8>, usize), String> {
    contain_media_process(&mut command);
    let mut decoder = command
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "analysis_worker_unavailable")?;
    let mut classify = Command::new(vad);
    contain_media_process(&mut classify);
    let mut classifier = match classify
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            let _ = decoder.start_kill();
            let _ = decoder.wait().await;
            return Err("analysis_worker_unavailable".into());
        }
    };
    let source = decoder.stdin.take().unwrap();
    let mut pcm = decoder.stdout.take().unwrap();
    let decode_log = decoder.stderr.take().unwrap();
    let mut feed = classifier.stdin.take().unwrap();
    let decisions = classifier.stdout.take().unwrap();
    let errors = classifier.stderr.take().unwrap();
    let result = timeout(Duration::from_secs(15), async {
        let forward = async move {
            let mut buffer = [0u8; 640 * 32];
            let mut retained = 0;
            let mut frames = 0;
            loop {
                let count = pcm
                    .read(&mut buffer[retained..])
                    .await
                    .map_err(|_| "analysis_worker_failed")?;
                if count == 0 {
                    break;
                }
                let available = retained + count;
                let complete = available / 640 * 640;
                frames += complete / 640;
                if frames > 6000 {
                    return Err("analysis_frame_budget".into());
                }
                feed.write_all(&buffer[..complete])
                    .await
                    .map_err(|_| "analysis_worker_failed")?;
                buffer.copy_within(complete..available, 0);
                retained = available - complete;
            }
            drop(feed);
            Ok::<_, String>(frames)
        };
        let ((), frames, log, decisions, _, (), ()) = tokio::try_join!(
            write_input(source),
            forward,
            worker_output(decode_log, 2 * 1024 * 1024),
            worker_output(decisions, 8192),
            worker_output(errors, 16 * 1024),
            worker_status(&mut decoder),
            worker_status(&mut classifier)
        )?;
        Ok((decisions, log, frames))
    })
    .await
    .unwrap_or_else(|_| Err("analysis_timeout".into()));
    if result.is_err() {
        let _ = decoder.start_kill();
        let _ = classifier.start_kill();
        let _ = decoder.wait().await;
        let _ = classifier.wait().await;
    }
    result
}

pub async fn run(
    command: Command,
    input: &[u8],
    max_out: usize,
    max_error: usize,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    run_with_input(
        command,
        |mut stdin| async move {
            let _ = stdin.write_all(input).await;
            Ok(())
        },
        max_out,
        max_error,
    )
    .await
}

async fn worker_output(
    reader: impl tokio::io::AsyncRead + Unpin,
    limit: usize,
) -> Result<Vec<u8>, String> {
    probe_output(reader, limit)
        .await
        .map_err(|_| "analysis_output_budget".into())
}

async fn worker_status(child: &mut tokio::process::Child) -> Result<(), String> {
    if child.wait().await.is_ok_and(|status| status.success()) {
        Ok(())
    } else {
        Err("analysis_worker_failed".into())
    }
}

async fn run_with_input<F: Future<Output = Result<(), String>>>(
    mut command: Command,
    write_input: impl FnOnce(ChildStdin) -> F,
    max_out: usize,
    max_error: usize,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    contain_media_process(&mut command);
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "analysis_worker_unavailable")?;
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let result = timeout(Duration::from_secs(15), async {
        let ((), out, err, ()) = tokio::try_join!(
            write_input(stdin),
            worker_output(stdout, max_out),
            worker_output(stderr, max_error),
            worker_status(&mut child)
        )?;
        Ok((out, err))
    })
    .await
    .unwrap_or_else(|_| Err("analysis_timeout".into()));
    if result.is_err() {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    result
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_gaps_remote_resources_discontinuities_and_short_samples() {
        for value in [
            "#EXTM3U\n#EXTINF:40,\nhttps://provider/x.ts",
            "#EXTM3U\n#EXTINF:2,\nsegment-000000001.ts",
            "#EXTM3U\n#EXT-X-DISCONTINUITY\n",
            "#EXTM3U\n#EXTINF:2,\nsegment-000000000.ts",
        ] {
            assert!(segment_window(value).is_err());
        }
        let list = (0..31)
            .map(|i| format!("#EXTINF:2,\nsegment-{i:09}.ts\n"))
            .collect::<String>();
        let (names, duration) = segment_window(&list).unwrap();
        assert_eq!(names.len(), 31);
        assert_eq!(duration, 62.0);
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn pcm_pipe_forwards_complete_frames_and_drops_only_the_tail() {
        let root = tempfile::tempdir().unwrap();
        let vad = root.path().join("vad");
        crate::scripts::install_script(
            &vad,
            r#"#!/usr/bin/env python3
import sys
if sys.stdin.buffer.read() != bytes(range(256)) * 5:
    sys.exit(4)
sys.stdout.buffer.write(bytes((0, 1)))
"#,
        );
        let mut decode = Command::new("python3");
        decode.args([
            "-c",
            "import sys;sys.stdout.buffer.write((bytes(range(256))*6)[:1313])",
        ]);
        let (decisions, log, frames) = decode_activity(decode, &vad, |_| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(frames, 2);
        assert_eq!(decisions, vec![0, 1]);
        assert!(log.is_empty());
    }

    #[test]
    fn preserves_timestamp_gaps_and_origin() {
        let log="[Parsed_ashowinfo_1] pts_time:1.4 nb_samples:320\n[Parsed_ashowinfo_1] pts_time:2.4 nb_samples:320";
        assert_eq!(frame_times(log, 1.4).unwrap(), vec![0, 1_000_000]);
    }
}

#[cfg(test)]
mod fixture_tests {
    use super::*;

    async fn retain_fixture(manager: &PlaybackManager, dir: PathBuf) {
        manager.sessions.lock().await.insert(
            "fixture".into(),
            Session {
                caption_track: None,
                ingest: None,
                stream: None,
                _source_probe: None,
                sanitizer: None,
                direct: None,
                capability: "private".into(),
                dir,
                child: None,
                diagnostics: None,
                touched: Instant::now(),
                stable_target_duration: false,
                target_duration: None,
                audio_target_duration: None,
                fmp4_hls: false,
                vtt_target_duration: None,
                supervised_live: false,
                throttle: Throttle::on_demand(),
                permits: Arc::new(InputPermits {
                    _playback: manager.slots.clone().try_acquire_owned().unwrap().into(),
                    _provider: None,
                }),
                cleanup_tasks: manager.cleanup_tasks.clone(),
                upstream: None,
                source_end: None,
            },
        );
    }

    #[cfg(unix)]
    fn synthetic_playlist(dir: &Path, segment_bytes: u64) {
        std::fs::create_dir(dir).unwrap();
        let mut playlist = String::from("#EXTM3U\n");
        for index in 0..31 {
            let name = format!("segment-{index:09}.ts");
            let file = std::fs::File::create(dir.join(&name)).unwrap();
            file.set_len(segment_bytes).unwrap();
            playlist.push_str(&format!("#EXTINF:2,\n{name}\n"));
        }
        std::fs::write(dir.join("index.m3u8"), playlist).unwrap();
    }

    #[cfg(unix)]
    async fn synthetic_decoder(
        root: &Path,
        probe_input: &str,
        decoder_input: &str,
    ) -> (Arc<PlaybackManager>, PathBuf) {
        let ffprobe = root.join("ffprobe");
        crate::scripts::install_script(
            &ffprobe,
            format!(
                r#"#!/usr/bin/env python3
import os, pathlib, sys
sys.stdin.buffer.read(1)
{probe_input}
print('{{"format":{{"start_time":"0"}}}}')
"#
            ),
        );
        let ffmpeg = root.join("ffmpeg");
        crate::scripts::install_script(
            &ffmpeg,
            format!(
                r#"#!/usr/bin/env python3
import os, sys
frames = 3100
gap = 0.0
{decoder_input}
for i in range(frames):
    time = i / 50 + (gap if i >= 1500 else 0)
    print(f'Parsed_ashowinfo pts_time:{{time:.2f}} nb_samples:320', file=sys.stderr)
sys.stdout.buffer.write(bytes(640 * frames))
"#
            ),
        );
        let vad = root.join("vad");
        crate::scripts::install_script(
            &vad,
            r#"#!/usr/bin/env python3
import os, pathlib, sys
pathlib.Path(sys.argv[0]).with_name('vad-pid').write_text(str(os.getpid()))
sys.stdout.buffer.write(bytes(len(sys.stdin.buffer.read()) // 640))
"#,
        );
        let manager = PlaybackManager::new(Config {
            ffmpeg,
            ffprobe,
            root: root.join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(120),
        });
        manager.initialize().await.unwrap();
        retain_fixture(&manager, root.join("retained")).await;
        (manager, vad)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retained_activity_rejects_a_segment_replaced_after_origin_probe() {
        let root = tempfile::tempdir().unwrap();
        synthetic_playlist(&root.path().join("retained"), 188);
        std::fs::write(root.path().join("replacement"), [0x48; 188]).unwrap();
        let (manager, vad) = synthetic_decoder(
            root.path(),
            r#"root = pathlib.Path(sys.argv[0]).parent
(root / 'replacement').replace(root / 'retained' / 'segment-000000030.ts')"#,
            "sys.stdin.buffer.read()",
        )
        .await;
        let result = manager.retained_subtitle_activity("fixture", &vad).await;
        assert_eq!(result.err().as_deref(), Some("analysis_gap"));
        assert_eq!(manager.active_count().await, 1);
        manager.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retained_activity_requires_complete_delivery_to_the_decoder() {
        let root = tempfile::tempdir().unwrap();
        synthetic_playlist(&root.path().join("retained"), 188 * 2048);
        let (manager, vad) = synthetic_decoder(
            root.path(),
            "os.close(0)",
            "sys.stdin.buffer.read(1)\nos.close(0)",
        )
        .await;
        let result = manager.retained_subtitle_activity("fixture", &vad).await;
        assert_eq!(result.err().as_deref(), Some("analysis_incomplete"));
        assert_eq!(manager.active_count().await, 1);
        manager.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retained_activity_checks_timeline_end_while_preserving_interior_gaps() {
        let root = tempfile::tempdir().unwrap();
        synthetic_playlist(&root.path().join("retained"), 188 * 2048);
        let (manager, vad) = synthetic_decoder(
            root.path(),
            "os.close(0)",
            r#"import pathlib
sys.stdin.buffer.read()
mark = pathlib.Path(sys.argv[0]).with_name('decoded-prefix')
if mark.exists():
    frames = 2850
    gap = 5.0
else:
    frames = 1000
    mark.touch()"#,
        )
        .await;
        let result = manager.retained_subtitle_activity("fixture", &vad).await;
        assert_eq!(result.err().as_deref(), Some("analysis_incomplete"));
        let observations = manager
            .retained_subtitle_activity("fixture", &vad)
            .await
            .unwrap();
        let frames = observations.as_array().unwrap();
        assert_eq!(frames[1499]["endUs"], 30_000_000);
        assert_eq!(frames[1500]["startUs"], 35_000_000);
        assert_eq!(frames.last().unwrap()["endUs"], 62_000_000);
        manager.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retained_activity_rejects_missing_unsafe_truncated_and_oversized_segments() {
        for (damage, expected) in [
            ("missing", "analysis_gap"),
            ("symlink", "analysis_gap"),
            ("partial_packet", "analysis_gap"),
            ("file_budget", "analysis_byte_budget"),
            ("window_budget", "analysis_byte_budget"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("retained");
            let segment_bytes = if damage == "window_budget" {
                188 * 6000
            } else {
                188
            };
            synthetic_playlist(&dir, segment_bytes);
            let segment = dir.join("segment-000000030.ts");
            match damage {
                "missing" => std::fs::remove_file(&segment).unwrap(),
                "symlink" => {
                    std::fs::remove_file(&segment).unwrap();
                    std::os::unix::fs::symlink(dir.join("segment-000000029.ts"), &segment).unwrap();
                }
                "partial_packet" => std::fs::write(&segment, [0x47; 187]).unwrap(),
                "file_budget" => std::fs::File::create(&segment)
                    .unwrap()
                    .set_len(8 * 1024 * 1024 + 188)
                    .unwrap(),
                "window_budget" => {}
                _ => unreachable!(),
            }
            let manager = PlaybackManager::new(Config {
                ffmpeg: root.path().join("missing-ffmpeg"),
                ffprobe: root.path().join("missing-ffprobe"),
                root: root.path().join("media"),
                max_sessions: 1,
                ttl: Duration::from_secs(120),
            });
            manager.initialize().await.unwrap();
            retain_fixture(&manager, dir).await;
            let result = manager
                .retained_subtitle_activity("fixture", Path::new("missing-vad"))
                .await;
            assert_eq!(result.err().as_deref(), Some(expected), "{damage}");
            assert_eq!(manager.active_count().await, 1);
            manager.shutdown().await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancelling_blocked_retained_input_reaps_workers_and_releases_the_slot() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("retained");
        synthetic_playlist(&dir, 188 * 2048);
        std::fs::File::options()
            .write(true)
            .open(dir.join("segment-000000000.ts"))
            .unwrap()
            .set_len(188 * 12_000)
            .unwrap();
        let dir = dir.canonicalize().unwrap();
        let (manager, vad) = synthetic_decoder(
            root.path(),
            "os.close(0)",
            r#"import pathlib, time
marker = pathlib.Path(sys.argv[0]).with_name('decoder-pid')
if not marker.exists():
    sys.stdin.buffer.read(4096)
    marker.write_text(str(os.getpid()))
    time.sleep(60)
sys.stdin.buffer.read()"#,
        )
        .await;
        let work = tokio::spawn({
            let manager = manager.clone();
            let vad = vad.clone();
            async move { manager.retained_subtitle_activity("fixture", &vad).await }
        });
        let read_pid = |name| -> Option<u32> {
            std::fs::read_to_string(root.path().join(name))
                .ok()?
                .parse()
                .ok()
        };
        let (decoder, classifier) = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(pids) = read_pid("decoder-pid").zip(read_pid("vad-pid")) {
                    break pids;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let has_readers = || {
            std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| {
                    std::fs::read_link(entry.path()).is_ok_and(|path| path.starts_with(&dir))
                })
        };
        assert!(has_readers());
        assert_eq!(
            manager
                .retained_subtitle_activity("fixture", &vad)
                .await
                .unwrap_err(),
            "analysis_busy",
        );
        work.abort();
        assert!(work.await.unwrap_err().is_cancelled());
        timeout(Duration::from_secs(5), async {
            while Path::new("/proc").join(decoder.to_string()).exists()
                || Path::new("/proc").join(classifier.to_string()).exists()
                || has_readers()
            {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let observations = manager
            .retained_subtitle_activity("fixture", &vad)
            .await
            .unwrap();
        assert_eq!(observations.as_array().unwrap().len(), 3100);
        assert_eq!(manager.active_count().await, 1);
        manager.shutdown().await;
    }

    #[tokio::test]
    #[ignore = "requires owned HLS fixture and pinned real FFmpeg/ffprobe/VAD binaries"]
    async fn real_retained_audio_is_local_bounded_and_reuses_activity() {
        let ffmpeg = PathBuf::from(std::env::var("PLAYBACK_TEST_FFMPEG").unwrap());
        let ffprobe = PathBuf::from(std::env::var("PLAYBACK_TEST_FFPROBE").unwrap());
        let vad = PathBuf::from(std::env::var("PLAYBACK_SYNC_VAD").unwrap());
        let fixture = PathBuf::from(std::env::var("PLAYBACK_SYNC_FIXTURE").unwrap());
        let root = tempfile::tempdir().unwrap();
        let manager = PlaybackManager::new(Config {
            ffmpeg,
            ffprobe,
            root: root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(120),
        });
        manager.initialize().await.unwrap();
        let dir = root.path().join("retained");
        tokio::fs::create_dir(&dir).await.unwrap();
        for file in std::fs::read_dir(&fixture).unwrap().map(Result::unwrap) {
            let name = file.file_name();
            let name = name.to_str().unwrap();
            if name == "index.m3u8" || hls::segment_number(name).is_some() {
                tokio::fs::copy(file.path(), dir.join(name)).await.unwrap();
            }
        }
        let id = "fixture";
        retain_fixture(&manager, dir).await;
        let observations = manager.retained_subtitle_activity(id, &vad).await.unwrap();
        let frames = observations.as_array().unwrap();
        assert!((2900..=6000).contains(&frames.len()));
        assert!(frames
            .windows(2)
            .all(|f| f[0]["endUs"].as_i64().unwrap() <= f[1]["startUs"].as_i64().unwrap() + 100));
        let cached = manager
            .retained_subtitle_activity(id, std::path::Path::new("missing-vad"))
            .await
            .unwrap();
        assert_eq!(observations, cached);
        if let Ok(output) = std::env::var("PLAYBACK_SYNC_OBSERVATIONS") {
            std::fs::write(output, serde_json::to_vec(&observations).unwrap()).unwrap();
        }
        assert_eq!(manager.active_count().await, 1);
        assert_eq!(manager.available_output_slots(), 0);
        manager.shutdown().await;
    }
}
