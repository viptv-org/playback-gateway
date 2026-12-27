//! Sources with sound and no picture, told apart from sources whose picture FFmpeg cannot read.
use super::direct::playlist::{attributes, quoted_attribute};
use super::*;

/// MPEG-TS stream types for sections, metadata, text and cues.
const TS_DATA: [u32; 18] = [
    0x05, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a,
    0x1d, 0x86,
];
const TS_PRIVATE_DATA: u32 = 0x06;
const CUEI: u32 = u32::from_le_bytes(*b"CUEI");
/// MPEG-TS stream types whose sound FFmpeg reads from the type or its descriptors.
const TS_SOUND: [u32; 17] = [
    0x06, 0x0f, 0x11, 0x1c, 0x2d, 0x2e, 0x81, 0x82, 0x83, 0x84, 0x85, 0x87, 0x8a, 0xa1, 0xa2, 0xc1,
    0xc2,
];

const SOUND_AND_TEXT_CODECS: [&str; 17] = [
    "mp4a", "ac-3", "ec-3", "ac-4", "opus", "flac", "mp3", "alac", "vorbis", "dtsc", "dtse",
    "dtsh", "dtsl", "dtsx", "mhm1", "stpp", "wvtt",
];

/// FFmpeg guesses the codec of a stream of any other type and often takes noise for MP3.
pub(super) fn guessed_sound(format_name: &str, codec: &str, tag: u32) -> bool {
    format_name
        .split(',')
        .any(|name| matches!(name, "mpegts" | "hls"))
        && match tag {
            0 | 0x03 | 0x04 | 0x100.. => false,
            _ => !TS_SOUND.contains(&tag) || matches!(codec, "mp1" | "mp2" | "mp3"),
        }
}

impl ProbeStream {
    fn may_be_unread_picture(&self, format_name: &str) -> bool {
        let tag = self
            .codec_tag
            .as_deref()
            .and_then(|tag| u32::from_str_radix(tag.trim_start_matches("0x"), 16).ok());
        match self.codec_type.as_deref() {
            Some("audio") => guessed_sound(
                format_name,
                self.codec_name.as_deref().unwrap_or_default(),
                tag.unwrap_or_default(),
            ),
            None | Some("unknown") => tag.is_none_or(|tag| tag != CUEI && !TS_DATA.contains(&tag)),
            Some("data") => {
                tag == Some(TS_PRIVATE_DATA)
                    && matches!(self.codec_name.as_deref(), None | Some("bin_data" | "unknown"))
            }
            _ => false,
        }
    }
}

impl Probe {
    pub(super) fn lists_only_sound(&self) -> bool {
        self.streams
            .iter()
            .any(|stream| stream.codec_type.as_deref() == Some("audio"))
            && !self
                .streams
                .iter()
                .any(|stream| stream.is_video() || stream.may_be_unread_picture(self.format_name()))
    }

    /// Without a picture FFmpeg's HLS muxer also cuts at a text packet and loses that segment.
    pub(super) fn for_output(self: &Arc<Self>) -> Arc<Self> {
        let mut probe = self.clone();
        if self.sound_only {
            Arc::make_mut(&mut probe)
                .streams
                .retain(|stream| stream.codec_type.as_deref() != Some("subtitle"));
        }
        probe
    }

    fn format_name(&self) -> &str {
        self.format["format_name"].as_str().unwrap_or_default()
    }
}

/// FFmpeg leaves out a variant whose playlist it cannot open and still succeeds.
fn may_announce_picture(playlist: &str) -> bool {
    let lines = || playlist.lines().map(str::trim);
    let variants = lines()
        .filter(|line| line.starts_with("#EXT-X-STREAM-INF:"))
        .count();
    lines().any(|line| {
        if line.starts_with("#EXT-X-I-FRAME-STREAM-INF:") {
            return true;
        }
        if let Some(media) = line.strip_prefix("#EXT-X-MEDIA:") {
            return attributes(media).any(|attribute| attribute == "TYPE=VIDEO");
        }
        let Some(variant) = line.strip_prefix("#EXT-X-STREAM-INF:") else {
            return false;
        };
        let codecs =
            attributes(variant).find_map(|attribute| quoted_attribute(attribute, "CODECS"));
        attributes(variant).any(|attribute| {
            ["RESOLUTION=", "FRAME-RATE=", "VIDEO=", "VIDEO-RANGE="]
                .iter()
                .any(|name| attribute.starts_with(name))
                || codecs.is_none() && attribute.starts_with("AUDIO=")
        }) || match codecs {
            Some(codecs) => codecs.split(',').any(|codec| {
                let name = codec.trim().split('.').next().unwrap_or_default();
                !SOUND_AND_TEXT_CODECS
                    .iter()
                    .any(|known| name.eq_ignore_ascii_case(known))
            }),
            None => variants > 1,
        }
    })
}

impl PlaybackManager {
    pub(super) async fn sound_only(
        &self,
        probe: &Probe,
        url: &str,
        headers: &str,
        permits: Option<Arc<InputPermits>>,
    ) -> Result<bool, String> {
        if !probe.lists_only_sound() {
            return Ok(false);
        }
        if !probe.format_name().split(',').any(|name| name == "hls") {
            return Ok(true);
        }
        let source = direct::Direct::prepare_with(
            crate::validate_url(url)?,
            &sanitize::header_map(headers),
            "hls",
            permits,
            false,
        )
        .await?;
        let playlist = source.root_playlist().await?;
        Ok(!may_announce_picture(&String::from_utf8_lossy(&playlist)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(streams: serde_json::Value) -> Probe {
        serde_json::from_value(serde_json::json!({ "streams": streams })).unwrap()
    }

    #[test]
    fn a_source_with_sound_and_no_picture_is_told_from_one_whose_picture_is_unreadable() {
        let sound = serde_json::json!({"index":0,"codec_type":"audio","codec_name":"aac"});
        for (other, only_sound, case) in [
            (serde_json::json!({"codec_type":"subtitle","codec_name":"subrip"}), true, "subtitles"),
            (serde_json::json!({"codec_type":"attachment","codec_name":"ttf"}), true, "a font"),
            (serde_json::json!({"codec_type":"video","codec_name":"mjpeg","disposition":{"attached_pic":1}}), true, "a cover"),
            (serde_json::json!({"codec_type":"data","codec_name":"bin_data","codec_tag":"0x74786574"}), true, "chapter titles"),
            (serde_json::json!({"codec_type":"data","codec_name":"timed_id3","codec_tag":"0x0015"}), true, "timed ID3"),
            (serde_json::json!({"codec_type":"data","codec_tag":"0x0000"}), true, "sections"),
            (serde_json::json!({"codec_tag":"0x0005"}), true, "private sections"),
            (serde_json::json!({"codec_tag":"0x000b"}), true, "DSM-CC"),
            (serde_json::json!({"codec_tag":"0x49455543"}), true, "SCTE-35 cues"),
            (serde_json::json!({"codec_type":"video","codec_name":"h264"}), false, "a picture"),
            (serde_json::json!({"codec_type":"video"}), false, "a picture without a known codec"),
            (serde_json::json!({"codec_tag":"0x0034"}), false, "an unknown stream type"),
            (serde_json::json!({"codec_type":"unknown","codec_tag":"0x0080"}), false, "a user private type"),
            (serde_json::json!({"codec_type":"data","codec_name":"bin_data","codec_tag":"0x0006"}), false, "private data"),
            (serde_json::json!({}), false, "a stream without any facts"),
        ] {
            assert_eq!(probe(serde_json::json!([sound, other])).lists_only_sound(), only_sound, "{case}");
        }
        assert!(probe(serde_json::json!([sound])).lists_only_sound());
        assert!(!probe(serde_json::json!([])).lists_only_sound());
        assert!(!probe(serde_json::json!([{"codec_type":"subtitle","codec_name":"subrip"}])).lists_only_sound());
    }

    #[test]
    fn sound_that_ffmpeg_only_guessed_may_be_a_picture() {
        for (format, codec, tag, guessed, case) in [
            ("mpegts", "mp3", "0x0034", true, "an unknown type"),
            ("hls", "mp3", "0x0080", true, "a user private type"),
            ("mpegts", "mp3", "0x0006", true, "MP3 in private data"),
            ("mpegts", "mp3", "0x0003", false, "MPEG-1 sound"),
            ("mpegts", "mp2", "0x0004", false, "MPEG-2 sound"),
            ("mpegts", "aac", "0x000f", false, "AAC"),
            ("mpegts", "aac_latm", "0x0011", false, "LATM"),
            ("mpegts", "eac3", "0x0006", false, "DVB sound in private data"),
            ("mpegts", "ac3", "0x0081", false, "ATSC sound"),
            ("mpegts", "ac3", "0x332d4341", false, "sound named by its registration"),
            ("hls", "aac", "0x0000", false, "plain AAC segments"),
            ("hls", "mp3", "0x0000", false, "plain MP3 segments"),
            ("hls", "ac3", "0x0000", false, "plain AC-3 segments"),
            ("hls", "aac", "0x6134706d", false, "fragmented MP4"),
            ("avi", "mp3", "0x0055", false, "a container with its own tags"),
        ] {
            let facts: Probe = serde_json::from_value(serde_json::json!({
                "streams": [{"index":0,"codec_type":"audio","codec_name":codec,"codec_tag":tag}],
                "format": {"format_name":format}
            }))
            .unwrap();
            assert_eq!(facts.lists_only_sound(), !guessed, "{case}");
        }
    }

    #[test]
    fn a_playlist_that_names_a_picture_is_never_sound_only() {
        for (playlist, picture) in [
            ("#EXTINF:4,\na.ts", false),
            ("#EXT-X-STREAM-INF:BANDWIDTH=64000\na.m3u8", false),
            ("#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"mp4a.40.2\"\na.m3u8", false),
            ("#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"mp4a.40.2\",AUDIO=\"a\"\na.m3u8", false),
            ("#EXT-X-STREAM-INF:BANDWIDTH=1,CODECS=\"mp4a.40.5\"\na.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2,CODECS=\"fLaC\"\nb.m3u8", false),
            ("#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"a, b\",URI=\"a.m3u8\"", false),
            ("#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"avc1.4d401f,mp4a.40.2\"\nv.m3u8", true),
            ("#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"vvc1.1.L93\"\nv.m3u8", true),
            ("#EXT-X-STREAM-INF:BANDWIDTH=64000,RESOLUTION=640x360\nv.m3u8", true),
            ("#EXT-X-STREAM-INF:BANDWIDTH=64000,FRAME-RATE=25\nv.m3u8", true),
            ("#EXT-X-STREAM-INF:BANDWIDTH=64000,AUDIO=\"a\"\nv.m3u8", true),
            ("#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2\nb.m3u8", true),
            ("#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"v\",NAME=\"v\",URI=\"v.m3u8\"", true),
            ("#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=1,URI=\"i.m3u8\"", true),
        ] {
            assert_eq!(may_announce_picture(&format!("#EXTM3U\n{playlist}\n")), picture, "{playlist}");
        }
    }
}
