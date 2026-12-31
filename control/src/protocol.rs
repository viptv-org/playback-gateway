use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt};

pub const API_VERSION: u32 = 1;
pub const VIEWER_LEASE_SECONDS: u64 = 60;
pub const RENEW_AFTER_SECONDS: u64 = 20;
pub const IDLE_GRACE_SECONDS: u64 = 15;
pub const STARTUP_DEADLINE_SECONDS: u64 = 120;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    pub live: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_file_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trackers: Vec<String>,
}
impl fmt::Debug for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Input")
            .field("live", &self.live)
            .field("source", &"<redacted>")
            .finish()
    }
}
impl Input {
    pub fn torrent(&self) -> bool {
        self.url.starts_with("magnet:") || source_extension(&self.url) == Some("torrent".into())
    }
    pub fn mediated_http(&self) -> bool {
        !self.headers.is_empty() && !self.torrent() && !self.archive()
    }
    pub fn authenticated_hls(&self) -> bool {
        !self.headers.is_empty()
            && matches!(source_extension(&self.url).as_deref(), Some("m3u8" | "m3u"))
    }
    pub fn owned_source(&self) -> bool {
        self.torrent() || self.archive() || self.mediated_http()
    }
    pub fn startup_seconds(&self) -> u64 {
        if self.torrent() {
            STARTUP_DEADLINE_SECONDS
        } else {
            30
        }
    }
    pub fn archive(&self) -> bool {
        source_extension(&self.url).is_some_and(|extension| extension == "rar")
    }
    /// Structural validation only. DNS, redirects and child resources must also
    /// pass the media network policy before any engine is allowed to fetch them.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.url.len() > 8192 || self.url.chars().any(char::is_control) {
            return Err("invalid_input");
        }
        let url = url::Url::parse(&self.url).map_err(|_| "invalid_input")?;
        if url.scheme() == "magnet" {
            playback_engine::input::validate_magnet(&self.url).map_err(|_| "invalid_input")?;
            if !self.headers.is_empty() {
                return Err("invalid_headers");
            }
        } else if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err("invalid_input");
        }
        if self.file_index.is_some_and(|index| index > 65535)
            || (self.file_index.is_some() && !self.torrent())
        {
            return Err("invalid_input");
        }
        if self.archive_index.is_some_and(|index| index > 65535)
            || self.expected_file_size.is_some_and(|size| {
                size == 0 || size > 9007199254740991 || self.file_index.is_none()
            })
            || self.trackers.len() > 32
            || (!self.torrent()
                && (self.archive_index.is_some()
                    || self.expected_file_size.is_some()
                    || !self.trackers.is_empty()))
            || self.trackers.iter().any(|tracker| {
                tracker.len() > 2048
                    || tracker.chars().any(char::is_control)
                    || url::Url::parse(tracker).map_or(true, |url| {
                        !matches!(url.scheme(), "http" | "https" | "udp")
                            || url.host_str().is_none()
                            || !url.username().is_empty()
                            || url.password().is_some()
                            || url.fragment().is_some()
                    })
            })
        {
            return Err("invalid_input");
        }
        if (self.torrent() || self.archive()) && self.live {
            return Err("unsupported_output");
        }
        if self.headers.len() > 32
            || self
                .headers
                .keys()
                .map(|key| key.to_ascii_lowercase())
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != self.headers.len()
            || self.headers.iter().any(|(key, value)| {
                key.is_empty()
                    || key.len() > 128
                    || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    || value.len() > 4096
                    || value.chars().any(char::is_control)
                    || matches!(
                        key.to_ascii_lowercase().as_str(),
                        "host"
                            | "connection"
                            | "content-length"
                            | "transfer-encoding"
                            | "proxy-authorization"
                            | "x-playback-egress-proxy"
                            | "x-playback-validated-egress-proxy"
                            | "x-playback-normalize-hls"
                    )
            })
        {
            return Err("invalid_headers");
        }
        Ok(())
    }
}

fn source_extension(source: &str) -> Option<String> {
    let url = url::Url::parse(source).ok()?;
    let path = url.path();
    Some(path.rsplit_once('.')?.1.to_ascii_lowercase())
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputProtocol {
    Hls,
    Progressive,
    /// Prefer verified original H264/AAC MP4; otherwise prepare ordinary HLS.
    NativeMp4,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Conversion {
    #[default]
    Auto,
    Audio,
    Video,
    AudioVideo,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AudioPolicy {
    StereoAac,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Output {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_policy: Option<AudioPolicy>,
    #[serde(default)]
    pub conversion: Conversion,
    pub protocol: OutputProtocol,
    pub video_codecs: Vec<String>,
    pub audio_codecs: Vec<String>,
    pub max_width: u32,
    pub max_height: u32,
    pub audio_track: Option<u32>,
    /// Zero-based ordinal among input audio streams, distinct from audio_track.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_audio_index: Option<u32>,
    pub subtitle_track: Option<u32>,
    pub audio_language: Option<String>,
    pub preferred_audio_language: Option<String>,
    pub preferred_subtitle_language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle_mode: Option<playback_engine::SubtitleMode>,
    #[serde(default)]
    pub subtitles_off: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receiver: Option<Receiver>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Receiver {
    #[serde(default)]
    pub ten_bit: bool,
    #[serde(default)]
    pub hdr: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub video: Vec<ReceiverVideo>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub demuxed_audio: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hls_ts_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eac3_channels: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReceiverVideo {
    pub codec: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    pub max_height: u32,
    #[serde(default)]
    pub ten_bit: bool,
    #[serde(default)]
    pub hdr: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hdr_formats: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_level: Option<u32>,
}

fn valid_codec_name(codec: &str) -> bool {
    !codec.is_empty()
        && codec.len() <= 32
        && codec
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn canonical_video_codec(codec: &str) -> String {
    match codec.to_ascii_lowercase().as_str() {
        "avc" | "h264" => "h264".into(),
        "h265" | "hevc" => "hevc".into(),
        other => other.into(),
    }
}

impl Receiver {
    fn validate(&self) -> Result<(), &'static str> {
        if (self.hdr && !self.ten_bit)
            || (self.demuxed_audio && self.hls_ts_only)
            || self.video.len() > 16
        {
            return Err("invalid_output");
        }
        let mut seen = std::collections::BTreeSet::new();
        for entry in &self.video {
            if !valid_codec_name(&entry.codec)
                || entry
                    .max_width
                    .is_some_and(|width| !(2..=16384).contains(&width))
                || !(2..=16384).contains(&entry.max_height)
                || (entry.hdr && !entry.ten_bit)
                || entry.hdr_formats.len() > 8
                || (!entry.hdr_formats.is_empty() && !entry.ten_bit)
                || entry
                    .max_level
                    .is_some_and(|level| !(10..=255).contains(&level))
                || !seen.insert(canonical_video_codec(&entry.codec))
            {
                return Err("invalid_output");
            }
            let mut seen_hdr = std::collections::BTreeSet::new();
            for format in &entry.hdr_formats {
                if !matches!(format.as_str(), "hdr10" | "hlg" | "dolby_vision")
                    || !seen_hdr.insert(format.as_str())
                {
                    return Err("invalid_output");
                }
            }
        }
        Ok(())
    }
}
impl Output {
    pub(crate) fn capabilities(&self) -> playback_engine::Capabilities {
        use playback_engine::Capabilities;
        let has = |codecs: &[String], name: &str| codecs.iter().any(|codec| codec == name);
        let progressive = self.protocol == OutputProtocol::Progressive;
        let native_mp4 = self.protocol == OutputProtocol::NativeMp4;
        Capabilities {
            stereo_aac: self.audio_policy == Some(AudioPolicy::StereoAac),
            h264: has(&self.video_codecs, "h264"),
            aac: has(&self.audio_codecs, "aac"),
            hevc: has(&self.video_codecs, "hevc"),
            hevc_sdr: has(&self.video_codecs, "hevc"),
            max_width: self.max_width,
            max_height: self.max_height,
            direct_play: true,
            direct_files: Some(progressive),
            direct_mp4: Some(progressive || native_mp4),
            direct_hls: Some(!progressive && !native_mp4),
            direct_video_codecs: Some(self.video_codecs.clone()),
            direct_audio_codecs: Some(self.audio_codecs.clone()),
            receiver: self.receiver.as_ref().map(|receiver| {
                playback_engine::Receiver {
                    ten_bit: receiver.ten_bit,
                    hdr: receiver.hdr,
                    video: receiver
                        .video
                        .iter()
                        .map(|video| playback_engine::ReceiverVideo {
                            codec: video.codec.clone(),
                            max_width: video.max_width,
                            max_height: video.max_height,
                            ten_bit: video.ten_bit,
                            hdr: video.hdr,
                            hdr_formats: video.hdr_formats.clone(),
                            max_level: video.max_level,
                        })
                        .collect(),
                    demuxed_audio: receiver.demuxed_audio,
                    hls_ts_only: receiver.hls_ts_only,
                    eac3_channels: receiver.eac3_channels,
                }
            }),
            ..Capabilities::default()
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if !(2..=16384).contains(&self.max_width)
            || (self.audio_policy == Some(AudioPolicy::StereoAac)
                && !self.audio_codecs.iter().any(|codec| codec == "aac"))
            || (self.protocol == OutputProtocol::Progressive
                && (self.audio_policy.is_some() || self.conversion != Conversion::Auto))
            || self.audio_track.is_some_and(|index| index > 65535)
            || self.required_audio_index.is_some_and(|index| index > 65535)
            || self.subtitle_track.is_some_and(|index| index > 65535)
            || (self.subtitles_off
                && (self.subtitle_track.is_some() || self.preferred_subtitle_language.is_some()))
            || [
                &self.audio_language,
                &self.preferred_audio_language,
                &self.preferred_subtitle_language,
            ]
            .into_iter()
            .flatten()
            .any(|language| {
                language.is_empty()
                    || language.len() > 35
                    || !language
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            || !(2..=16384).contains(&self.max_height)
            || (self.receiver.is_some() && self.protocol == OutputProtocol::Progressive)
            || self.video_codecs.is_empty()
            || self.audio_codecs.is_empty()
            || self.video_codecs.len() > 16
            || self.audio_codecs.len() > 16
            || self
                .video_codecs
                .iter()
                .chain(&self.audio_codecs)
                .any(|c| !valid_codec_name(c))
        {
            return Err("invalid_output");
        }
        if let Some(receiver) = &self.receiver {
            receiver.validate()?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSession {
    #[serde(skip)]
    pub client_frame_ack: bool,
    #[serde(default)]
    pub deferred: bool,
    pub namespace: String,
    pub input: Input,
    pub output: Output,
    #[serde(default)]
    pub position_seconds: f64,
}
impl CreateSession {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.client_frame_ack && !self.input.torrent() {
            return Err("invalid_input");
        }
        validate_namespace(&self.namespace)?;
        self.input.validate()?;
        self.output.validate()?;
        if self.output.protocol == OutputProtocol::NativeMp4
            && (self.input.live || self.input.torrent() || self.input.archive())
        {
            return Err("unsupported_output");
        }
        if !self.position_seconds.is_finite()
            || !(0.0..=604800.0).contains(&self.position_seconds)
            || (self.input.live && self.position_seconds != 0.0)
        {
            return Err("invalid_position");
        }
        Ok(())
    }
}
pub fn validate_namespace(value: &str) -> Result<(), &'static str> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
    {
        Err("invalid_namespace")
    } else {
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Starting,
    Ready,
    Failed,
    Released,
    Expired,
}

#[cfg(test)]
mod tests {
    #[test]
    fn authenticated_hls_uses_nested_mediation_instead_of_the_binary_range_relay() {
        for (url, expected) in [
            ("https://media.example/index.m3u8?token=fixture", true),
            ("https://media.example/INDEX.M3U", true),
            ("https://media.example/movie.mp4", false),
            ("https://media.example/movie.mp4?name=index.m3u8", false),
        ] {
            let mut input: Input = serde_json::from_value(serde_json::json!({
                "url": url, "live": false, "headers": {"Referer":"https://player.example/"}
            }))
            .unwrap();
            assert_eq!(input.authenticated_hls(), expected);
            input.headers.clear();
            assert!(!input.authenticated_hls());
        }
    }
    #[test]
    fn clients_cannot_assert_a_validated_proxy_route() {
        for name in [
            "x-playback-egress-proxy",
            "X-Playback-Validated-Egress-Proxy",
            "x-playback-normalize-hls",
        ] {
            let input: Input = serde_json::from_value(serde_json::json!({
                "url": "https://media.example/master.m3u8", "live": false,
                "headers": {name: "http://127.0.0.1:1"}
            }))
            .unwrap();
            assert_eq!(input.validate(), Err("invalid_headers"));
        }
    }

    use super::*;
    #[test]
    fn torrent_discovery_and_archive_fields_are_bounded_and_identity_preserving() {
        let base = serde_json::json!({"url":"magnet:?xt=urn:btih:1111111111111111111111111111111111111111", "live":false, "file_index":2,
            "archive_index":4, "expected_file_size":20000000000u64, "trackers":["https://tracker.example/announce"]});
        let input: Input = serde_json::from_value(base.clone()).unwrap();
        assert!(input.validate().is_ok());
        assert_eq!(
            serde_json::to_value(&input).unwrap()["trackers"],
            base["trackers"]
        );
        for (field, value) in [
            ("archive_index", serde_json::json!(65536)),
            ("expected_file_size", serde_json::json!(0)),
            ("trackers", serde_json::json!(["file:///etc/passwd"])),
            (
                "url",
                serde_json::json!("https://provider.example/movie.mp4"),
            ),
        ] {
            let mut invalid = base.clone();
            invalid[field] = value;
            assert!(serde_json::from_value::<Input>(invalid)
                .unwrap()
                .validate()
                .is_err());
        }
    }
    #[test]
    fn torrent_file_selection_is_vod_only_and_bounded() {
        let base = serde_json::json!({"url":"magnet:?xt=urn:btih:1111111111111111111111111111111111111111","live":false,"file_index":2});
        assert!(serde_json::from_value::<Input>(base.clone())
            .unwrap()
            .validate()
            .is_ok());
        for (field, value) in [
            ("live", serde_json::json!(true)),
            ("file_index", serde_json::json!(65536)),
        ] {
            let mut invalid = base.clone();
            invalid[field] = value;
            assert!(serde_json::from_value::<Input>(invalid)
                .unwrap()
                .validate()
                .is_err());
        }
        for source in ["magnet:?xt=urn:btih:bad", "magnet:?xt=urn:btih:1111111111111111111111111111111111111111&x.pe=127.0.0.1:80", "magnet:?xt=urn:btih:1111111111111111111111111111111111111111&tr=https%3A%2F%2Fuser%3Asecret%40tracker.invalid"] {
            let mut invalid = base.clone();
            invalid["url"] = serde_json::json!(source);
            assert!(serde_json::from_value::<Input>(invalid).unwrap().validate().is_err());
        }
    }
    #[test]
    fn stereo_aac_policy_is_opt_in_and_requires_aac_support() {
        let base = serde_json::json!({"protocol":"hls","video_codecs":["h264"],"audio_codecs":["aac","eac3"],"max_width":1920,"max_height":1080});
        let legacy: Output = serde_json::from_value(base.clone()).unwrap();
        assert!(serde_json::to_value(legacy).unwrap().get("audio_policy").is_none());
        let mut safe = base.clone();
        safe["audio_policy"] = "stereo_aac".into();
        let parsed: Output = serde_json::from_value(safe.clone()).unwrap();
        assert!(parsed.validate().is_ok());
        assert_eq!(serde_json::to_value(parsed).unwrap()["audio_policy"], "stereo_aac");
        let mut progressive = safe.clone();
        progressive["protocol"] = "progressive".into();
        assert_eq!(serde_json::from_value::<Output>(progressive.clone()).unwrap().validate(), Err("invalid_output"));
        progressive["audio_policy"] = serde_json::Value::Null;
        progressive["conversion"] = "audio".into();
        assert_eq!(serde_json::from_value::<Output>(progressive).unwrap().validate(), Err("invalid_output"));
        safe["audio_codecs"] = serde_json::json!(["eac3"]);
        assert_eq!(serde_json::from_value::<Output>(safe).unwrap().validate(), Err("invalid_output"));
        let mut unknown = base;
        unknown["audio_policy"] = "surround".into();
        assert!(serde_json::from_value::<Output>(unknown).is_err());
    }

    #[test]
    fn output_conversion_and_track_policy_is_explicit_and_bounded() {
        let base = serde_json::json!({"protocol":"hls","video_codecs":["h264"],"audio_codecs":["aac"],"max_width":3840,"max_height":2160,"audio_track":null,"subtitle_track":null});
        let automatic: Output = serde_json::from_value(base.clone()).unwrap();
        assert_eq!(automatic.conversion, Conversion::Auto);
        assert!(automatic.validate().is_ok());
        assert_eq!(automatic.subtitle_mode, None);
        assert!(!serde_json::to_string(&automatic)
            .unwrap()
            .contains("subtitle_mode"));
        for (mode, expected) in [
            ("always", playback_engine::SubtitleMode::Always),
            ("foreign", playback_engine::SubtitleMode::Foreign),
        ] {
            let mut value = base.clone();
            value["subtitle_mode"] = serde_json::json!(mode);
            let output: Output = serde_json::from_value(value).unwrap();
            assert_eq!(output.subtitle_mode, Some(expected));
            assert!(output.validate().is_ok());
        }
        let mut never = base.clone();
        never["subtitle_mode"] = serde_json::json!("never");
        assert!(serde_json::from_value::<Output>(never).is_err());
        for conversion in ["auto", "audio", "video", "audio_video"] {
            let mut value = base.clone();
            value["conversion"] = serde_json::json!(conversion);
            value["preferred_audio_language"] = serde_json::json!("pt-BR");
            assert!(serde_json::from_value::<Output>(value)
                .unwrap()
                .validate()
                .is_ok());
        }
        for (field, bad) in [
            ("audio_track", serde_json::json!(65536)),
            ("required_audio_index", serde_json::json!(65536)),
            ("subtitle_track", serde_json::json!(65536)),
            ("audio_language", serde_json::json!("en\nsecret")),
            ("preferred_audio_language", serde_json::json!("")),
        ] {
            let mut value = base.clone();
            value[field] = bad;
            assert!(serde_json::from_value::<Output>(value)
                .unwrap()
                .validate()
                .is_err());
        }
        let mut receiver = base.clone();
        receiver["receiver"] = serde_json::json!({"ten_bit": true, "hdr": true});
        let flat_receiver: Output = serde_json::from_value(receiver.clone()).unwrap();
        assert!(flat_receiver.validate().is_ok());
        assert!(!serde_json::to_string(&flat_receiver).unwrap().contains("\"video\""));
        assert!(!serde_json::to_string(&flat_receiver).unwrap().contains("demuxed_audio"));
        assert!(!serde_json::to_string(&flat_receiver).unwrap().contains("hls_ts_only"));

        let mut demuxed = base.clone();
        demuxed["receiver"] = serde_json::json!({"ten_bit": true, "hdr": true, "demuxed_audio": true});
        let demuxed_receiver: Output = serde_json::from_value(demuxed).unwrap();
        assert!(demuxed_receiver.validate().is_ok());
        assert!(demuxed_receiver.receiver.as_ref().unwrap().demuxed_audio);
        assert!(serde_json::to_string(&demuxed_receiver).unwrap().contains("\"demuxed_audio\":true"));
        let mut per_codec = base.clone();
        per_codec["receiver"] = serde_json::json!({
            "ten_bit": true,
            "hdr": true,
            "video": [
                {"codec": "h264", "max_width": 1920, "max_height": 1080, "ten_bit": false, "hdr": false},
                {"codec": "hevc", "max_height": 2160, "ten_bit": true, "hdr": true}
            ]
        });
        assert!(serde_json::from_value::<Output>(per_codec.clone())
            .unwrap()
            .validate()
            .is_ok());
        for (field, bad) in [
            ("receiver", serde_json::json!({"ten_bit": false, "hdr": true})),
            ("receiver", serde_json::json!({"video": [{"codec": "hevc", "max_height": 2160, "ten_bit": false, "hdr": true}]})),
            ("receiver", serde_json::json!({"video": [{"codec": "h264", "max_height": 1080}, {"codec": "avc", "max_height": 2160}]})),
            ("receiver", serde_json::json!({"video": [{"codec": "hevc", "max_height": 1080}, {"codec": "H265", "max_height": 2160}]})),
            ("receiver", serde_json::json!({"video": [{"codec": "h264", "max_width": 1, "max_height": 1080}]})),
            ("receiver", serde_json::json!({"video": [{"codec": "h264", "max_width": 16385, "max_height": 1080}]})),
            ("receiver", serde_json::json!({"video": [{"codec": "h264", "max_height": 1}]})),
            ("receiver", serde_json::json!({"video": [{"codec": "h264", "max_height": 16385}]})),
            ("receiver", serde_json::json!({"video": [{"codec": "h264-bad", "max_height": 1080}]})),
            ("receiver", serde_json::json!({"video": (0..17).map(|i| serde_json::json!({"codec": format!("c{i}"), "max_height": 1080})).collect::<Vec<_>>()})),
            ("protocol", serde_json::json!("progressive")),
        ] {
            let mut value = receiver.clone();
            value[field] = bad;
            assert!(serde_json::from_value::<Output>(value)
                .unwrap()
                .validate()
                .is_err());
        }
        receiver["receiver"] = serde_json::json!({"video": [{"codec": "h264", "max_height": 1080, "unknown": true}]});
        assert!(serde_json::from_value::<Output>(receiver.clone()).is_err());
        receiver["receiver"] = serde_json::json!({"airplay": true});
        assert!(serde_json::from_value::<Output>(receiver).is_err());
        assert!(!serde_json::to_string(&automatic).unwrap().contains("receiver"));
        let mut value = base;
        value["subtitles_off"] = serde_json::json!(true);
        value["subtitle_track"] = serde_json::json!(2);
        assert!(serde_json::from_value::<Output>(value.clone())
            .unwrap()
            .validate()
            .is_err());
        value["conversion"] = serde_json::json!("shell-command");
        assert!(serde_json::from_value::<Output>(value).is_err());
    }
    #[test]
    fn receiver_video_hdr_formats_and_max_level_validation() {
        let base = serde_json::json!({
            "protocol": "hls",
            "video_codecs": ["h264", "hevc"],
            "audio_codecs": ["aac"],
            "max_width": 3840,
            "max_height": 2160,
            "audio_track": null,
            "subtitle_track": null
        });

        // Explicit hdr_formats with ten_bit: true (even when legacy hdr is false) and max_level bounds.
        for receiver in [
            serde_json::json!({
                "video": [
                    {"codec": "h264", "max_width": 1920, "max_height": 1080, "max_level": 42},
                    {"codec": "hevc", "max_width": 3840, "max_height": 2160, "ten_bit": true, "hdr_formats": ["hdr10"], "max_level": 153}
                ]
            }),
            serde_json::json!({
                "video": [
                    {"codec": "hevc", "max_height": 2160, "ten_bit": true, "hdr_formats": ["hdr10", "hlg", "dolby_vision"], "max_level": 10}
                ]
            }),
            serde_json::json!({
                "video": [
                    {"codec": "hevc", "max_height": 2160, "ten_bit": true, "hdr": true, "max_level": 255}
                ]
            }),
            // Backwards compatibility with flat receiver hdr: true.
            serde_json::json!({"ten_bit": true, "hdr": true}),
        ] {
            let mut value = base.clone();
            value["receiver"] = receiver;
            let output: Output = serde_json::from_value(value).unwrap();
            assert!(output.validate().is_ok(), "{output:?}");
        }

        // Empty hdr_formats and None max_level are omitted when serialized.
        let mut legacy = base.clone();
        legacy["receiver"] = serde_json::json!({
            "video": [{"codec": "hevc", "max_height": 2160, "ten_bit": true, "hdr": true}]
        });
        let legacy_output: Output = serde_json::from_value(legacy).unwrap();
        assert!(legacy_output.validate().is_ok());
        let serialized = serde_json::to_string(&legacy_output).unwrap();
        assert!(!serialized.contains("hdr_formats"), "{serialized}");
        assert!(!serialized.contains("max_level"), "{serialized}");

        // Invalid hdr_formats and max_level combinations.
        for bad_receiver in [
            // hdr_formats requires ten_bit: true
            serde_json::json!({"video": [{"codec": "hevc", "max_height": 2160, "ten_bit": false, "hdr_formats": ["hdr10"]}]}),
            serde_json::json!({"video": [{"codec": "hevc", "max_height": 2160, "hdr_formats": ["dolby_vision"]}]}),
            // Unknown or wrong-case format names
            serde_json::json!({"video": [{"codec": "hevc", "max_height": 2160, "ten_bit": true, "hdr_formats": ["hdr10+"]}]}),
            serde_json::json!({"video": [{"codec": "hevc", "max_height": 2160, "ten_bit": true, "hdr_formats": ["HDR10"]}]}),
            serde_json::json!({"video": [{"codec": "hevc", "max_height": 2160, "ten_bit": true, "hdr_formats": ["dv"]}]}),
            serde_json::json!({"video": [{"codec": "hevc", "max_height": 2160, "ten_bit": true, "hdr_formats": [""]}]}),
            // Duplicate formats
            serde_json::json!({"video": [{"codec": "hevc", "max_height": 2160, "ten_bit": true, "hdr_formats": ["hdr10", "hdr10"]}]}),
            serde_json::json!({"video": [{"codec": "hevc", "max_height": 2160, "ten_bit": true, "hdr_formats": ["hlg", "dolby_vision", "hlg"]}]}),
            // Length > 8
            serde_json::json!({"video": [{"codec": "hevc", "max_height": 2160, "ten_bit": true, "hdr_formats": ["hdr10", "hlg", "dolby_vision", "a", "b", "c", "d", "e", "f"]}]}),
            // max_level outside 10..=255
            serde_json::json!({"video": [{"codec": "h264", "max_height": 1080, "max_level": 0}]}),
            serde_json::json!({"video": [{"codec": "h264", "max_height": 1080, "max_level": 9}]}),
            serde_json::json!({"video": [{"codec": "hevc", "max_height": 2160, "max_level": 256}]}),
        ] {
            let mut value = base.clone();
            value["receiver"] = bad_receiver.clone();
            let output: Output = serde_json::from_value(value).unwrap();
            assert_eq!(output.validate(), Err("invalid_output"), "{bad_receiver}");
        }
    }
    #[test]
    fn sensitive_inputs_never_appear_in_debug() {
        let input = Input {
            url: "https://provider.invalid/password/movie".into(),
            headers: BTreeMap::from([("Authorization".into(), "Bearer private".into())]),
            live: false,
            file_index: None,
            archive_index: None,
            expected_file_size: None,
            trackers: Vec::new(),
        };
        assert!(input.validate().is_ok());
        let display = format!("{input:?}");
        assert!(
            !display.contains("provider.invalid")
                && !display.contains("private")
                && !display.contains("password")
        );
    }
    #[test]
    fn rejects_non_network_sources_credentials_and_reserved_transport_headers() {
        for url in [
            "file:///etc/passwd",
            "https://user:password@provider.invalid/movie",
            "https://provider.invalid/video#fragment",
        ] {
            assert!(Input {
                url: url.into(),
                headers: BTreeMap::new(),
                live: false,
                file_index: None,
                archive_index: None,
                expected_file_size: None,
                trackers: Vec::new(),
            }
            .validate()
            .is_err());
        }
        assert!(Input {
            url: "https://provider.invalid/video".into(),
            headers: BTreeMap::from([("Host".into(), "private".into())]),
            live: false,
            file_index: None,
            archive_index: None,
            expected_file_size: None,
            trackers: Vec::new(),
        }
        .validate()
        .is_err());
    }
}
