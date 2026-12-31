//! Managed, capability-addressed HLS sessions. No upstream URL is returned to clients.
//!
//! The engine is identity-free: it accepts a source URL, bounded headers, a
//! position and client capabilities, and owns input processes and connection
//! reservations throughout preparation. Callers own authentication, identity
//! and policy — the audit that motivated this crate confirmed zero database
//! and no account dependencies beyond the three seams below.
#[cfg(feature = "media")]
mod audio_packets;
#[cfg(feature = "media")]
mod captions;
#[cfg(feature = "media")]
mod channel_end;
#[cfg(feature = "media")]
mod compat;
#[cfg(feature = "media")]
mod direct;
#[cfg(feature = "media")]
mod direct_gate;
#[cfg(feature = "media")]
mod fmp4;
#[cfg(feature = "media")]
mod failure;
#[cfg(feature = "media")]
mod hardware;
#[cfg(feature = "media")]
mod hls;
#[cfg(feature = "media")]
mod ingest;
#[cfg(feature = "media")]
mod joinable;
#[cfg(feature = "media")]
mod lease;
#[cfg(feature = "media")]
mod lifecycle;
#[cfg(feature = "media")]
mod manager;
#[cfg(feature = "media")]
mod output_changes;
#[cfg(feature = "media")]
mod prepared;
#[cfg(feature = "media")]
mod probe;
#[cfg(feature = "media")]
mod process;
#[cfg(feature = "media")]
mod progressive;
#[cfg(feature = "media")]
mod sanitize;
#[cfg(feature = "media")]
mod sound_only;
#[cfg(feature = "media")]
mod source_end;
#[cfg(feature = "media")]
mod start;
#[cfg(feature = "media")]
mod startup;
#[cfg(feature = "media")]
mod subtitles;
#[cfg(feature = "media")]
pub mod subtitle_sync;
#[cfg(all(test, unix))]
#[path = "../../test-support/scripts.rs"]
mod scripts;
#[cfg(all(test, unix))]
#[path = "../../test-support/servers.rs"]
mod servers;
#[cfg(test)]
#[path = "../../test-support/port_probes.rs"]
mod port_probes;
#[cfg(test)]
#[cfg(feature = "media")]
mod tests;
#[cfg(feature = "media")]
mod types;
#[cfg(feature = "media")]
mod upstream;

#[cfg(feature = "media")]
pub use manager::{PlaybackManager, SampleLimits};
#[cfg(feature = "media")]
pub use prepared::{OutputPlan, PreparedPlayback};
#[cfg(feature = "media")]
pub use process::contain_media_process;
#[cfg(feature = "media")]
pub use startup::{
    verify_media_options, MediaOptionCheck, MediaOptionFailure, MediaOptionWarning,
};
#[cfg(feature = "media")]
pub use types::{
    Capabilities, Config, MediaTrack, PlaybackResponse, Receiver, ReceiverVideo, SelectedAudio,
    SelectedSubtitle, SubtitleMode, TrackDisposition, TrackSelection,
};

#[cfg(feature = "media")]
use compat::{conservative_frame_rate, normalize_audio_language, HdrKind, Probe, ProbeStream};
#[cfg(test)]
#[cfg(feature = "media")]
use compat::{signs_only_name, H264_COPY_LEVEL};
#[cfg(test)]
#[cfg(feature = "media")]
use direct_gate::direct_file_extension;
#[cfg(feature = "media")]
use direct_gate::direct_format;
#[cfg(feature = "media")]
use hls::{
    dimensions, media_type, playback_ready, stable_hls_target_duration, Throttle,
    HLS_COPIED_VOD_TARGET_DURATION, HLS_DELETE_GRACE_SECONDS, HLS_INITIAL_SEGMENT_SECONDS,
    HLS_SEGMENT_SECONDS, HLS_THROTTLE_TICK, HLS_WINDOW_SECONDS,
};
#[cfg(test)]
#[cfg(feature = "media")]
use hls::{
    cache_safe, hdr_filter, hdr_size, newest_segment, scale_filter, segment_number,
    HLS_THROTTLE_AHEAD_SEGMENTS, HLS_THROTTLE_RESUME_SEGMENTS,
};
#[cfg(test)]
#[cfg(feature = "media")]
use lease::input_args;
#[cfg(feature = "media")]
use lease::{cleanup_orphans, constant_time_eq, header_block, source_input, InputPermits, Reconnect, Session};
#[cfg(test)]
#[cfg(feature = "media")]
use probe::{disguise_signal, probe_failure, ProbeFailure, LIVE_PROBE_CACHE_TTL, PROBE_CACHE_TTL};
#[cfg(feature = "media")]
use probe::{probe_output, ProbeCacheEntry, ProbeChild};
#[cfg(feature = "media")]
use types::{CleanupTasks, ProbeDisposition};

#[cfg(feature = "media")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "media")]
use sha2::{Digest, Sha256};
#[cfg(feature = "media")]
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
    sync::Arc,
    time::{Duration, Instant},
};
#[cfg(feature = "media")]
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::{Mutex, OnceCell, OwnedSemaphorePermit, RwLock, Semaphore},
    time::{sleep, timeout},
};
#[cfg(feature = "media")]
use url::Url;
#[cfg(feature = "media")]
use uuid::Uuid;

#[cfg(feature = "media")]
pub const MSG_PLAYBACK_CAPACITY: &str = "Playback capacity reached";
#[cfg(feature = "media")]
pub const MSG_PAST_THE_END: &str = "Playback position is past the end of this source";
#[cfg(feature = "media")]
pub const MSG_INGEST_CAPACITY: &str = "Live ingest capacity reached";
/// Copied-HLS GOP growth message that controls wire behavior: the control plane
/// maps it to HTTP 406 so clients escalate seamlessly to compatible delivery
/// at the current playback position instead of failing with 502.
#[cfg(feature = "media")]
pub const MSG_COPIED_HLS_GOP_INCOMPATIBLE: &str = "Copied HLS GOP requires compatible delivery";
/// Upstream egress proxy routing header. The provider layer sets it on
/// upstream requests; the engine consumes it locally (converting it to a
/// proxy route) and never forwards it upstream.
#[cfg(feature = "media")]
pub const EGRESS_PROXY_HEADER: &str = "x-playback-egress-proxy";

/// Server-owned proxy that resolves and validates every HTTP/CONNECT destination.
/// Unlike a generic upstream proxy, it can safely follow public cross-origin HLS.
/// Callers must reject this transport field in untrusted input headers.
#[cfg(feature = "media")]
pub const VALIDATED_EGRESS_PROXY_HEADER: &str = "x-playback-validated-egress-proxy";
/// Server-authored instruction to validate an opaque input as nested HLS.
#[cfg(feature = "media")]
pub const NORMALIZE_HLS_HEADER: &str = "x-playback-normalize-hls";

/// Route a client through the configured egress proxy (for example a WARP
/// route) with all other proxying disabled.
#[cfg(feature = "media")]
pub(crate) fn egress_proxy_builder(
    builder: reqwest::ClientBuilder,
    proxy: Option<&str>,
) -> Result<reqwest::ClientBuilder, String> {
    match proxy {
        Some(url) => Ok(builder
            .no_proxy()
            .proxy(reqwest::Proxy::all(url).map_err(|_| "Invalid WARP route")?)),
        None => Ok(builder.no_proxy()),
    }
}

/// Only HTTP(S) URLs without userinfo or fragments are accepted as inputs.
#[cfg(feature = "media")]
pub(crate) fn validate_url(raw: &str) -> Result<Url, String> {
    let u = Url::parse(raw).map_err(|_| "Invalid HTTP URL".to_string())?;
    if !matches!(u.scheme(), "http" | "https")
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.fragment().is_some()
    {
        return Err("Only HTTP(S) URLs without userinfo or fragments are supported".into());
    }
    Ok(u)
}

/// Display text for a source with its URL and credential-bearing header
/// values redacted; never log the raw values this protects.
#[cfg(feature = "media")]
pub fn source_display_text(
    text: &str,
    limit: usize,
    url: &str,
    headers: &HashMap<String, String>,
) -> String {
    let mut text = text.replace(url, "[link omitted]");
    // Ordinary negotiation/client-identification values are display text too:
    // e.g. Accept-Language: en must not erase en/eng or letters inside French.
    // Origin/Referer links are handled by the URL redaction below.
    for (_, value) in headers.iter().filter(|(key, value)| {
        (key.eq_ignore_ascii_case("authorization") || key.eq_ignore_ascii_case("x-csrf-token"))
            && !value.is_empty()
    }) {
        text = text.replace(value, "[private value omitted]");
        if let Some((scheme, credential)) = value.split_once(' ') {
            if (scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("basic"))
                && !credential.is_empty()
            {
                text = text.replace(credential, "[private value omitted]");
            }
        }
    }
    let text = text
        .lines()
        .map(|line| {
            line.split_whitespace()
                .map(|word| {
                    if word.contains("://") || word.to_ascii_lowercase().contains("magnet:") {
                        "[link omitted]".to_owned()
                    } else {
                        word.chars().filter(|c| !c.is_control()).collect::<String>()
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim();
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

pub mod input;
pub use input::{TorrentConfig, TorrentFile};

#[cfg(feature = "archive")]
pub mod archive_cache;
#[cfg(feature = "range")]
mod cache_lock;
#[cfg(all(feature = "range", not(feature = "torrent")))]
mod range_tasks;
#[cfg(feature = "archive")]
pub mod rar;
#[cfg(feature = "torrent")]
pub mod torrent;
#[cfg(feature = "range")]
mod torrent_stream;
#[cfg(feature = "torrent")]
pub use torrent::{
    AcquisitionStatus, Settlement, TorrentAcquisition, TorrentCacheReservation, TorrentHandle,
    TorrentManager, TorrentReadSettler, TorrentStatus,
};

#[cfg(feature = "range")]
pub use torrent_stream::{LoopbackStream, TorrentRangeSource};
