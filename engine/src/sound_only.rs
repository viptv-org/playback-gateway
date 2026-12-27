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

const SOUND_AND_TEXT_CODECS: [&str; 17] = [
    "mp4a", "ac-3", "ec-3", "ac-4", "opus", "flac", "mp3", "alac", "vorbis", "dtsc", "dtse",
    "dtsh", "dtsl", "dtsx", "mhm1", "stpp", "wvtt",
];

impl ProbeStream {
    fn may_be_unread_picture(&self) -> bool {
        let tag = self
            .codec_tag
            .as_deref()
            .and_then(|tag| u32::from_str_radix(tag.trim_start_matches("0x"), 16).ok());
        match self.codec_type.as_deref() {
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
                .any(|stream| stream.is_video() || stream.may_be_unread_picture())
    }

    fn is_hls(&self) -> bool {
        self.format["format_name"]
            .as_str()
            .is_some_and(|names| names.split(',').any(|name| name == "hls"))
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
        if !probe.is_hls() {
            return Ok(true);
        }
        let source = direct::Direct::prepare_with(
            crate::validate_url(url)?,
            &sanitize::header_map(headers),
            "hls",
            permits,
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
