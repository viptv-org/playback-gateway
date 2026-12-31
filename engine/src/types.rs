use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    /// Dedicated media directory: never share with another running server/manager.
    pub root: PathBuf,
    pub max_sessions: usize,
    pub ttl: Duration,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Capabilities {
    pub browser: Option<BrowserCapabilities>,
    pub max_width: u32,
    pub max_height: u32,
    pub h264: bool,
    pub hevc: bool,
    pub aac: bool,
    pub stereo_aac: bool,
    /// Opt-in only: old clients retain managed HLS.
    pub direct_play: bool,
    /// Omitted by legacy clients; runtime probes may disable either transport.
    pub direct_mp4: Option<bool>,
    pub direct_hls: Option<bool>,
    /// A WebCodecs client reads original containers itself. When set, the
    /// original file may be served as a byte-range resource for any container
    /// this client can demux, with the codecs it declares below.
    pub direct_files: Option<bool>,
    pub direct_video_codecs: Option<Vec<String>>,
    pub direct_audio_codecs: Option<Vec<String>>,
    pub hevc_sdr: bool,
    pub receiver: Option<Receiver>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Receiver {
    pub ten_bit: bool,
    pub hdr: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub video: Vec<ReceiverVideo>,
    /// Emit demuxed audio + video fMP4 HLS renditions (`#EXT-X-MEDIA:TYPE=AUDIO`).
    /// Required by receivers (such as Roku) that cannot decode muxed audio inside fMP4 segments.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub demuxed_audio: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hls_ts_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eac3_channels: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct VideoLimit {
    pub(super) max_width: u32,
    pub(super) max_height: u32,
    pub(super) max_level: Option<u32>,
    pub(super) ten_bit: bool,
    pub(super) hdr10: bool,
    pub(super) hlg: bool,
    pub(super) dolby_vision: bool,
}

fn canonical_video_codec(codec: &str) -> String {
    match codec.trim().to_ascii_lowercase().as_str() {
        "avc" | "h264" => "h264".into(),
        "h265" | "hevc" => "hevc".into(),
        other => other.into(),
    }
}

impl ReceiverVideo {
    pub(super) fn effective_width(&self) -> u32 {
        self.max_width
            .unwrap_or_else(|| self.max_height.div_ceil(9).saturating_mul(16).min(16384))
    }
}

impl Receiver {
    pub(super) fn video_limit(
        &self,
        codec: &str,
        fallback_width: u32,
        fallback_height: u32,
    ) -> Option<VideoLimit> {
        if self.video.is_empty() {
            let legacy_hdr = self.hdr && self.ten_bit;
            return Some(VideoLimit {
                max_width: fallback_width / 2 * 2,
                max_height: fallback_height / 2 * 2,
                max_level: None,
                ten_bit: self.ten_bit,
                hdr10: legacy_hdr,
                hlg: legacy_hdr,
                dolby_vision: false,
            });
        }
        let target = canonical_video_codec(codec);
        let entry = self
            .video
            .iter()
            .find(|entry| canonical_video_codec(&entry.codec) == target)?;
        let max_width = entry.effective_width() / 2 * 2;
        let max_height = entry.max_height / 2 * 2;
        let (hdr10, hlg, dolby_vision) = if !entry.ten_bit {
            (false, false, false)
        } else if !entry.hdr_formats.is_empty() {
            let has = |name: &str| entry.hdr_formats.iter().any(|format| format == name);
            (has("hdr10"), has("hlg"), has("dolby_vision"))
        } else if entry.hdr {
            (true, true, false)
        } else {
            (false, false, false)
        };
        (max_width >= 2 && max_height >= 2).then_some(VideoLimit {
            max_width,
            max_height,
            max_level: entry.max_level,
            ten_bit: entry.ten_bit,
            hdr10,
            hlg,
            dolby_vision,
        })
    }

    pub(super) fn h264_encode_bounds(&self, fallback_width: u32, fallback_height: u32) -> (u32, u32) {
        let (width, height) = self
            .video_limit("h264", fallback_width, fallback_height)
            .map(|limit| (limit.max_width, limit.max_height))
            .unwrap_or((fallback_width / 2 * 2, fallback_height / 2 * 2));
        (width.min(1920), height.min(1080))
    }
}
impl Capabilities {
    pub fn h264_encode_bounds(&self) -> Option<(u32, u32)> {
        const H264_ENCODE_LEVEL: u32 = 40;
        if !self.h264 {
            return None;
        }
        let (width, height) = dimensions(self).ok()?;
        if let Some(receiver) = &self.receiver {
            let limit = receiver.video_limit("h264", width, height)?;
            if limit.max_level.is_some_and(|level| level < H264_ENCODE_LEVEL) {
                return None;
            }
            return Some(receiver.h264_encode_bounds(width, height));
        }
        Some((width.min(1920), height.min(1080)))
    }

    pub(super) fn receiver_hls_ts(&self) -> bool {
        self.receiver.as_ref().is_some_and(|receiver| receiver.hls_ts_only)
    }

    pub(super) fn requires_verified_receiver_video(&self) -> bool {
        self.receiver.is_some() && (self.stereo_aac || self.receiver_hls_ts())
    }
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            browser: None,
            max_width: 1280,
            max_height: 720,
            h264: true,
            hevc: false,
            aac: true,
            stereo_aac: false,
            direct_play: false,
            direct_mp4: None,
            direct_hls: None,
            direct_files: None,
            direct_video_codecs: None,
            direct_audio_codecs: None,
            hevc_sdr: false,
            receiver: None,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrowserCapabilities {
    pub version: u8,
    pub inspect_original: bool,
    pub local_remux: bool,
    pub fmp4: bool,
    pub engines: Vec<EngineEvidence>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineEvidence {
    pub engine: String,
    pub codec: String,
    pub evidence: String,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub max_frame_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub hdr: Option<bool>,
    pub profile: Option<String>,
    pub max_level: Option<u32>,
    pub containers: Option<Vec<String>>,
    pub max_channels: Option<u8>,
    pub sample_rates: Option<Vec<u32>>,
}
impl BrowserCapabilities {
    pub(super) fn valid(&self) -> bool {
        self.version == 1
            && self.engines.len() <= 32
            && self.engines.iter().all(|entry| {
                matches!(entry.engine.as_str(), "native" | "mse" | "webcodecs")
                    && matches!(
                        entry.evidence.as_str(),
                        "unknown" | "advertised" | "decoded"
                    )
                    && entry.codec.len() <= 64
                    && entry.codec.is_ascii()
                    && entry.max_width.is_none_or(|v| v <= 8192)
                    && entry.max_height.is_none_or(|v| v <= 8192)
                    && entry.max_frame_rate.is_none_or(|v| v <= 240)
                    && entry
                        .profile
                        .as_ref()
                        .is_none_or(|v| v.len() <= 64 && v.is_ascii())
                    && entry.max_level.is_none_or(|v| v <= 255)
                    && entry.containers.as_ref().is_none_or(|v| {
                        v.len() <= 16 && v.iter().all(|s| s.len() <= 32 && s.is_ascii())
                    })
                    && entry.max_channels.is_none_or(|v| v <= 32)
                    && entry
                        .sample_rates
                        .as_ref()
                        .is_none_or(|v| v.len() <= 8 && v.iter().all(|rate| *rate <= 384000))
            })
    }
}
/// Explicit track indices address absolute ffprobe INPUT streams.
/// The separate provider requirement is an audio ordinal, never an output ID.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrackSelection {
    /// Scoped browser failure; absent retains legacy forced-conversion behavior.
    pub conversion_reason: Option<String>,
    pub audio_track_index: Option<u32>,
    /// Provider-required zero-based ordinal among input audio streams.
    /// An explicit absolute audio_track_index takes precedence.
    pub required_audio_index: Option<u32>,
    pub audio_language: Option<String>,
    pub subtitle_track_index: Option<u32>,
    pub preferred_audio_language: Option<String>,
    pub preferred_subtitle_language: Option<String>,
    pub subtitle_mode: Option<SubtitleMode>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleMode {
    #[default]
    Always,
    Foreign,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct TrackDisposition {
    pub default: bool,
    pub commentary: bool,
    pub hearing_impaired: bool,
    pub visual_impaired: bool,
    pub forced: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct ProbeDisposition {
    pub(super) default: u8,
    pub(super) comment: u8,
    pub(super) hearing_impaired: u8,
    pub(super) visual_impaired: u8,
    pub(super) forced: u8,
    /// Embedded cover art: ffprobe lists it as a video stream, but it is a
    /// still picture, never the programme's video track.
    pub(super) attached_pic: u8,
}
impl ProbeDisposition {
    pub(super) fn public(&self) -> TrackDisposition {
        TrackDisposition {
            default: self.default == 1,
            commentary: self.comment == 1,
            hearing_impaired: self.hearing_impaired == 1,
            visual_impaired: self.visual_impaired == 1,
            forced: self.forced == 1,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MediaTrack {
    pub input_index: u32,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub language_status: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u32>,
    /// None means these disposition flags were not provided by the probe.
    pub disposition: Option<TrackDisposition>,
    pub selected: bool,
    pub supported: bool,
    pub selectable: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SelectedAudio {
    pub input_index: u32,
    /// Compatibility alias for output_audio_ordinal; not a player-native track ID.
    pub output_index: u32,
    /// Ordinal within output AUDIO tracks; native IDs come from the player itself.
    pub output_audio_ordinal: u32,
    pub output_stream_index: u32,
    pub language: Option<String>,
    pub language_status: String,
    pub title: String,
    /// None means these disposition flags were not provided by the probe.
    pub disposition: Option<TrackDisposition>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SelectedSubtitle {
    pub input_index: u32,
    /// Subtitle ordinal, never a native player track ID.
    pub output_index: u32,
    /// Stream index within the separate WebVTT rendition, not the AV segment.
    pub output_stream_index: u32,
    pub language: Option<String>,
    pub language_status: String,
    pub title: String,
    /// None means these disposition flags were not provided by the probe.
    pub disposition: Option<TrackDisposition>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaybackResponse {
    pub id: String,
    pub url: String,
    pub format: String,
    pub mode: String,
    /// Whether the source video packets are copied or encoded.
    pub video_mode: String,
    /// Whether selected source audio is copied, encoded, or absent.
    pub audio_mode: String,
    pub position: f64,
    /// True only for explicitly indexed/discovered live sources.
    pub live: bool,
    /// Full source duration in seconds; zero means unknown or live.
    pub duration: f64,
    pub audio_tracks: Vec<MediaTrack>,
    pub subtitle_tracks: Vec<MediaTrack>,
    pub selected_audio: Option<SelectedAudio>,
    pub subtitles_supported: bool,
    pub selected_subtitle: Option<SelectedSubtitle>,
}

pub(super) type CleanupTasks = Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>;
