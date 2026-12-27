//! Original-media transport. Only server-discovered resources enter the map;
//! viewers supply opaque resource keys, never upstream URLs.
use super::*;
use axum::{
    body::{Body, Bytes},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
};
use futures::StreamExt;
use playlist::{bounded, content_range, range_bounds, rewrite};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Semaphore;
use url::Url;

mod headers;
pub(super) mod playlist;
#[cfg(test)]
mod real_tests;
mod sniff;
#[cfg(test)]
mod tests;
mod transport;

const CHUNK: u64 = 1024 * 1024;
// A failed or stalled chunk read is retried before the body fails. Measured
// providers answer sustained range fetching with intermittent 502s and
// throttling pages, so the backoff doubles per attempt to wait the patch out
// instead of failing every in-flight body.
const CHUNK_ATTEMPTS: usize = 6;
const CHUNK_BACKOFF: Duration = Duration::from_millis(400);
const CHUNK_BACKOFF_MAX: Duration = Duration::from_millis(3200);
// Chunks fetched beyond the one being sent: upstream latency overlaps client
// consumption, and the bound caps buffered bytes per response.
const CHUNK_LOOKAHEAD: usize = 2;
const RESOURCE_LIMIT: usize = 4096;
const PLAYLIST_BODY_LIMIT: usize = 1024 * 1024;
const CACHE_LIMIT: usize = 8 * 1024 * 1024;
// Players poll live playlists near every second; a matching TTL absorbs the
// cadence without freezing the live window.
const PLAYLIST_TTL: Duration = Duration::from_secs(1);
const PLAYLIST_CACHE_LIMIT: usize = 4 * 1024 * 1024;

pub(super) struct Direct {
    client: reqwest::Client,
    headers: HeaderMap,
    root: Url,
    resources: Mutex<HashMap<String, Url>>,
    // Six upstream reservations so playlist polls, segment bodies, and file
    // chunk lookahead overlap instead of serializing; a stalled viewer pins
    // at most its chunk lookahead, never a permit.
    fetch: Arc<Semaphore>,
    proxy: Option<String>,
    validated_proxy: bool,
    normalize_hls: bool,
    destinations: Mutex<HashMap<String, reqwest::Client>>,
    cache: Mutex<HashMap<String, (Instant, Bytes)>>,
    playlists: Mutex<HashMap<String, (Instant, Bytes)>>,
    pub closed: AtomicBool,
    pub failed: AtomicBool,
    pub waiting_consumers: std::sync::atomic::AtomicUsize,
    live: Option<LiveRelay>,
    progress: Mutex<Option<String>>,
    size: Option<u64>,
    pub(super) format: String,
    validator: Option<String>,
    // A gateway-internal reader (the ingest sanitizer) may have no admission
    // of its own; its FFmpeg child holds the caller's reservations instead.
    permits: Option<Arc<InputPermits>>,
}

/// The playlists of a channel that is passed through to its viewers.
#[derive(Default)]
struct LiveRelay {
    advancing: AtomicBool,
    closed: std::sync::Mutex<Option<Instant>>,
}
impl LiveRelay {
    fn closed(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.closed
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
    /// A channel that closes its playlist while it plays keeps it open for the
    /// viewer. One that was closed from the start is a recording.
    fn follow(&self, playlist: String) -> String {
        if !playlist.contains("#EXTINF:") {
            return playlist;
        }
        if !playlist.contains("#EXT-X-ENDLIST") {
            self.advancing.store(true, Ordering::Release);
            *self.closed() = None;
            return playlist;
        }
        if !self.advancing.load(Ordering::Acquire) {
            return playlist;
        }
        self.closed().get_or_insert_with(Instant::now);
        hls::without_end(playlist)
    }
}

/// Response extension: the disguise prefix length removed from a whole
/// (un-ranged) HLS media body. The ingest sanitizer maps a later reconnect
/// range in cleaned coordinates back to origin coordinates with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StrippedPrefix(pub(super) u64);

impl Direct {
    pub(super) fn inspection_source(&self) -> (String, String, Option<Arc<InputPermits>>) {
        let mut headers = self
            .headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|v| (name.as_str().to_owned(), v.to_owned()))
            })
            .collect::<HashMap<_, _>>();
        if let Some(proxy) = &self.proxy {
            headers.insert(
                if self.validated_proxy {
                    crate::VALIDATED_EGRESS_PROXY_HEADER
                } else {
                    crate::EGRESS_PROXY_HEADER
                }
                .into(),
                proxy.clone(),
            );
        }
        if self.normalize_hls {
            headers.insert(crate::NORMALIZE_HLS_HEADER.into(), "1".into());
        }
        (
            self.root.as_str().to_owned(),
            header_block(&headers).unwrap_or_default(),
            self.permits.clone(),
        )
    }
    /// The channel has ended and its viewers had the time to play what was left.
    pub(super) fn over(&self) -> bool {
        self.live
            .as_ref()
            .and_then(|live| *live.closed())
            .is_some_and(|closed| closed.elapsed() >= hls::LIVE_STALL_LIMIT)
    }
    pub(super) async fn root_playlist(&self) -> Result<Bytes, String> {
        self.playlist(self.root.clone()).await
    }
    #[cfg(test)]
    pub async fn prepare(
        url: Url,
        headers: &HashMap<String, String>,
        format: &str,
        permits: Arc<InputPermits>,
    ) -> Result<Arc<Self>, String> {
        Self::prepare_with(url, headers, format, Some(permits), false).await
    }
    pub(super) fn new(
        url: Url,
        headers: &HashMap<String, String>,
        format: &str,
        permits: Option<Arc<InputPermits>>,
        live: bool,
    ) -> Result<Self, String> {
        let mut public = HeaderMap::new();
        for (name, value) in headers {
            if name.eq_ignore_ascii_case(crate::EGRESS_PROXY_HEADER)
                || name.eq_ignore_ascii_case(crate::VALIDATED_EGRESS_PROXY_HEADER)
                || name.eq_ignore_ascii_case(crate::NORMALIZE_HLS_HEADER)
            {
                continue;
            }
            if [
                "host",
                "connection",
                "content-length",
                "transfer-encoding",
                "range",
                "accept-encoding",
            ]
            .contains(&name.to_ascii_lowercase().as_str())
            {
                continue;
            }
            public.insert(
                header::HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| "Invalid media header")?,
                value.parse().map_err(|_| "Invalid media header")?,
            );
        }
        let client = crate::egress_proxy_builder(
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .read_timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none()),
            headers
                .get(crate::VALIDATED_EGRESS_PROXY_HEADER)
                .or_else(|| headers.get(crate::EGRESS_PROXY_HEADER))
                .map(String::as_str),
        )?
        .build()
        .map_err(|_| "Media transport unavailable")?;
        Ok(Self {
            client,
            headers: public,
            root: url,
            resources: Mutex::new(HashMap::new()),
            fetch: Arc::new(Semaphore::new(6)),
            proxy: headers
                .get(crate::VALIDATED_EGRESS_PROXY_HEADER)
                .or_else(|| headers.get(crate::EGRESS_PROXY_HEADER))
                .cloned(),
            validated_proxy: headers.contains_key(crate::VALIDATED_EGRESS_PROXY_HEADER),
            normalize_hls: headers
                .get(crate::NORMALIZE_HLS_HEADER)
                .is_some_and(|v| v == "1"),
            destinations: Mutex::new(HashMap::new()),
            cache: Mutex::new(HashMap::new()),
            playlists: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            waiting_consumers: std::sync::atomic::AtomicUsize::new(0),
            live: live.then(LiveRelay::default),
            progress: Mutex::new(None),
            size: None,
            format: format.to_owned(),
            validator: None,
            permits,
        })
    }
    pub(super) async fn prepare_with(
        url: Url,
        headers: &HashMap<String, String>,
        format: &str,
        permits: Option<Arc<InputPermits>>,
        live: bool,
    ) -> Result<Arc<Self>, String> {
        let mut direct = Self::new(url, headers, format, permits, live)?;
        // Original files of any container need the same byte-range discovery as
        // MP4; only HLS uses playlist rewriting and per-segment routing.
        if format == "auto" {
            let response = direct
                .request(direct.root.clone(), Some("bytes=0-1023"))
                .await?;
            let range = content_range(response.headers());
            let mime = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            direct.validator = response
                .headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.starts_with("W/"))
                .map(str::to_owned);
            let status = response.status();
            let mut body = response.bytes_stream();
            let mut prefix = Vec::new();
            while prefix.len() < 16 {
                match body.next().await {
                    Some(Ok(bytes)) => {
                        prefix.extend_from_slice(&bytes[..bytes.len().min(1024 - prefix.len())])
                    }
                    Some(Err(_)) => return Err("Media origin unavailable".into()),
                    None => break,
                }
            }
            let hls = prefix.starts_with(b"#EXTM3U")
                || mime.contains("mpegurl")
                || mime.contains("mpegURL");
            if mime.contains("text/html") {
                return Err("Media origin unavailable".into());
            }
            direct.format = if hls { "hls" } else { "bin" }.into();
            if !hls && status == StatusCode::PARTIAL_CONTENT {
                let (start, _, size) = range.ok_or("Invalid source range")?;
                if start != 0 || size == 0 {
                    return Err("Invalid source range".into());
                }
                direct.size = Some(size);
            }
        } else if format != "hls" {
            let response = direct
                .request(direct.root.clone(), Some("bytes=0-0"))
                .await?;
            let (start, end, total) =
                content_range(response.headers()).ok_or("Source does not support byte ranges")?;
            if response.status() != StatusCode::PARTIAL_CONTENT
                || start != 0
                || end != 0
                || total == 0
            {
                return Err("Source does not support byte ranges".into());
            }
            direct.size = Some(total);
            direct.validator = response
                .headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.starts_with("W/"))
                .map(str::to_owned);
            let bytes = bounded(response, 1).await?;
            if bytes.len() != 1 {
                return Err("Invalid source range".into());
            }
        }
        let direct = Arc::new(direct);
        if direct.format == "hls" {
            direct.playlist(direct.root.clone()).await?;
        }
        Ok(direct)
    }
}

impl Direct {
    pub(super) async fn muxed_fmp4_hls(&self) -> bool {
        let root = self.root.as_str().to_owned();
        let root_text = self
            .playlists
            .lock()
            .await
            .get(&root)
            .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned());
        let Some(root_text) = root_text else {
            return false;
        };
        let declares_audio = |text: &str| {
            text.lines()
                .any(|line| line.starts_with("#EXT-X-MEDIA:") && line.contains("TYPE=AUDIO"))
        };
        if root_text
            .lines()
            .any(|line| line.starts_with("#EXT-X-MAP:"))
        {
            return !declares_audio(&root_text);
        }
        if declares_audio(&root_text) {
            return false;
        }
        let Some(key) = root_text
            .lines()
            .skip_while(|line| !line.starts_with("#EXT-X-STREAM-INF:"))
            .skip(1)
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'))
        else {
            return false;
        };
        let Some(url) = self.resources.lock().await.get(key).cloned() else {
            return false;
        };
        let Ok(bytes) = self.playlist(url).await else {
            return false;
        };
        let variant = String::from_utf8_lossy(&bytes);
        variant
            .lines()
            .any(|line| line.starts_with("#EXT-X-MAP:"))
            && !declares_audio(&variant)
    }

    pub async fn serve(
        self: Arc<Self>,
        file: &str,
        method: Method,
        headers: HeaderMap,
    ) -> Result<Response, String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("Media expired".into());
        }
        if let Some(size) = self.size {
            if !file.starts_with("source.") {
                return Err("Media not found".into());
            }
            let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
            let range = if headers
                .get(header::IF_RANGE)
                .is_some_and(|v| Some(v.to_str().unwrap_or("")) != self.validator.as_deref())
            {
                None
            } else {
                range
            };
            let Some((start, end)) = range_bounds(range, size) else {
                return Ok(Response::builder()
                    .status(416)
                    .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                    .body(Body::empty())
                    .map_err(|_| "Invalid media response")?);
            };
            // The validated original file is immutable; ranges may cache.
            let mut builder = Response::builder()
                .status(if range.is_some() { 206 } else { 200 })
                .header(
                    header::CONTENT_TYPE,
                    media_type(file)
                        .or_else(|| media_type(&format!("source.{}", self.format)))
                        .unwrap_or("application/octet-stream"),
                )
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, (end - start + 1).to_string())
                .header(header::CACHE_CONTROL, "public, max-age=3600");
            if range.is_some() {
                builder =
                    builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
            }
            if let Some(value) = &self.validator {
                builder = builder.header(header::ETAG, value);
            }
            if method == Method::HEAD {
                return builder
                    .body(Body::empty())
                    .map_err(|_| "Invalid media response".into());
            }
            let (send, mut receive) =
                tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(CHUNK_LOOKAHEAD);
            let streaming = self.clone();
            tokio::spawn(async move {
                let _permits = streaming.permits.clone();
                let mut offset = start;
                let mut in_flight: VecDeque<tokio::task::JoinHandle<Result<Bytes, String>>> =
                    VecDeque::new();
                while offset <= end || !in_flight.is_empty() {
                    // Keep the pipeline ahead of the client; teardown or the
                    // end of the range stops new fetches.
                    while offset <= end
                        && in_flight.len() < CHUNK_LOOKAHEAD
                        && !streaming.closed.load(Ordering::Acquire)
                    {
                        let last = end.min(offset.saturating_add(CHUNK - 1));
                        let direct = streaming.clone();
                        in_flight.push_back(tokio::spawn(async move {
                            direct.retrying_range(offset, last).await
                        }));
                        offset = last + 1;
                    }
                    if streaming.closed.load(Ordering::Acquire) {
                        for task in in_flight.drain(..) {
                            task.abort();
                            if let Ok(Ok(bytes)) = task.await {
                                let _ = timeout(Duration::from_secs(1), send.send(Ok(bytes))).await;
                            }
                        }
                        break;
                    }
                    let Some(task) = in_flight.pop_front() else {
                        break;
                    };
                    match task.await {
                        Ok(Ok(bytes)) => {
                            // Backpressure without a permit: a paused viewer
                            // parks the producer holding nothing upstream.
                            if send.send(Ok(bytes)).await.is_err() {
                                break;
                            }
                        }
                        // Retries were exhausted inside retrying_range, or a
                        // fetch task aborted; a teardown racing the failure
                        // ends the body cleanly instead.
                        _ => {
                            if !streaming.closed.load(Ordering::Acquire) {
                                let _ = send
                                    .send(Err(std::io::Error::other("Media range failed")))
                                    .await;
                            }
                            break;
                        }
                    }
                }
                for task in in_flight.drain(..) {
                    task.abort();
                }
            });
            let stream = async_stream::stream! {
                while let Some(chunk) = receive.recv().await {
                    yield chunk;
                }
            };
            return builder
                .body(Body::from_stream(stream))
                .map_err(|_| "Invalid media response".into());
        }
        if self.format != "hls" {
            if file != "source.bin" {
                return Err("Media not found".into());
            }
            let mut builder = Response::builder()
                .status(200)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::CACHE_CONTROL, "no-store");
            // A HEAD probe must not open (and pin) an upstream live read.
            if method == Method::HEAD {
                return builder
                    .body(Body::empty())
                    .map_err(|_| "Invalid media response".into());
            }
            let response = self.request(self.root.clone(), None).await?;
            if let Some(length) = response.content_length() {
                builder = builder.header(header::CONTENT_LENGTH, length);
            }
            let stream = async_stream::try_stream! {
                let _permits = self.permits.clone();
                let mut chunks = response.bytes_stream();
                let started = Instant::now();
                let mut received = 0usize;
                while let Some(chunk) = chunks.next().await {
                    if self.closed.load(Ordering::Acquire) { Err(std::io::Error::other("Media access revoked"))?; }
                    let chunk = chunk.map_err(|_| {
                        self.failed.store(true, Ordering::Release);
                        std::io::Error::other("Media delivery failed")
                    })?;
                    received = received.saturating_add(chunk.len());
                    *self.progress.lock().await = Some(format!("{started:?}:{received}"));
                    self.waiting_consumers.fetch_add(1, Ordering::AcqRel);
                    struct Waiting(Arc<Direct>);
                    impl Drop for Waiting {
                        fn drop(&mut self) { self.0.waiting_consumers.fetch_sub(1, Ordering::AcqRel); }
                    }
                    let waiting = Waiting(self.clone());
                    yield chunk;
                    drop(waiting);
                }
                self.failed.store(true, Ordering::Release);
                if self.live.is_some() { Err(std::io::Error::other("Media source ended"))?; }
            };
            return builder
                .body(Body::from_stream(futures::StreamExt::map(
                    stream,
                    |item: Result<Bytes, std::io::Error>| item,
                )))
                .map_err(|_| "Invalid media response".into());
        }
        let url = if file == "index.m3u8" {
            self.root.clone()
        } else {
            self.resources
                .lock()
                .await
                .get(file)
                .cloned()
                .ok_or("Media not found")?
        };
        if file.ends_with(".m3u8") {
            let bytes = self
                .playlist(url)
                .await
                .inspect_err(|_| self.failed.store(true, Ordering::Release))?;
            // An ended playlist is immutable; live playlists must revalidate.
            let policy = if std::str::from_utf8(&bytes).is_ok_and(|t| t.contains("#EXT-X-ENDLIST"))
            {
                "public, max-age=3600"
            } else {
                "no-store"
            };
            return Ok(Response::builder()
                .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                .header(header::CACHE_CONTROL, policy)
                .body(if method == Method::HEAD {
                    Body::empty()
                } else {
                    Body::from(bytes)
                })
                .map_err(|_| "Invalid media response")?);
        }
        // Cached segments are shared between viewers without sharing their
        // capability URLs, and answer before any upstream admission.
        let range = headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .filter(|v| v.len() < 128 && v.starts_with("bytes=") && !v.contains(','));
        let key = format!("{}:{}", url, range.unwrap_or(""));
        // Keys and captions are opaque; every other resource is media that an
        // IPTV origin may disguise (see below).
        let media = !file.ends_with(".key") && !file.ends_with(".vtt");
        // Ranges carry upstream status and lengths; do not use a status-less cache.
        if range.is_none() {
            if let Some((at, bytes)) = self.cache.lock().await.get(&key) {
                if at.elapsed() < Duration::from_secs(15) {
                    // Cached media bytes are already cleaned; their type is their content's.
                    let kind = media.then(|| sniff::sniff(bytes, true).kind).flatten();
                    return Ok(Response::builder()
                        .header(
                            header::CONTENT_TYPE,
                            kind.map_or(
                                "application/octet-stream",
                                sniff::SegmentKind::content_type,
                            ),
                        )
                        .header(header::CACHE_CONTROL, "public, max-age=3600")
                        .body(if method == Method::HEAD {
                            Body::empty()
                        } else {
                            Body::from(bytes.clone())
                        })
                        .map_err(|_| "Invalid media response")?);
                }
            }
        }
        let permit = self
            .fetch
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "Media expired".to_owned())?;
        let response = self
            .request(url, range)
            .await
            .inspect_err(|_| self.failed.store(true, Ordering::Release))?;
        if range.is_some() && response.status() != StatusCode::PARTIAL_CONTENT {
            return Err("Invalid HLS resource range".into());
        }
        // Segments, keys, and init sections are immutable upstream and the
        // opaque key never changes identity; clients may cache by it.
        let mut builder = Response::builder()
            .status(response.status())
            .header(header::CACHE_CONTROL, "public, max-age=3600");
        // IPTV origins disguise whole segments as images, stylesheets or
        // fonts: a lying Content-Type and often a real image header or CSS
        // text before the media. A media resource (not a key or caption) read
        // from its first byte is classified by its first bytes instead, the
        // junk prefix is dropped and the real type is served. Ranges are in
        // origin coordinates (EXT-X-BYTERANGE offsets are passed through), so
        // only a range starting at byte 0 can contain the junk; it is answered
        // as the clean sub-range `offset-end` of the origin resource. A later
        // range starts past the junk and is passed through unchanged.
        let upstream_range = content_range(response.headers());
        let sniffable = media
            && match range {
                None => true,
                Some(_) => upstream_range.is_some_and(|(start, _, _)| start == 0),
            };
        let upstream_type = response.headers().get(header::CONTENT_TYPE).cloned();
        if let Some(value) = response.headers().get(header::ACCEPT_RANGES) {
            builder = builder.header(header::ACCEPT_RANGES, value);
        }
        let upstream_length = response.content_length();
        if method == Method::HEAD {
            if let Some(value) =
                upstream_type.filter(|value| !sniffable || !sniff::disguise_type(value))
            {
                builder = builder.header(header::CONTENT_TYPE, value);
            }
            // The prefix is unknown without reading the body.
            if !sniffable {
                if let Some(value) = response.headers().get(header::CONTENT_RANGE) {
                    builder = builder.header(header::CONTENT_RANGE, value);
                }
                if let Some(length) = upstream_length {
                    builder = builder.header(header::CONTENT_LENGTH, length);
                }
            }
            return builder
                .body(Body::empty())
                .map_err(|_| "Invalid media response".into());
        }
        let response_range = response.headers().get(header::CONTENT_RANGE).cloned();
        let mut chunks = response.bytes_stream();
        let mut head = Bytes::new();
        let mut offset = 0;
        let mut kind = None;
        if sniffable {
            let mut buffer = Vec::new();
            let mut ended = false;
            while buffer.len() < sniff::SNIFF_LIMIT {
                match chunks.next().await {
                    Some(Ok(chunk)) => buffer.extend_from_slice(&chunk),
                    Some(Err(_)) => {
                        self.failed.store(true, Ordering::Release);
                        return Err("Media body failed".into());
                    }
                    None => {
                        ended = true;
                        break;
                    }
                }
            }
            let found = sniff::sniff(&buffer, ended);
            if found.offset > 0 {
                tracing::debug!(
                    stripped = found.offset,
                    "Removed a disguise prefix from an HLS resource"
                );
            }
            (offset, kind) = (found.offset, found.kind);
            head = Bytes::from(buffer).slice(offset..);
        }
        let content_type = match kind {
            Some(kind) => Some(HeaderValue::from_static(kind.content_type())),
            None => upstream_type.filter(|value| !sniffable || !sniff::disguise_type(value)),
        };
        if let Some(value) = content_type {
            builder = builder.header(header::CONTENT_TYPE, value);
        }
        if let Some(length) = upstream_length {
            builder = builder.header(header::CONTENT_LENGTH, length.saturating_sub(offset as u64));
        }
        match upstream_range.filter(|_| sniffable) {
            Some((start, end, total)) => {
                let start = start + offset as u64;
                builder = builder.header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{total}"),
                );
            }
            None => {
                if let Some(value) = response_range {
                    builder = builder.header(header::CONTENT_RANGE, value);
                }
            }
        }
        let cacheable = range.is_none();
        let stripped = (cacheable && offset > 0).then_some(StrippedPrefix(offset as u64));
        // Sixteen chunks of slack absorb player jitter without pinning a permit.
        let (send, mut receive) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
        tokio::spawn(async move {
            let _permit = permit;
            let _permits = self.permits.clone();
            let result = async {
                let mut saved = Vec::new();
                let mut cacheable = cacheable;
                let first = (!head.is_empty()).then_some(Ok(head));
                let mut chunks = futures::stream::iter(first).chain(chunks);
                while let Some(chunk) = chunks.next().await {
                    if self.closed.load(Ordering::Acquire) {
                        return Err(std::io::Error::other("Media expired"));
                    }
                    let chunk = chunk.map_err(|_| {
                        self.failed.store(true, Ordering::Release);
                        std::io::Error::other("Media body failed")
                    })?;
                    if cacheable && saved.len() + chunk.len() <= CACHE_LIMIT {
                        saved.extend_from_slice(&chunk);
                    } else if cacheable {
                        cacheable = false;
                        saved.clear();
                        saved.shrink_to_fit();
                    }
                    // A stalled viewer must not keep the shared input locked.
                    timeout(Duration::from_secs(5), send.send(Ok(chunk)))
                        .await
                        .map_err(|_| std::io::Error::other("Media consumer stalled"))?
                        .map_err(|_| std::io::Error::other("Media consumer closed"))?;
                }
                if cacheable {
                    self.cache_insert(key, Bytes::from(saved)).await;
                }
                Ok::<(), std::io::Error>(())
            }
            .await;
            if let Err(error) = result {
                let _ = timeout(Duration::from_secs(1), send.send(Err(error))).await;
            }
        });
        let stream =
            async_stream::stream! {while let Some(chunk)=receive.recv().await {yield chunk;}};
        let mut response = builder
            .body(Body::from_stream(stream))
            .map_err(|_| "Invalid media response".to_owned())?;
        if let Some(stripped) = stripped {
            response.extensions_mut().insert(stripped);
        }
        Ok(response)
    }

    pub async fn progress(&self) -> Option<String> {
        self.progress.lock().await.clone()
    }
}
