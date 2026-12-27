use super::audio_policy::{
    decoded_tone, fixture_server, rendition, served, stereo_caps, stereo_ts_receiver,
};
use super::*;

const NO_PICTURE: &str = "Source has no supported video stream";
const SECONDS: f64 = 16.0;
/// 440 Hz, and 880 Hz from the eighth second on.
const TONES: &str = "aevalsrc='0.4*sin(880*PI*t*(1+gte(t,8)))':s=48000:d=16";
const PICTURE: &str = "testsrc2=size=160x90:rate=25:duration=16";
const COVER: &str = "color=red:size=64x64:rate=1:duration=1";
const NOISE: &[u8] = &[0x55];
const SILENT_MP3_FRAME: [u8; 417] = {
    let mut frame = [0; 417];
    frame[0] = 0xff;
    frame[1] = 0xfb;
    frame[2] = 0x90;
    frame
};
const MPEG2_VIDEO: u8 = 0x02;
const AAC: u8 = 0x0f;

fn converting(reason: &str) -> TrackSelection {
    TrackSelection {
        conversion_reason: Some(reason.into()),
        ..TrackSelection::default()
    }
}

async fn original_track(manager: &PlaybackManager, source: &str, file: &str) -> Vec<u8> {
    let direct = direct::Direct::prepare_with(
        crate::validate_url(source).unwrap(),
        &HashMap::new(),
        "auto",
        None,
    )
    .await
    .unwrap();
    let response = manager
        .serve_tracks(direct, file, axum::http::Method::GET, axum::http::HeaderMap::new())
        .await
        .unwrap();
    axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap()
        .to_vec()
}

#[cfg(unix)]
#[tokio::test]
async fn a_source_with_sound_only_has_one_plan_without_a_picture() {
    let root = tempfile::tempdir().unwrap();
    let manager = scripted_probe(
        root.path(),
        r#"printf '%s' '{"streams":[{"index":0,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2,"sample_rate":"48000"},{"index":1,"codec_type":"video","codec_name":"mjpeg","width":600,"height":600,"disposition":{"attached_pic":1}}],"format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2","duration":"30"}}'"#,
    );
    let screen = |max_width, max_height| Capabilities {
        max_width,
        max_height,
        ..Capabilities::default()
    };
    let mut plans = Vec::new();
    for (case, caps, position, selection, audio_mode) in [
        ("a small screen", screen(640, 360), 0.0, TrackSelection::default(), "copy"),
        ("a large screen", screen(3840, 2160), 0.0, TrackSelection::default(), "copy"),
        ("a place in the middle", screen(640, 360), 12.5, TrackSelection::default(), "copy"),
        ("only the sound converted", screen(640, 360), 12.5, converting("audio-codec"), "encode"),
        ("an absent picture converted", screen(640, 360), 0.0, converting("video-codec"), "copy"),
    ] {
        let force = selection.conversion_reason.is_some();
        let prepared = manager
            .prepare_with_selection(
                "https://fixture.invalid/sound.m4a".into(),
                HashMap::new(),
                position,
                Some(caps),
                force,
                false,
                None,
                selection,
            )
            .await
            .unwrap();
        let plan = prepared.plan.clone().expect(case);
        assert_eq!(plan.format, "hls", "{case}");
        assert_eq!(plan.video_mode, "none", "{case}");
        assert_eq!(plan.audio_mode, audio_mode, "{case}");
        assert_eq!(plan.audio_codec.as_deref(), Some("aac"), "{case}");
        assert_eq!(plan.mode, if audio_mode == "copy" { "remux" } else { "transcode" }, "{case}");
        assert_eq!(plan.position_micros, (position * 1e6) as u64, "{case}");
        assert_eq!((plan.width, plan.height), (0, 0), "{case}");
        assert!(plan.video_codec.is_empty() && plan.shareable, "{case}");
        plans.push(plan);
    }
    assert_eq!(plans[0], plans[1], "a screen size does not split a job without a picture");
    let past_the_end = manager
        .prepare_with_selection(
            "https://fixture.invalid/sound.m4a".into(),
            HashMap::new(),
            31.0,
            None,
            false,
            false,
            None,
            TrackSelection::default(),
        )
        .await;
    assert_eq!(
        past_the_end.err().as_deref(),
        Some("Playback position is past the end of this source")
    );
    manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn text_beside_sound_without_a_picture_is_not_offered() {
    let root = tempfile::tempdir().unwrap();
    let manager = scripted_probe(
        root.path(),
        r#"printf '%s' '{"streams":[{"index":0,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2,"sample_rate":"48000"},{"index":1,"codec_type":"subtitle","codec_name":"subrip","tags":{"language":"eng"}}],"format":{"format_name":"matroska,webm","duration":"30"}}'"#,
    );
    let prepare = |selection| {
        manager.prepare_with_selection(
            "https://fixture.invalid/sound.mkv".into(),
            HashMap::new(),
            0.0,
            None,
            false,
            false,
            None,
            selection,
        )
    };
    let preferred = prepare(TrackSelection {
        preferred_subtitle_language: Some("en".into()),
        ..TrackSelection::default()
    })
    .await
    .unwrap();
    let plan = preferred.plan.clone().unwrap();
    assert_eq!((plan.video_mode.as_str(), plan.subtitle_track), ("none", None));
    drop(preferred);
    let picked = prepare(TrackSelection {
        subtitle_track_index: Some(1),
        ..TrackSelection::default()
    })
    .await;
    assert_eq!(picked.err().as_deref(), Some("Requested input subtitle track is unavailable"));
    manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn text_beside_sound_stays_listed_for_the_file_itself() {
    let root = tempfile::tempdir().unwrap();
    let manager = scripted_probe(
        root.path(),
        r#"printf '%s' '{"streams":[{"index":0,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2,"sample_rate":"48000"},{"index":1,"codec_type":"subtitle","codec_name":"subrip","tags":{"language":"eng"}}],"format":{"format_name":"matroska,webm","duration":"30"}}'"#,
    );
    tokio::fs::write(root.path().join("sound.mkv"), [0; 64]).await.unwrap();
    let (base, server) = fixture_server(root.path()).await;
    let source = format!("{base}/sound.mkv");
    let prepared = manager
        .prepare_with_selection(
            source.clone(),
            HashMap::new(),
            0.0,
            None,
            false,
            false,
            None,
            TrackSelection::default(),
        )
        .await
        .unwrap();
    assert_eq!(prepared.plan.as_ref().unwrap().video_mode, "none");
    drop(prepared);
    let runs = || std::fs::read(root.path().join("probe.sh.count")).unwrap().len();
    let inspected = runs();
    let tracks = original_track(&manager, &source, "tracks.json").await;
    let tracks: serde_json::Value = serde_json::from_slice(&tracks).unwrap();
    assert_eq!(tracks["audio"].as_array().unwrap().len(), 1);
    assert_eq!(tracks["subtitles"].as_array().unwrap().len(), 1);
    assert_eq!(tracks["subtitles"][0]["language"], "eng");
    assert_eq!(runs(), inspected);
    manager.shutdown().await;
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn a_film_keeps_its_picture_and_sound_whatever_type_its_sound_has() {
    let root = tempfile::tempdir().unwrap();
    let manager = scripted_probe(
        root.path(),
        r#"printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","codec_tag":"0x001b","profile":"High","level":31,"width":1280,"height":720,"pix_fmt":"yuv420p","field_order":"progressive","avg_frame_rate":"25/1"},{"index":1,"codec_type":"audio","codec_name":"mp3","codec_tag":"0x0034","channels":2,"sample_rate":"48000"}],"format":{"format_name":"mpegts","duration":"30"}}'"#,
    );
    let prepared = manager
        .prepare_with_selection(
            "https://fixture.invalid/film.ts".into(),
            HashMap::new(),
            0.0,
            Some(Capabilities {
                max_width: 1920,
                max_height: 1080,
                ..Capabilities::default()
            }),
            false,
            false,
            None,
            TrackSelection::default(),
        )
        .await
        .unwrap();
    let plan = prepared.plan.clone().unwrap();
    assert_ne!(plan.video_mode, "none");
    assert_eq!((plan.width, plan.height), (1280, 720));
    assert_eq!(plan.audio_track, Some(1));
    drop(prepared);
    manager.shutdown().await;
}

#[cfg(unix)]
async fn scripted_live(
    root: &std::path::Path,
    input_lines: &str,
    replay: &str,
    source: &str,
) -> (Arc<PlaybackManager>, Result<OutputPlan, String>) {
    let probe = root.join("probe");
    crate::scripts::install_script(
        &probe,
        format!(
            "#!/bin/sh\nfor arg do [ \"$arg\" = pipe:0 ] && {{ printf '%s' '{replay}'; exit 0; }}; done\nprintf x >> \"$0.sources\"\nprintf '%s' '{source}'\n"
        ),
    );
    let ffmpeg = root.join("encoder");
    crate::scripts::install_script(
        &ffmpeg,
        format!(
            r#"#!/bin/sh
printf '%b' 'Input #0, mpegts, from fixture:\n{input_lines}Stream mapping:\n  Stream #0:3 -> #0:0 (copy)\n' >&2
for last do :; done
dir=${{last%/*}}
printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n' > "$last.tmp"
for n in 000000000 000000001 000000002; do
    printf 'fixture' > "$dir/segment-$n.ts"
    printf '#EXTINF:2,\nsegment-%s.ts\n' "$n" >> "$last.tmp"
done
mv "$last.tmp" "$last"
exec sleep 30
"#
        ),
    );
    let manager = PlaybackManager::new(Config {
        ffmpeg,
        ffprobe: probe,
        root: root.join("media"),
        max_sessions: 1,
        ttl: Duration::from_secs(60),
    });
    let plan = manager
        .prepare_shared_with_selection(
            "https://fixture.invalid/radio.ts".into(),
            HashMap::new(),
            0.0,
            None,
            false,
            true,
            TrackSelection::default(),
            "scope".into(),
        )
        .await
        .map(|prepared| prepared.plan.clone().unwrap());
    (manager, plan)
}

const RADIO_REPLAY: &str = r#"{"streams":[{"index":0,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2,"sample_rate":"48000"}],"format":{"format_name":"mpegts"}}"#;

#[cfg(unix)]
#[tokio::test]
async fn a_radio_channel_starts_from_its_only_upstream_connection() {
    let root = tempfile::tempdir().unwrap();
    let (manager, plan) = scripted_live(
        root.path(),
        "  Stream #0:3[0x101]: Audio: aac (LC), 48000 Hz, stereo\\n",
        RADIO_REPLAY,
        RADIO_REPLAY,
    )
    .await;
    let plan = plan.unwrap();
    assert_eq!(plan.video_mode, "none");
    assert_eq!(plan.audio_mode, "copy");
    assert_eq!(plan.audio_track, Some(3));
    assert!(plan.shared_ingest);
    assert_eq!(manager.upstream_connections(), 1);
    assert!(!root.path().join("probe.sources").exists());
    manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_radio_channel_with_text_is_shared_without_it() {
    let root = tempfile::tempdir().unwrap();
    let (manager, plan) = scripted_live(
        root.path(),
        "  Stream #0:3[0x101]: Audio: aac (LC), 48000 Hz, stereo\\n  Stream #0:4[0x102](eng): Subtitle: subrip\\n",
        RADIO_REPLAY,
        r#"{"streams":[{"index":3,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2,"sample_rate":"48000"},{"index":4,"codec_type":"subtitle","codec_name":"subrip","tags":{"language":"eng"}}],"format":{"format_name":"mpegts"}}"#,
    )
    .await;
    let plan = plan.unwrap();
    assert_eq!((plan.video_mode.as_str(), plan.subtitle_track), ("none", None));
    assert!(plan.shared_ingest);
    let cached = manager
        .cached_probe_hit("https://fixture.invalid/radio.ts", "", true, Some("scope"))
        .await
        .unwrap();
    assert_eq!(cached.streams.len(), 2);
    manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_channel_whose_picture_is_unreadable_stays_refused() {
    let root = tempfile::tempdir().unwrap();
    let (manager, plan) = scripted_live(
        root.path(),
        "  Stream #0:0[0x100]: Unknown: none (4[0][0][0] / 0x0034)\\n  Stream #0:3[0x101]: Audio: aac (LC), 48000 Hz, stereo\\n",
        RADIO_REPLAY,
        r#"{"streams":[{"index":0,"codec_tag":"0x0034"},{"index":3,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2,"sample_rate":"48000"}],"format":{"format_name":"mpegts"}}"#,
    )
    .await;
    assert_eq!(plan.err().as_deref(), Some(NO_PICTURE));
    assert!(root.path().join("probe.sources").exists());
    manager.shutdown().await;
}

struct Tools {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    root: tempfile::TempDir,
}

impl Tools {
    fn new() -> Self {
        Self {
            ffmpeg: std::env::var("PLAYBACK_TEST_FFMPEG").unwrap().into(),
            ffprobe: std::env::var("PLAYBACK_TEST_FFPROBE").unwrap().into(),
            root: tempfile::tempdir().unwrap(),
        }
    }

    fn path(&self, file: &str) -> PathBuf {
        self.root.path().join(file)
    }

    fn manager(&self, max_sessions: usize) -> Arc<PlaybackManager> {
        PlaybackManager::new(Config {
            ffmpeg: self.ffmpeg.clone(),
            ffprobe: self.ffprobe.clone(),
            root: self.path("media"),
            max_sessions,
            ttl: Duration::from_secs(60),
        })
    }

    async fn make(&self, file: &str, args: &[&str]) {
        let output = timeout(
            Duration::from_secs(30),
            Command::new(&self.ffmpeg)
                .kill_on_drop(true)
                .current_dir(self.root.path())
                .args(["-v", "error", "-nostdin", "-y"])
                .args(args)
                .arg(file)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(output.status.success(), "{file}: {}", String::from_utf8_lossy(&output.stderr));
    }

    async fn sound(&self) {
        self.make("tone.m4a", &["-f", "lavfi", "-i", TONES, "-ac", "2", "-c:a", "aac"]).await;
    }

    async fn lines(&self) {
        tokio::fs::write(
            self.path("lines.srt"),
            "1\n00:00:01,000 --> 00:00:02,000\nBefore.\n\n2\n00:00:10,000 --> 00:00:12,000\nAfter.\n",
        )
        .await
        .unwrap();
    }

    async fn film(&self, file: &str, codec: &str) {
        self.make(
            file,
            &["-f", "lavfi", "-i", PICTURE, "-i", "tone.m4a", "-c:v", codec, "-c:a", "copy"],
        )
        .await;
    }

    async fn channel(&self, file: &str) {
        self.make(
            file,
            &[
                "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=25:duration=16", "-i", "tone.m4a", "-c:v", "mpeg2video",
                "-b:v", "10M", "-minrate", "10M", "-maxrate", "10M", "-bufsize", "4M", "-c:a", "copy",
            ],
        )
        .await;
    }

    async fn edited(&self, from: &str, to: &str, edit: impl FnOnce(&mut Vec<u8>)) {
        let mut bytes = tokio::fs::read(self.path(from)).await.unwrap();
        edit(&mut bytes);
        tokio::fs::write(self.path(to), bytes).await.unwrap();
    }

    async fn plays_tone(
        &self,
        manager: &PlaybackManager,
        response: &PlaybackResponse,
        frequency: f64,
    ) {
        let sample = self.path("sample");
        tokio::fs::write(&sample, rendition(manager, response, "index.m3u8", 3).await)
            .await
            .unwrap();
        decoded_tone(&self.ffmpeg, &sample, frequency).await;
        let streams = Command::new(&self.ffprobe)
            .args(["-v", "error", "-show_entries", "stream=codec_type", "-of", "csv=p=0"])
            .arg(&sample)
            .output()
            .await
            .unwrap();
        let listed = String::from_utf8_lossy(&streams.stdout);
        let mut kinds: Vec<_> = listed.lines().filter(|line| !line.is_empty()).collect();
        kinds.dedup();
        assert_eq!(kinds, ["audio"]);
    }
}

fn replace_all(bytes: &mut [u8], from: &[u8], to: &[u8]) {
    let mut found = 0;
    for start in 0..=bytes.len() - from.len() {
        if &bytes[start..start + from.len()] == from {
            bytes[start..start + from.len()].copy_from_slice(to);
            found += 1;
        }
    }
    assert!(found > 0);
}

fn set_stream_type(ts: &mut [u8], from: u8, to: u8) {
    const PMT_PID: u16 = 0x1000;
    let length = |high: u8, low: u8| usize::from(u16::from_be_bytes([high & 0x0f, low]));
    let mut found = 0;
    for packet in ts.as_chunks_mut::<188>().0 {
        if u16::from_be_bytes([packet[1] & 0x1f, packet[2]]) != PMT_PID || packet[1] & 0x40 == 0 {
            continue;
        }
        let start = 5 + usize::from(packet[4]);
        let end = start + 3 + length(packet[start + 1], packet[start + 2]);
        let section = &mut packet[start..end];
        let checksum = section.len() - 4;
        let mut stream = 12 + length(section[10], section[11]);
        while stream < checksum {
            if section[stream] == from {
                section[stream] = to;
                found += 1;
            }
            stream += 5 + length(section[stream + 3], section[stream + 4]);
        }
        let crc = section[..checksum].iter().fold(u32::MAX, |crc, byte| {
            (0..8).fold(crc ^ (u32::from(*byte) << 24), |crc, _| {
                (crc << 1) ^ if crc >> 31 == 1 { 0x04c1_1db7 } else { 0 }
            })
        });
        section[checksum..].copy_from_slice(&crc.to_be_bytes());
    }
    assert!(found > 0);
}

fn set_picture_content(ts: &mut [u8], content: &[u8]) {
    const PICTURE_PID: u16 = 0x100;
    let mut content = content.iter().copied().cycle();
    for packet in ts.as_chunks_mut::<188>().0 {
        if u16::from_be_bytes([packet[1] & 0x1f, packet[2]]) != PICTURE_PID {
            continue;
        }
        let mut start = 4;
        if packet[3] & 0x20 != 0 {
            start += 1 + usize::from(packet[4]);
        }
        if packet[1] & 0x40 != 0 {
            start += 9 + usize::from(packet[start + 8]);
        }
        packet[start..].fill_with(|| content.next().unwrap());
    }
}

/// FFmpeg names a picture of an unknown type by its content, so that has to be unreadable too.
fn hide_picture(ts: &mut [u8], stream_type: u8, content: &[u8]) {
    set_stream_type(ts, MPEG2_VIDEO, stream_type);
    set_picture_content(ts, content);
}

async fn finished_playlist(manager: &PlaybackManager, response: &PlaybackResponse) -> String {
    timeout(Duration::from_secs(20), async {
        loop {
            let playlist = served(manager, response, "index.m3u8").await;
            let playlist = String::from_utf8(playlist).unwrap();
            if playlist.contains("#EXT-X-ENDLIST") {
                return playlist;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the playlist must end with its source")
}

fn length(playlist: &str) -> f64 {
    playlist
        .lines()
        .filter_map(|line| line.strip_prefix("#EXTINF:")?.split(',').next()?.parse::<f64>().ok())
        .sum()
}

#[tokio::test]
#[ignore = "requires real FFmpeg and ffprobe; loopback fixtures only"]
async fn real_files_with_sound_only_play_from_the_place_asked_for_to_their_end() {
    let tools = Tools::new();
    tools.sound().await;
    tools.make("cover.jpg", &["-f", "lavfi", "-i", COVER, "-frames:v", "1"]).await;
    let cover = [
        "-i", "tone.m4a", "-i", "cover.jpg", "-map", "0:a", "-map", "1:v", "-c:v", "copy",
        "-disposition:v:0", "attached_pic",
    ];
    tokio::fs::write(
        tools.path("chapters.txt"),
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1\nSTART=0\nEND=8\ntitle=One\n[CHAPTER]\nTIMEBASE=1/1\nSTART=8\nEND=16\ntitle=Two\n",
    )
    .await
    .unwrap();
    tools.make("plain.mkv", &["-i", "tone.m4a", "-c", "copy"]).await;
    tools.make("plain.ts", &["-i", "tone.m4a", "-c", "copy"]).await;
    tools.make("cover.m4a", &[&cover[..], &["-c:a", "copy"]].concat()).await;
    tools.make("cover.flac", &[&cover[..], &["-c:a", "flac"]].concat()).await;
    tools
        .make(
            "chapters.m4b",
            &["-i", "tone.m4a", "-i", "chapters.txt", "-map_metadata", "1", "-c", "copy", "-f", "mp4"],
        )
        .await;
    tools.make("list.m3u8", &["-i", "tone.m4a", "-c", "copy", "-f", "hls", "-hls_time", "4", "-hls_list_size", "0"]).await;
    tokio::fs::write(
        tools.path("master.m3u8"),
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=140000,CODECS=\"mp4a.40.2\"\nlist.m3u8\n",
    )
    .await
    .unwrap();
    tools.make("fragments.m3u8", &["-i", "tone.m4a", "-c", "copy", "-f", "hls", "-hls_time", "4", "-hls_list_size", "0", "-hls_segment_type", "fmp4"]).await;
    tools.make("tone.aac", &["-i", "tone.m4a", "-c", "copy"]).await;
    tools.make("tone.ac3", &["-i", "tone.m4a", "-c:a", "ac3"]).await;
    tools.film("film.ts", "mpeg2video").await;
    tools.edited("film.ts", "sections.ts", |ts| set_stream_type(ts, MPEG2_VIDEO, 0x05)).await;
    tokio::fs::write(tools.path("silence.mp3"), SILENT_MP3_FRAME.repeat(613)).await.unwrap();
    for (list, segment) in [("aac.m3u8", "tone.aac"), ("ac3.m3u8", "tone.ac3"), ("mp3.m3u8", "silence.mp3")] {
        tokio::fs::write(
            tools.path(list),
            format!("#EXTM3U\n#EXT-X-TARGETDURATION:16\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:16,\n{segment}\n#EXT-X-ENDLIST\n"),
        )
        .await
        .unwrap();
    }

    let (base, server) = fixture_server(tools.root.path()).await;
    let manager = tools.manager(1);
    for (file, position, audio_mode, tone) in [
        ("plain.mkv", 0.0, "copy", Some(440.0)),
        ("plain.mkv", 8.0, "copy", Some(880.0)),
        ("plain.ts", 8.0, "copy", Some(880.0)),
        ("cover.m4a", 0.0, "copy", Some(440.0)),
        ("cover.m4a", 8.0, "copy", Some(880.0)),
        ("cover.flac", 8.0, "encode", Some(880.0)),
        ("chapters.m4b", 8.0, "copy", Some(880.0)),
        ("list.m3u8", 0.0, "copy", Some(440.0)),
        ("master.m3u8", 8.0, "copy", Some(880.0)),
        ("fragments.m3u8", 8.0, "copy", Some(880.0)),
        ("aac.m3u8", 0.0, "copy", Some(440.0)),
        ("ac3.m3u8", 0.0, "encode", Some(440.0)),
        ("mp3.m3u8", 0.0, "encode", None),
        ("sections.ts", 0.0, "copy", Some(440.0)),
        ("silence.mp3", 8.0, "encode", None),
    ] {
        let case = format!("{file} from {position}");
        let output = manager
            .start(format!("{base}/{file}"), HashMap::new(), position, None, false)
            .await
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(output.format, "hls", "{case}");
        assert_eq!(output.video_mode, "none", "{case}");
        assert_eq!(output.audio_mode, audio_mode, "{case}");
        assert_eq!(output.position, position, "{case}");
        assert_eq!(output.selected_audio.as_ref().unwrap().output_stream_index, 0, "{case}");
        assert!((output.duration - SECONDS).abs() < 0.2, "{case}: {}", output.duration);
        let playlist = finished_playlist(&manager, &output).await;
        let rest = length(&playlist);
        assert!((rest - (SECONDS - position)).abs() < 0.3, "{case}: {rest} in {playlist}");
        if let Some(frequency) = tone {
            tools.plays_tone(&manager, &output, frequency).await;
        }
        assert!(manager.stop(&output.id).await);
    }
    manager.shutdown().await;
    server.abort();
}

#[tokio::test]
#[ignore = "requires real FFmpeg and ffprobe; loopback fixtures only"]
async fn real_sound_only_fits_receivers_that_ask_for_a_certain_output() {
    let tools = Tools::new();
    tools.sound().await;
    tools.make("plain.mkv", &["-i", "tone.m4a", "-c", "copy"]).await;
    let (base, server) = fixture_server(tools.root.path()).await;
    let manager = tools.manager(1);
    let mpeg_ts = Capabilities {
        receiver: Some(stereo_ts_receiver()),
        ..stereo_caps()
    };
    for (case, caps, reason, fmp4, audio_mode) in [
        ("MPEG-TS only", mpeg_ts, None, false, "copy"),
        ("sound apart from the picture", stereo_caps(), None, true, "copy"),
        ("only the sound converted", stereo_caps(), Some("audio-codec"), true, "encode"),
    ] {
        let output = manager
            .start_with_selection(
                format!("{base}/plain.mkv"),
                HashMap::new(),
                8.0,
                Some(caps),
                reason.is_some(),
                false,
                None,
                reason.map(converting).unwrap_or_default(),
            )
            .await
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(output.video_mode, "none", "{case}");
        assert_eq!(output.audio_mode, audio_mode, "{case}");
        assert!(output.url.ends_with("/index.m3u8"), "{case}: {}", output.url);
        let playlist = finished_playlist(&manager, &output).await;
        assert_eq!(playlist.contains("#EXT-X-MAP:"), fmp4, "{case}: {playlist}");
        tools.plays_tone(&manager, &output, 880.0).await;
        assert!(manager.stop(&output.id).await);
    }
    manager.shutdown().await;
    server.abort();
}

#[tokio::test]
#[ignore = "requires real FFmpeg and ffprobe; loopback fixtures only"]
async fn real_sound_with_text_plays_all_of_its_sound() {
    let tools = Tools::new();
    tools.sound().await;
    tools.lines().await;
    tools
        .make("text.mkv", &["-i", "tone.m4a", "-i", "lines.srt", "-c:a", "copy", "-c:s", "srt", "-metadata:s:s:0", "language=eng"])
        .await;
    let (base, server) = fixture_server(tools.root.path()).await;
    let manager = tools.manager(1);
    let output = manager
        .start_with_selection(
            format!("{base}/text.mkv"),
            HashMap::new(),
            8.0,
            None,
            false,
            false,
            None,
            TrackSelection {
                preferred_subtitle_language: Some("en".into()),
                ..TrackSelection::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(output.video_mode, "none");
    assert!(output.subtitle_tracks.is_empty() && !output.subtitles_supported);
    let playlist = finished_playlist(&manager, &output).await;
    assert!((length(&playlist) - 8.0).abs() < 0.3, "{playlist}");
    tools.plays_tone(&manager, &output, 880.0).await;
    let text = original_track(&manager, &format!("{base}/text.mkv"), "subtitle-1.vtt").await;
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("00:01.000 --> 00:02.000\nBefore."), "{text}");
    assert!(text.contains("00:10.000 --> 00:12.000\nAfter."), "{text}");
    manager.shutdown().await;
    server.abort();
}

#[tokio::test]
#[ignore = "requires real FFmpeg and ffprobe; loopback fixtures only"]
async fn real_source_whose_picture_is_unreadable_stays_refused() {
    let tools = Tools::new();
    tools.sound().await;
    for (file, codec) in [("film.ts", "mpeg2video"), ("film.mkv", "mpeg2video"), ("film.mp4", "libx264")] {
        tools.film(file, codec).await;
    }
    for (file, stream_type, content) in [
        ("unknown.ts", 0x34, NOISE),
        ("guessed.ts", 0x34, &SILENT_MP3_FRAME[..]),
        ("private.ts", 0x06, NOISE),
    ] {
        tools.edited("film.ts", file, |ts| hide_picture(ts, stream_type, content)).await;
    }
    tools.edited("film.mkv", "unknown.mkv", |bytes| replace_all(bytes, b"V_MPEG2", b"V_MPEG9")).await;
    tools.edited("film.mp4", "unknown.mp4", |bytes| replace_all(bytes, b"avc1", b"zvc1")).await;
    tools.make("sound.m3u8", &["-i", "tone.m4a", "-c", "copy", "-f", "hls", "-hls_time", "4", "-hls_list_size", "0"]).await;
    tokio::fs::write(tools.path("empty.m3u8"), "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n")
        .await
        .unwrap();
    tokio::fs::write(
        tools.path("lost.m3u8"),
        "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"a\",DEFAULT=YES,URI=\"sound.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=900000,CODECS=\"avc1.42c00c,mp4a.40.2\",RESOLUTION=160x90,AUDIO=\"a\"\nempty.m3u8\n",
    )
    .await
    .unwrap();
    let (base, server) = fixture_server(tools.root.path()).await;
    let manager = tools.manager(1);
    for file in ["unknown.ts", "guessed.ts", "private.ts", "unknown.mkv", "unknown.mp4", "lost.m3u8"] {
        let answer = manager
            .start(format!("{base}/{file}"), HashMap::new(), 0.0, None, false)
            .await;
        let error = answer.map(|output| output.video_mode).expect_err(file);
        eprintln!("{file}: {error}");
        if file.ends_with(".ts") || file.ends_with(".m3u8") {
            assert_eq!(error, NO_PICTURE, "{file}");
        }
    }
    manager.shutdown().await;
    server.abort();
}

#[tokio::test]
#[ignore = "requires real FFmpeg and ffprobe; loopback fixtures only"]
async fn real_long_sound_waits_for_its_listener() {
    let tools = Tools::new();
    tools.sound().await;
    tools.make("low.m4a", &["-i", "tone.m4a", "-ac", "1", "-c:a", "aac", "-b:a", "24k"]).await;
    tools
        .make("hours.m4a", &["-stream_loop", "449", "-i", "low.m4a", "-c", "copy", "-movflags", "faststart"])
        .await;
    let (base, server) = fixture_server(tools.root.path()).await;
    let manager = tools.manager(1);
    let output = manager
        .start(format!("{base}/hours.m4a"), HashMap::new(), 0.0, None, false)
        .await
        .unwrap();
    assert!((output.duration - 7200.0).abs() < 20.0, "{}", output.duration);
    let dir = tools.path("media").join(&output.id);
    let paused = timeout(Duration::from_secs(20), async {
        loop {
            let before = newest_segment(&dir).await.unwrap_or(0);
            sleep(Duration::from_millis(1500)).await;
            let after = newest_segment(&dir).await.unwrap_or(0);
            if after > HLS_THROTTLE_AHEAD_SEGMENTS && after == before {
                return after;
            }
        }
    })
    .await
    .expect("sound must pause ahead of an idle listener");
    assert!(
        paused < u64::from(HLS_WINDOW_SECONDS / HLS_SEGMENT_SECONDS),
        "the listener's first segment must still be listed: {paused}"
    );
    assert!(cache_safe(&dir, None).await);
    assert!(manager.input_running(&output.id).await);
    manager.shutdown().await;
    server.abort();
}

async fn live_server(tools: &Tools) -> (String, tokio::task::JoinHandle<()>) {
    const BYTES_AT_ONCE: usize = 188 * 1024;
    let dir = tools.root.path().to_path_buf();
    let router = axum::Router::new().route(
        "/:file",
        axum::routing::get(move |axum::extract::Path(file): axum::extract::Path<String>| async move {
            let bytes = tokio::fs::read(dir.join(&file)).await.unwrap();
            let tenth = if file.starts_with("channel") { bytes.len() / (10 * SECONDS as usize) } else { 188 * 20 };
            axum::body::Body::from_stream(async_stream::stream! {
                let (burst, rest) = bytes.split_at(bytes.len().min(BYTES_AT_ONCE));
                yield Ok::<_, std::io::Error>(axum::body::Bytes::copy_from_slice(burst));
                for chunk in rest.chunks(tenth) {
                    sleep(Duration::from_millis(100)).await;
                    yield Ok(axum::body::Bytes::copy_from_slice(chunk));
                }
                std::future::pending::<()>().await;
            })
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    (base, tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }))
}

async fn tune_in(manager: &PlaybackManager, source: String, caps: Capabilities) -> Result<PlaybackResponse, String> {
    let prepared = manager
        .prepare_shared_with_selection(
            source,
            HashMap::new(),
            0.0,
            Some(caps),
            false,
            true,
            TrackSelection::default(),
            "scope".into(),
        )
        .await?;
    prepared.start().await
}

#[tokio::test]
#[ignore = "requires real FFmpeg and ffprobe; loopback fixtures only"]
async fn real_radio_channel_is_shared() {
    let tools = Tools::new();
    tools.sound().await;
    tools
        .make("radio.ts", &["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=60", "-ac", "2", "-c:a", "aac", "-b:a", "128k"])
        .await;
    tools.lines().await;
    tools
        .make("radio-text.mkv", &["-i", "radio.ts", "-i", "lines.srt", "-c:a", "copy", "-c:s", "srt"])
        .await;
    tools.film("film.ts", "mpeg2video").await;
    tools.edited("film.ts", "sections.ts", |ts| set_stream_type(ts, MPEG2_VIDEO, 0x05)).await;
    tools.edited("film.ts", "odd-sound.ts", |ts| set_stream_type(ts, AAC, 0x90)).await;
    let (base, server) = live_server(&tools).await;
    let manager = tools.manager(3);
    let start = |file, caps| tune_in(&manager, format!("{base}/{file}"), caps);
    let radio = start("radio.ts", Capabilities::default()).await.unwrap();
    assert!(radio.live && radio.duration == 0.0);
    assert_eq!((radio.video_mode.as_str(), radio.audio_mode.as_str()), ("none", "copy"));
    tools.plays_tone(&manager, &radio, 440.0).await;
    let receiver = Capabilities {
        receiver: Some(stereo_ts_receiver()),
        direct_hls: None,
        ..stereo_caps()
    };
    let second = start("radio.ts", receiver).await.unwrap();
    assert_eq!(second.video_mode, "none");
    assert_eq!(manager.source_upstream_connections(&format!("{base}/radio.ts")), 1);
    assert!(manager.stop(&radio.id).await && manager.stop(&second.id).await);

    let text = start("radio-text.mkv", Capabilities::default()).await.unwrap();
    assert_eq!(text.video_mode, "none");
    assert!(text.subtitle_tracks.is_empty() && !text.subtitles_supported);
    tools.plays_tone(&manager, &text, 440.0).await;
    let joined = start("radio-text.mkv", Capabilities::default()).await.unwrap();
    assert_eq!(manager.source_upstream_connections(&format!("{base}/radio-text.mkv")), 1);
    assert!(manager.stop(&text.id).await && manager.stop(&joined.id).await);

    let sections = start("sections.ts", Capabilities::default()).await.unwrap();
    assert_eq!(sections.video_mode, "none");
    assert!(manager.stop(&sections.id).await);

    let film = start("odd-sound.ts", Capabilities::default()).await.unwrap();
    assert_eq!((film.video_mode.as_str(), film.selected_audio.is_some()), ("encode", true));
    assert!(manager.stop(&film.id).await);
    manager.shutdown().await;
    server.abort();
}

#[tokio::test]
#[ignore = "requires real FFmpeg and ffprobe; loopback fixtures only"]
async fn real_channel_with_an_unreadable_picture_is_refused() {
    let tools = Tools::new();
    tools.sound().await;
    tools.channel("channel.ts").await;
    tools.film("film.ts", "mpeg2video").await;
    tools.edited("channel.ts", "channel-unknown.ts", |ts| hide_picture(ts, 0x34, NOISE)).await;
    tools.edited("channel.ts", "channel-guessed.ts", |ts| hide_picture(ts, 0x34, &SILENT_MP3_FRAME)).await;
    tools.edited("film.ts", "slow-unknown.ts", |ts| hide_picture(ts, 0x34, NOISE)).await;
    let (base, server) = live_server(&tools).await;
    let manager = tools.manager(1);
    for (file, refusal) in [
        ("channel-unknown.ts", NO_PICTURE),
        ("channel-guessed.ts", NO_PICTURE),
        ("slow-unknown.ts", "Could not inspect source video safely; try another stream"),
    ] {
        let answer = tune_in(&manager, format!("{base}/{file}"), Capabilities::default()).await;
        let error = answer.map(|output| output.video_mode).expect_err(file);
        eprintln!("{file}: {error}");
        assert_eq!(error, refusal, "{file}");
    }
    manager.shutdown().await;
    server.abort();
}
