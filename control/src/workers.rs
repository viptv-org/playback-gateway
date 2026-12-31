//! Engine/ledger bridge. No HTTP route may bypass this layer to create media.
use crate::{
    credentials::{Credentials, Principal, Scope},
    media_capacity::MediaCapacity,
    network::{EgressProxy, NetworkPolicy, TrustedRange},
    protocol::{Conversion, CreateSession, OutputProtocol},
    sessions::{Failure, Reservation, Sessions, Status, VideoRetry, Viewer},
    sources::{ResolvedSource, Sources},
};
use playback_engine::{PlaybackManager, PlaybackResponse, TrackSelection};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[cfg(all(test, unix))]
#[path = "workers_tls_tests.rs"]
mod tls_tests;

#[cfg(all(test, unix))]
#[path = "workers_archive_tests.rs"]
mod archive_tests;
#[cfg(all(test, unix))]
#[path = "workers_torrent_tests.rs"]
mod torrent_tests;

#[cfg(all(test, unix))]
#[path = "workers_header_tests.rs"]
mod header_tests;

#[cfg(all(test, unix))]
#[path = "workers_vod_tests.rs"]
mod vod_tests;

#[cfg(all(test, unix))]
#[path = "workers_security_tests.rs"]
mod security_tests;

#[cfg(all(test, unix))]
#[path = "workers_live_burst_tests.rs"]
mod live_burst_tests;

#[path = "workers_captions.rs"]
mod captions;

pub struct Workers {
    pub sessions: Arc<Mutex<Sessions>>,
    pub credentials: Arc<Credentials>,
    pub(crate) engine: Arc<PlaybackManager>,
    teardown: Arc<dyn EngineTeardown>,
    proxy: EgressProxy,
    pub(crate) active: Mutex<BTreeMap<String, PlaybackResponse>>,
    pub(crate) subtitle_analysis: Arc<tokio::sync::Semaphore>,
    starting: Mutex<BTreeSet<String>>,
    activating: Mutex<BTreeSet<String>>,
    reaper: tokio::sync::Mutex<()>,
    sources: Arc<Sources>,
    input_sources: Mutex<BTreeMap<String, Arc<ResolvedSource>>>,
    input_routes: Mutex<BTreeMap<String, Arc<TrustedRange>>>,
    preparation_progress: ProgressRecords,
    preparation_cancelled: tokio::sync::Notify,
    cancelled_preparations: Mutex<HashMap<(String, String), (String, Instant)>>,
    media_capacity: MediaCapacity,
}

trait EngineTeardown: Send + Sync {
    fn stop(&self, id: &str) -> Pin<Box<dyn Future<Output = bool> + Send + '_>>;
    fn settle_cancelled_inputs(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

impl EngineTeardown for PlaybackManager {
    fn stop(&self, id: &str) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        let id = id.to_owned();
        Box::pin(async move { PlaybackManager::stop(self, &id).await })
    }
    fn settle_cancelled_inputs(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(PlaybackManager::settle_cancelled_inputs(self))
    }
}

impl Workers {
    pub fn media_storage_available(&self) -> bool {
        self.engine.media_storage_available()
    }
    pub fn can_admit(&self) -> bool {
        self.engine.media_storage_available()
            && self.sessions.lock().is_ok()
            && self.active.lock().is_ok()
    }
    pub fn pending_teardowns(&self) -> usize {
        self.sessions
            .lock()
            .map(|sessions| sessions.stopping_jobs().len())
            .unwrap_or(0)
    }
    pub fn torrent_enabled(&self) -> bool {
        self.sources.enabled()
    }
    pub fn input_file(&self, viewer: &Viewer) -> Option<playback_engine::TorrentFile> {
        self.input_sources
            .lock()
            .ok()?
            .get(&viewer.job_id)
            .filter(|source| source.file_metadata)
            .map(|source| source.file.clone())
    }
    pub fn available(
        &self,
        principal: &Principal,
        now: u64,
    ) -> Result<crate::credentials::Quotas, &'static str> {
        let mut available = self
            .sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .available(principal, now);
        available.outputs = available
            .outputs
            .min(self.engine.available_output_slots() as u32);
        if !self.media_storage_available() {
            available.outputs = 0;
        }
        Ok(available)
    }
    /// Safe control response projection: substitute viewer-scoped media URLs
    /// and IDs; never expose the engine capability or source authorization.
    pub(crate) fn delivery(
        &self,
        principal: &Principal,
        viewer: &Viewer,
        now: u64,
    ) -> Result<Option<PlaybackResponse>, &'static str> {
        if viewer.status != Status::Ready {
            return Ok(None);
        }
        let token = self
            .sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .ensure_media(principal, &viewer.id, now)?;
        let mut response = self
            .active
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .get(&viewer.job_id)
            .cloned()
            .ok_or("media_unavailable")?;
        let file = response.url.rsplit('/').next().ok_or("media_unavailable")?;
        response.url = format!("/media/{}/{}/{file}", viewer.id, token.token);
        response.id = viewer.id.clone();
        Ok(Some(response))
    }
    pub async fn shutdown(&self) {
        self.engine.shutdown().await;
        if let Ok(mut sources) = self.input_sources.lock() {
            sources.clear();
        }
        let _ = self.sources.reap().await;
        let _ = self.sources.shutdown().await;
        if let Ok(mut routes) = self.input_routes.lock() {
            routes.clear();
        }
    }
    pub async fn new(
        engine: Arc<PlaybackManager>,
        credentials: Arc<Credentials>,
        policy: NetworkPolicy,
    ) -> Result<Self, &'static str> {
        Self::new_with_torrent(
            engine,
            credentials,
            policy,
            playback_engine::TorrentConfig::default(),
        )
        .await
    }
    pub async fn new_with_torrent(
        engine: Arc<PlaybackManager>,
        credentials: Arc<Credentials>,
        policy: NetworkPolicy,
        config: playback_engine::TorrentConfig,
    ) -> Result<Self, &'static str> {
        let teardown: Arc<dyn EngineTeardown> = engine.clone();
        Self::build(engine, teardown, credentials, policy, config).await
    }

    #[cfg(test)]
    async fn new_with_teardown(
        engine: Arc<PlaybackManager>,
        teardown: Arc<dyn EngineTeardown>,
        credentials: Arc<Credentials>,
        policy: NetworkPolicy,
    ) -> Result<Self, &'static str> {
        Self::build(
            engine,
            teardown,
            credentials,
            policy,
            playback_engine::TorrentConfig::default(),
        )
        .await
    }

    async fn build(
        engine: Arc<PlaybackManager>,
        teardown: Arc<dyn EngineTeardown>,
        credentials: Arc<Credentials>,
        policy: NetworkPolicy,
        config: playback_engine::TorrentConfig,
    ) -> Result<Self, &'static str> {
        engine
            .initialize()
            .await
            .map_err(|_| "media_storage_unavailable")?;
        let proxy = EgressProxy::start(policy)
            .await
            .map_err(|_| "egress_unavailable")?;
        let sources = Arc::new(Sources::new(config, &proxy.url())?);
        sources.initialize().await;
        Ok(Self {
            sessions: Arc::new(Mutex::new(Sessions::with_output_limit(
                engine.output_limit(),
            ))),
            credentials,
            engine,
            teardown,
            proxy,
            active: Mutex::new(BTreeMap::new()),
            subtitle_analysis: Arc::new(tokio::sync::Semaphore::new(1)),
            starting: Mutex::new(BTreeSet::new()),
            activating: Mutex::new(BTreeSet::new()),
            reaper: tokio::sync::Mutex::new(()),
            sources,
            input_sources: Mutex::new(BTreeMap::new()),
            input_routes: Mutex::new(BTreeMap::new()),
            preparation_progress: Arc::new(Mutex::new(HashMap::new())),
            preparation_cancelled: tokio::sync::Notify::new(),
            cancelled_preparations: Mutex::new(HashMap::new()),
            media_capacity: MediaCapacity::new(),
        })
    }

    /// Principal must come from current control authentication. Recheck its key
    /// after inspection/startup because revocation may race network I/O.
    pub async fn create(
        &self,
        principal: &Principal,
        request: &CreateSession,
        idempotency: &str,
        now: u64,
    ) -> Result<Viewer, &'static str> {
        Self::observed(self.guarded(
            principal,
            request,
            idempotency,
            now,
            self.create_inner(principal, request, idempotency, now),
        ))
        .await
    }
    pub async fn create_prepared(
        &self,
        principal: &Principal,
        request: &CreateSession,
        idempotency: &str,
        now: u64,
    ) -> Result<Viewer, &'static str> {
        Self::observed(self.prepare_inner(principal, request, idempotency, now)).await
    }
    pub async fn activate(
        &self,
        principal: &Principal,
        id: &str,
        now: u64,
    ) -> Result<Viewer, &'static str> {
        Self::observed(self.activate_inner(principal, id, now)).await
    }
    async fn observed(
        operation: impl std::future::Future<Output = Result<Viewer, &'static str>>,
    ) -> Result<Viewer, &'static str> {
        let observation = service_telemetry::observe(service_telemetry::Operation::GatewayPrepare);
        let context = observation.context();
        let outcome = service_telemetry::in_context(context, operation).await;
        observation.finish(match &outcome {
            Ok(_) => service_telemetry::Outcome::Success,
            Err(code) => {
                service_telemetry::Outcome::Failed(service_telemetry::Failure::from_code(code))
            }
        });
        outcome
    }
    async fn guarded(
        &self,
        principal: &Principal,
        request: &CreateSession,
        idempotency: &str,
        now: u64,
        operation: impl std::future::Future<Output = Result<Viewer, &'static str>>,
    ) -> Result<Viewer, &'static str> {
        let started = Instant::now();
        tokio::pin!(operation);
        let mut authorization = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                outcome = &mut operation => break outcome,
                _ = self.preparation_cancelled.notified() => {
                    if self.preparation_was_cancelled(principal,idempotency) || self.cancelled_preparation_id(principal,idempotency,&request.namespace) {break Err("source_preparation_cancelled");}
                }
                _ = authorization.tick() => {
                    if self.preparation_was_cancelled(principal,idempotency) || self.cancelled_preparation_id(principal,idempotency,&request.namespace) {break Err("source_preparation_cancelled");}
                    if let Err(code) = self.require_active(principal, now.saturating_add(started.elapsed().as_secs())).await { break Err(code); }
                }
            }
        }
    }
    async fn create_inner(
        &self,
        principal: &Principal,
        request: &CreateSession,
        idempotency: &str,
        now: u64,
    ) -> Result<Viewer, &'static str> {
        request.validate()?;
        principal.require(&request.namespace, Scope::Create)?;
        self.require_active(principal, now).await?;
        if let Some(viewer) = self
            .sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .replay(principal, request, idempotency, now)?
        {
            return Ok(viewer);
        }
        self.create_core(principal, request, idempotency, now, None)
            .await
    }
    async fn joined(&self, reservation: Reservation, now: u64) -> Viewer {
        if reservation.stopped_idle {
            if let Err(error) = self.reap(now).await {
                tracing::warn!(
                    error,
                    "Idle VOD encode teardown after reservation is still pending"
                );
            }
        }
        reservation.viewer
    }

    async fn create_core(
        &self,
        principal: &Principal,
        request: &CreateSession,
        idempotency: &str,
        now: u64,
        adopt: Option<String>,
    ) -> Result<Viewer, &'static str> {
        if request.input.torrent()
            && self.cancelled_preparation_id(principal, idempotency, &request.namespace)
        {
            return Err("source_preparation_cancelled");
        }
        self.mark_unjoinable_jobs(now).await?;
        self.retire_unsafe_copies(principal, request, None, now).await?;
        let cached = {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| "session_store_unavailable")?;
            if adopt.is_none() && sessions.available(principal, now).viewers == 0 {
                return Err("viewer_capacity");
            }
            sessions.rejoin_vod(principal, request, idempotency, now, adopt.as_deref())?
        };
        if let Some(reservation) = cached {
            return Ok(self.joined(reservation, now).await);
        }
        if request.input.live {
            self.reclaim_idle_for_admission(principal, now).await?;
            let stopped = self
                .sessions
                .lock()
                .map_err(|_| "session_store_unavailable")?
                .stop_idle_live_except(request);
            if stopped {
                if let Err(error) = self.reap(now).await {
                    tracing::warn!(error, "Idle live teardown before a new source is still pending");
                }
            }
        }
        let observation = if request.input.torrent() {
            let key = (principal.key.id.clone(), idempotency.to_owned());
            let mut pending = self
                .preparation_progress
                .lock()
                .map_err(|_| "session_store_unavailable")?;
            if pending.len() >= 1024 {
                return Err("input_capacity");
            }
            // The record contains private input only; the API exposes a closed stage.
            if pending.contains_key(&key) {
                None
            } else {
                pending.insert(
                    key.clone(),
                    PreparationRecord {
                        namespace: request.namespace.clone(),
                        input: request.input.clone(),
                        client_frame_ack: request.client_frame_ack,
                        cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    },
                );
                Some(PreparationProgress {
                    records: self.preparation_progress.clone(),
                    key,
                })
            }
        } else {
            None
        };
        let _observation = observation;
        let started = Instant::now();
        let deadline = Duration::from_secs(request.input.startup_seconds());
        let mediate_http = request.output.protocol == OutputProtocol::NativeMp4;
        // Header-bearing HLS uses the engine's nested-resource sanitizer. The
        // binary range relay deliberately refuses manifests/nonranged inputs.
        let pending = if (request.input.owned_source() && !request.input.authenticated_hls())
            || mediate_http
        {
            if (request.input.torrent() || request.input.archive()) && !self.sources.enabled() {
                return Err("unsupported_output");
            }
            let reclaimed = self
                .sessions
                .lock()
                .map_err(|_| "session_store_unavailable")?
                .reclaim_for_source(principal, request, now);
            self.release_reclaimed(reclaimed).await;
            let id = self
                .sessions
                .lock()
                .map_err(|_| "session_store_unavailable")?
                .begin_source_preparation(principal, request, now)?;
            Some(Arc::new(SourcePreparation {
                sessions: self.sessions.clone(),
                sources: self.sources.clone(),
                engine: self.engine.clone(),
                route: Mutex::new(None),
                runtime: tokio::runtime::Handle::current(),
                id,
                promoted: std::sync::atomic::AtomicBool::new(false),
            }))
        } else {
            None
        };
        let resolved = if let Some(pending) = &pending {
            let result = tokio::time::timeout(
                deadline,
                self.sources.resolve_with_http(
                    &request.namespace,
                    &request.input,
                    Some(pending.clone()),
                    request.client_frame_ack,
                    mediate_http,
                ),
            )
            .await
            .map_err(|_| "startup_timeout")?;
            match result {
                Ok(source) => Some(source),
                Err("unsupported_output" | "source_preparation_failed")
                    if (mediate_http && request.input.headers.is_empty())
                        || (request.output.protocol == OutputProtocol::Hls && request.input.mediated_http()) =>
                {
                    None
                }
                Err(code) => return Err(code),
            }
        } else {
            None
        };
        let progressive = request.output.protocol == OutputProtocol::Progressive;
        let native_mp4 = request.output.protocol == OutputProtocol::NativeMp4;
        let caps = request.output.capabilities();
        let mut headers: HashMap<_, _> = request
            .input
            .headers
            .iter()
            .map(|(key, value)| (key.to_ascii_lowercase(), value.clone()))
            .collect();
        if headers.len() != request.input.headers.len() {
            return Err("invalid_headers");
        }
        let route = resolved
            .as_ref()
            .map(|source| self.proxy.register_range(&source.url))
            .transpose()
            .map_err(|_| "source_preparation_failed")?;
        if let Some(pending) = &pending {
            *pending
                .route
                .lock()
                .map_err(|_| "session_store_unavailable")? = route.clone();
        }
        let source_url = match &resolved {
            Some(source) => {
                headers.clear();
                source.url.clone()
            }
            None => request.input.url.clone(),
        };
        // The root's exact private Range URI is registered, while every nested
        // HTTP(S) URL still goes through ordinary destination validation.
        headers.insert(playback_engine::VALIDATED_EGRESS_PROXY_HEADER.into(), self.proxy.url());
        if resolved.is_none() && request.input.mediated_http() && request.output.protocol == OutputProtocol::Hls {
            // Header-bearing extensionless playlists need byte validation and
            // nested-resource mediation, never a raw FFmpeg header fallback.
            headers.insert(playback_engine::NORMALIZE_HLS_HEADER.into(), "1".into());
        }
        let prepare = |conversion, caps| {
            let pending = Box::pin(self.engine.prepare_shared_with_selection(
                source_url.clone(),
                headers.clone(),
                request.position_seconds,
                Some(caps),
                conversion != Conversion::Auto,
                request.input.live,
                TrackSelection {
                    conversion_reason: match conversion {
                        Conversion::Audio => Some("audio-codec".into()),
                        Conversion::Video => Some("video-codec".into()),
                        _ => None,
                    },
                    audio_track_index: request.output.audio_track,
                    required_audio_index: request.output.required_audio_index,
                    subtitle_track_index: request.output.subtitle_track,
                    audio_language: request.output.audio_language.clone(),
                    preferred_audio_language: request.output.preferred_audio_language.clone(),
                    preferred_subtitle_language: request.output.preferred_subtitle_language.clone(),
                    subtitle_mode: request.output.subtitle_mode,
                },
                request.namespace.clone(),
            ));
            let remaining = deadline.saturating_sub(started.elapsed());
            async move {
                tokio::time::timeout(remaining, pending)
                    .await
                    .map_err(|_| Failure::StartupTimeout)?
                    .map_err(|error| {
                        if error == playback_engine::MSG_PLAYBACK_CAPACITY || error == playback_engine::MSG_INGEST_CAPACITY {
                            return Failure::InputCapacity;
                        }
                        tracing::warn!(reason = %crate::diagnostics::safe_reason(&error), "Playback engine preparation failed");
                        Failure::SourcePreparationFailed
                    })
            }
        };
        let compatible = || async {
            if request.output.conversion != Conversion::Auto {
                return Err(Failure::UnsupportedOutput);
            }
            let mut bounded = caps.clone();
            (bounded.max_width, bounded.max_height) =
                caps.h264_encode_bounds().ok_or(Failure::UnsupportedOutput)?;
            prepare(Conversion::Video, bounded).await
        };
        let mut prepared = prepare(request.output.conversion, caps.clone()).await.map_err(Failure::code)?;
        self.retire_unsafe_copies(principal, request, prepared.plan.as_ref(), now).await?;
        let incompatible = self.sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .incompatible_copy(request, prepared.plan.as_ref().ok_or("unsupported_output")?, now)?;
        if incompatible {
            drop(prepared);
            prepared = compatible().await.map_err(Failure::code)?;
        }
        let plan = prepared.plan.as_ref().ok_or("unsupported_output")?;
        // Live progressive is the same-container remux subset only. On-demand
        // progressive keeps its pre-existing original-file transport.
        let accepted = if native_mp4 {
            (plan.mode == "direct"
                && plan.format == "mp4"
                && plan.video_mode == "copy"
                && matches!(plan.audio_mode.as_str(), "copy" | "none")
                && plan.shareable)
                || (plan.format == "hls" && plan.shareable)
        } else if progressive && request.input.live {
            crate::sessions::single_consumer(plan)
        } else if progressive {
            plan.format != "hls" && plan.shareable
        } else {
            plan.format == "hls" && plan.shareable
        };
        if !accepted {
            return Err("unsupported_output");
        }
        let timestamp = now.saturating_add(started.elapsed().as_secs());
        self.require_active(principal, timestamp).await?;
        self.retire_unjoinable_live_job(request, plan, timestamp).await?;
        self.mark_unjoinable_jobs(timestamp).await?;
        let reclaimed = self
            .sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .reclaim_for_output(
                principal,
                request,
                plan,
                timestamp,
                pending.as_ref().map(|pending| pending.id.as_str()),
                adopt.is_some(),
            )?;
        if !reclaimed.is_empty() {
            self.release_reclaimed(reclaimed).await;
            self.require_active(principal, timestamp).await?;
        }
        let reservation = {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| "session_store_unavailable")?;
            match &adopt {
                Some(id) => {
                    let pending_id = pending.as_ref().map(|pending| pending.id.as_str());
                    let reservation =
                        sessions.activate(principal, id, plan, pending_id, timestamp)?;
                    if let Some(pending) = &pending {
                        pending
                            .promoted
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                    reservation
                }
                None => match &pending {
                    Some(pending) => {
                        let reservation = sessions.reserve_prepared_source(
                            &pending.id,
                            principal,
                            request,
                            plan,
                            idempotency,
                            timestamp,
                        )?;
                        pending
                            .promoted
                            .store(true, std::sync::atomic::Ordering::Release);
                        reservation
                    }
                    None => sessions.reserve(principal, request, plan, idempotency, timestamp)?,
                },
            }
        };
        if !reservation.start_job {
            return Ok(self.joined(reservation, timestamp).await);
        }
        let job = reservation.viewer.job_id.clone();
        if let Some(route) = route {
            self.input_routes
                .lock()
                .map_err(|_| "session_store_unavailable")?
                .insert(job.clone(), route);
        }
        if let Some(source) = resolved {
            self.input_sources
                .lock()
                .map_err(|_| "session_store_unavailable")?
                .insert(job.clone(), source);
        }
        self.starting
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .insert(job.clone());
        let mut guard = Startup {
            workers: self,
            job: job.clone(),
            timestamp,
            failure: Failure::ProcessingFailed,
            complete: false,
        };
        if reservation.stopped_idle {
            if let Err(error) = self.reap(timestamp).await {
                tracing::warn!(
                    error,
                    "Idle VOD encode teardown before startup is still pending"
                );
            }
        }
        let remaining = deadline.saturating_sub(started.elapsed());
        let operation = service_telemetry::observe(service_telemetry::Operation::EngineStart);
        let opening = tokio::time::timeout(remaining, async {
            match prepared.start().await {
                Err(reason) if !incompatible && reason == playback_engine::MSG_COPIED_HLS_GOP_INCOMPATIBLE => {}
                result => return result.map(Some).map_err(start_failure),
            }
            self.sessions
                .lock()
                .map_err(|_| Failure::ProcessingFailed)?
                .reject_copy(&job, now.saturating_add(started.elapsed().as_secs()));
            let retry = compatible().await?;
            let plan = retry.plan.as_ref().ok_or(Failure::UnsupportedOutput)?;
            let mut can_reclaim = true;
            loop {
                let timestamp = now.saturating_add(started.elapsed().as_secs());
                let action = self.sessions
                    .lock()
                    .map_err(|_| Failure::ProcessingFailed)?
                    .retry_video(&job, principal, request, plan, timestamp, can_reclaim)?;
                match action {
                    VideoRetry::Joined => return Ok(None),
                    VideoRetry::Start => break,
                    VideoRetry::Reclaim(idle) => {
                        can_reclaim = false;
                        self.release_reclaimed(idle).await;
                    }
                }
            }
            tracing::info!("Retrying incompatible copied VOD with video encoding");
            retry.start().await.map(Some).map_err(start_failure)
        });
        tokio::pin!(opening);
        let mut renewal = tokio::time::interval(Duration::from_secs(20));
        renewal.tick().await;
        let outcome = loop {
            tokio::select! {
                outcome = &mut opening => break outcome,
                _ = renewal.tick() => {
                    let timestamp = now.saturating_add(started.elapsed().as_secs());
                    self.require_active(principal, timestamp).await?;
                    self.sessions.lock().map_err(|_| "session_store_unavailable")?.renew(principal, &reservation.viewer.id, timestamp)?;
                }
            }
        };
        let response = match outcome {
            Ok(Ok(None)) => {
                operation.finish(service_telemetry::Outcome::Success);
                guard.complete = true;
                self.starting.lock().map_err(|_| "session_store_unavailable")?.remove(&job);
                self.release_reclaimed(vec![job.clone()]).await;
                let timestamp = now.saturating_add(started.elapsed().as_secs());
                self.require_active(principal, timestamp).await?;
                return self.sessions.lock().map_err(|_| "session_store_unavailable")?
                    .get(principal, &reservation.viewer.id, timestamp);
            }
            Ok(Ok(Some(response))) => {
                operation.processing(&response.video_mode, &response.audio_mode);
                operation.finish(service_telemetry::Outcome::Success);
                response
            }
            Ok(Err(failure)) => {
                operation.finish(service_telemetry::Outcome::Failed(match failure {
                    Failure::InputCapacity | Failure::OutputCapacity | Failure::EncoderCapacity => {
                        service_telemetry::Failure::Capacity
                    }
                    _ => service_telemetry::Failure::Decode,
                }));
                guard.failure = failure;
                return Err(guard.failure.code());
            }
            Err(_) => {
                operation.finish(service_telemetry::Outcome::Failed(
                    service_telemetry::Failure::Decode,
                ));
                guard.failure = Failure::StartupTimeout;
                return Err(Failure::StartupTimeout.code());
            }
        };
        let timestamp = now.saturating_add(started.elapsed().as_secs());
        // Retain the engine ID before any await, including runtime acknowledgement.
        self.active
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .insert(job.clone(), response);
        let source = self
            .input_sources
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .get(&job)
            .cloned();
        if let Some(source) = source.filter(|source| !source.client_frame_ack) {
            self.sources.output_ready(&source).await?;
        }
        if self.require_active(principal, timestamp).await.is_err() {
            return Err("unauthorized");
        }
        if !self
            .sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .ready(&job, timestamp)
        {
            return Err("session_expired");
        }
        guard.complete = true;
        self.starting
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .remove(&job);
        self.sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .get(principal, &reservation.viewer.id, timestamp)
    }

    async fn retire_unjoinable_live_job(
        &self,
        request: &CreateSession,
        plan: &playback_engine::OutputPlan,
        now: u64,
    ) -> Result<(), &'static str> {
        let Some((job, stopping)) = self
            .sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .joinable_live_job(request, plan)
        else {
            return Ok(());
        };
        if !stopping {
            let engine_id = self
                .active
                .lock()
                .map_err(|_| "session_store_unavailable")?
                .get(&job)
                .map(|response| response.id.clone());
            let Some(engine_id) = engine_id else {
                return Ok(());
            };
            if !self.engine.live_output_stalled(&engine_id).await {
                return Ok(());
            }
            tracing::warn!(job_tag = %crate::diagnostics::tag(&job), "Live output stalled; replacing it instead of adding a viewer");
            self.sessions
                .lock()
                .map_err(|_| "session_store_unavailable")?
                .fail(&job, Failure::ProcessingFailed, now);
        }
        if let Err(error) = self.reap(now).await {
            tracing::warn!(error, "Live job teardown before a fresh start is still pending");
        }
        Ok(())
    }

    async fn prepare_inner(
        &self,
        principal: &Principal,
        request: &CreateSession,
        idempotency: &str,
        now: u64,
    ) -> Result<Viewer, &'static str> {
        request.validate()?;
        principal.require(&request.namespace, Scope::Create)?;
        self.require_active(principal, now).await?;
        self.sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .prepare(principal, request, idempotency, now)
    }

    async fn reclaim_idle_for_admission(
        &self,
        principal: &Principal,
        now: u64,
    ) -> Result<(), &'static str> {
        let reclaim = self
            .sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .reclaim_idle_for_admission(principal, now);
        if reclaim {
            self.reap(now).await?;
        }
        Ok(())
    }

    async fn activate_inner(
        &self,
        principal: &Principal,
        id: &str,
        now: u64,
    ) -> Result<Viewer, &'static str> {
        self.require_active(principal, now).await?;
        let (request, idempotency) = self
            .sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .activation(principal, id, now)?;
        // A concurrent activation of this viewer must be refused before any source work.
        if !self
            .activating
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .insert(id.to_owned())
        {
            return Err("session_not_found");
        }
        let _claim = ActivationClaim {
            workers: self,
            viewer: id.to_owned(),
        };
        self.guarded(
            principal,
            &request,
            &idempotency,
            now,
            self.create_core(principal, &request, &idempotency, now, Some(id.to_owned())),
        )
        .await
    }

    pub async fn first_frame(
        &self,
        principal: &Principal,
        id: &str,
        now: u64,
    ) -> Result<(), &'static str> {
        self.require_active(principal, now).await?;
        let viewer = self
            .sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .first_frame_viewer(principal, id, now)?;
        let source = self
            .input_sources
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .get(&viewer.job_id)
            .cloned()
            .ok_or("session_not_found")?;
        if !source.client_frame_ack {
            return Err("unsupported_output");
        }
        self.sources.report_first_frame(&source).await
    }

    pub async fn preparation_stage(
        &self,
        principal: &Principal,
        id: &str,
    ) -> Result<Option<&'static str>, &'static str> {
        if id.is_empty() || id.len() > 128 {
            return Err("session_not_found");
        }
        let record = self
            .preparation_progress
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .get(&(principal.key.id.clone(), id.to_owned()))
            .cloned()
            .ok_or("session_not_found")?;
        principal.require(&record.namespace, Scope::Read)?;
        Ok(self
            .sources
            .stage(&record.namespace, &record.input, record.client_frame_ack)
            .await)
    }
    fn cancelled_preparation_id(&self, principal: &Principal, id: &str, namespace: &str) -> bool {
        let Ok(mut records) = self.cancelled_preparations.lock() else {
            return true;
        };
        records.retain(|_, (_, deadline)| *deadline > Instant::now());
        records
            .get(&(principal.key.id.clone(), id.to_owned()))
            .is_some_and(|(owner, _)| owner == namespace)
    }
    fn preparation_was_cancelled(&self, principal: &Principal, id: &str) -> bool {
        self.preparation_progress
            .lock()
            .ok()
            .and_then(|records| {
                records
                    .get(&(principal.key.id.clone(), id.to_owned()))
                    .cloned()
            })
            .is_some_and(|record| record.cancelled.load(std::sync::atomic::Ordering::Acquire))
    }
    pub fn cancel_preparation(&self, principal: &Principal, id: &str) -> Result<(), &'static str> {
        self.cancel_preparation_in_namespace(principal, id, None)
    }
    pub fn cancel_preparation_in_namespace(
        &self,
        principal: &Principal,
        id: &str,
        namespace: Option<&str>,
    ) -> Result<(), &'static str> {
        if id.is_empty() || id.len() > 128 {
            return Err("session_not_found");
        }
        let key = (principal.key.id.clone(), id.to_owned());
        let records = self
            .preparation_progress
            .lock()
            .map_err(|_| "session_store_unavailable")?;
        let active = records.get(&key);
        let namespace = match (active, namespace) {
            (Some(record), Some(namespace)) if record.namespace != namespace => {
                return Err("session_not_found")
            }
            (Some(record), _) => record.namespace.as_str(),
            (None, Some(namespace)) => namespace,
            (None, None) => return Err("session_not_found"),
        };
        principal.require(namespace, Scope::Release)?;
        let mut cancelled = self
            .cancelled_preparations
            .lock()
            .map_err(|_| "session_store_unavailable")?;
        cancelled.retain(|_, (_, deadline)| *deadline > Instant::now());
        if cancelled.len() >= 4096 && !cancelled.contains_key(&key) {
            return Err("input_capacity");
        }
        cancelled.insert(
            key,
            (
                namespace.to_owned(),
                Instant::now() + Duration::from_secs(180),
            ),
        );
        if let Some(record) = active {
            record
                .cancelled
                .store(true, std::sync::atomic::Ordering::Release);
        }
        self.preparation_cancelled.notify_waiters();
        Ok(())
    }
    async fn key_active(&self, id: &str, now: u64) -> Result<bool, &'static str> {
        let now = i64::try_from(now).map_err(|_| "unauthorized")?;
        let credentials = self.credentials.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || credentials.active(&id, now))
            .await
            .map_err(|_| "credential_store_unavailable")?
    }
    pub(crate) async fn require_active(&self, principal: &Principal, now: u64) -> Result<(), &'static str> {
        if self.key_active(&principal.key.id, now).await? {
            Ok(())
        } else {
            Err("unauthorized")
        }
    }

    /// Called periodically by the runtime, and after explicit release/revoke.
    /// The ledger retains quota until both processes and cancelled I/O settle.
    pub async fn reap(&self, now: u64) -> Result<(), &'static str> {
        let _reaper = self.reaper.lock().await;
        let owners = self
            .sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .active_owners();
        for owner in owners {
            if !self.key_active(&owner, now).await? {
                self.sessions
                    .lock()
                    .map_err(|_| "session_store_unavailable")?
                    .revoke(&owner, now);
            }
        }
        self.mark_unjoinable_jobs(now).await?;
        for (job, id) in self.active_jobs()? {
            let health = service_telemetry::observe(service_telemetry::Operation::EngineHealth);
            let alive = self.engine.heartbeat(&id).await;
            let cut = !alive && self.engine.source_cut(&id).await;
            health.finish(if alive {
                service_telemetry::Outcome::Success
            } else if cut {
                service_telemetry::Outcome::Failed(service_telemetry::Failure::Source)
            } else {
                service_telemetry::Outcome::Failed(service_telemetry::Failure::Decode)
            });
            if cut {
                self.sessions
                    .lock()
                    .map_err(|_| "session_store_unavailable")?
                    .fail(&job, Failure::SourceUnavailable, now);
            } else if !alive {
                tracing::warn!(job_tag = %crate::diagnostics::tag(&job), engine_tag = %crate::diagnostics::tag(&id), "Output engine heartbeat lost; failing viewers");
                let failure = if self.engine.segment_limit_exceeded(&id) {
                    Failure::CompatibleDeliveryRequired
                } else {
                    Failure::ProcessingFailed
                };
                self.sessions
                    .lock()
                    .map_err(|_| "session_store_unavailable")?
                    .fail(&job, failure, now);
            }
        }
        let in_flight: BTreeSet<String> = self
            .starting
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .clone();
        let jobs = {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| "session_store_unavailable")?;
            sessions.reap(now, &in_flight);
            sessions.stopping_jobs()
        };
        let outputs = self.finish_stops(jobs, &in_flight).await;
        let sources = self.sources.reap().await;
        outputs.and(sources)
    }

    fn active_jobs(&self) -> Result<Vec<(String, String)>, &'static str> {
        Ok(self
            .active
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .iter()
            .map(|(job, response)| (job.clone(), response.id.clone()))
            .collect())
    }

    async fn mark_unjoinable_jobs(&self, now: u64) -> Result<(), &'static str> {
        for (job, id) in self.active_jobs()? {
            if self.engine.segment_limit_exceeded(&id) {
                self.sessions
                    .lock()
                    .map_err(|_| "session_store_unavailable")?
                    .fail(&job, Failure::CompatibleDeliveryRequired, now);
            } else if self.engine.source_cut(&id).await {
                self.sessions
                    .lock()
                    .map_err(|_| "session_store_unavailable")?
                    .source_cut(&job);
            }
        }
        Ok(())
    }

    async fn retire_unsafe_copies(
        &self,
        principal: &Principal,
        request: &CreateSession,
        plan: Option<&playback_engine::OutputPlan>,
        now: u64,
    ) -> Result<(), &'static str> {
        let candidates = self.sessions
            .lock()
            .map_err(|_| "session_store_unavailable")?
            .copy_candidates(principal, request, plan, now)?;
        let mut rejected = Vec::new();
        for job in candidates {
            let engine = self.active
                .lock()
                .map_err(|_| "session_store_unavailable")?
                .get(&job)
                .map(|response| response.id.clone());
            if let Some(engine) = engine {
                if self.engine.copied_vod_incompatible(&engine).await {
                    self.sessions
                        .lock()
                        .map_err(|_| "session_store_unavailable")?
                        .fail(&job, Failure::CompatibleDeliveryRequired, now);
                    rejected.push(job);
                }
            }
        }
        self.release_reclaimed(rejected).await;
        Ok(())
    }

    async fn release_reclaimed(&self, jobs: Vec<String>) {
        if jobs.is_empty() {
            return;
        }
        let _reaper = self.reaper.lock().await;
        let in_flight = match self.starting.lock() {
            Ok(starting) => starting.clone(),
            Err(_) => return,
        };
        if let Err(error) = self.finish_stops(jobs, &in_flight).await {
            tracing::warn!(error, "Output cleanup still pending");
        }
    }

    async fn finish_stops(
        &self,
        jobs: Vec<String>,
        in_flight: &BTreeSet<String>,
    ) -> Result<(), &'static str> {
        let mut first_error: Option<&'static str> = None;
        for job in jobs {
            if in_flight.contains(&job) {
                continue;
            }
            let response = self
                .active
                .lock()
                .map_err(|_| "session_store_unavailable")?
                .get(&job)
                .cloned();
            if let Some(response) = response {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    self.teardown.stop(&response.id),
                )
                .await
                {
                    Ok(_) => {
                        self.active
                            .lock()
                            .map_err(|_| "session_store_unavailable")?
                            .remove(&job);
                    }
                    Err(_) => {
                        first_error.get_or_insert("cleanup_pending");
                        continue;
                    }
                }
            }
            if tokio::time::timeout(
                Duration::from_secs(5),
                self.teardown.settle_cancelled_inputs(),
            )
            .await
            .is_err()
            {
                first_error.get_or_insert("cleanup_pending");
                continue;
            }
            let source = self
                .input_sources
                .lock()
                .map_err(|_| "session_store_unavailable")?
                .get(&job)
                .cloned();
            if let Some(source) = source {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    self.sources.close_if_unused(&source),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        first_error.get_or_insert(error);
                        continue;
                    }
                    Err(_) => {
                        first_error.get_or_insert("cleanup_pending");
                        continue;
                    }
                }
            }
            self.sessions
                .lock()
                .map_err(|_| "session_store_unavailable")?
                .finish_stop(&job);
            self.input_sources
                .lock()
                .map_err(|_| "session_store_unavailable")?
                .remove(&job);
            self.input_routes
                .lock()
                .map_err(|_| "session_store_unavailable")?
                .remove(&job);
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Media paths resolve only after independent viewer authorization. The
    /// caller must never return this internal engine capability to a client.
    pub(crate) async fn media_target(
        &self,
        viewer: &str,
        token: &str,
        now: u64,
    ) -> Result<PlaybackResponse, &'static str> {
        let sessions = self.sessions.clone();
        let credentials = self.credentials.clone();
        let viewer = viewer.to_owned();
        let token = token.to_owned();
        let job = tokio::task::spawn_blocking(move || {
            sessions
                .lock()
                .map_err(|_| "media_unauthorized")?
                .authorize_media(&credentials, &viewer, &token, now)
        })
        .await
        .map_err(|_| "media_unauthorized")??;
        self.active
            .lock()
            .map_err(|_| "media_unavailable")?
            .get(&job)
            .cloned()
            .ok_or("media_unavailable")
    }

    pub async fn media(
        &self,
        viewer: &str,
        token: &str,
        file: &str,
        now: u64,
        method: axum::http::Method,
        headers: axum::http::HeaderMap,
    ) -> Result<axum::response::Response, &'static str> {
        if !matches!(method, axum::http::Method::GET | axum::http::Method::HEAD) {
            return Err("method_not_allowed");
        }
        let target = self.media_target(viewer, token, now).await?;
        let lane = self.media_capacity.admit(viewer)?;
        if file.starts_with("caption_") {
            return self
                .caption_media(viewer, token, file, now, method)
                .await
                .map(|response| lane.hold(response));
        }
        if file.len() > 160
            || file.contains("..")
            || !file
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err("media_not_found");
        }
        let mut pieces = target
            .url
            .strip_prefix("/media/")
            .ok_or("media_unavailable")?
            .split('/');
        let id = pieces.next().ok_or("media_unavailable")?;
        let capability = pieces.next().ok_or("media_unavailable")?;
        if id != target.id {
            return Err("media_unavailable");
        }
        let mut response = match self
            .engine
            .serve_original(id, capability, file, method.clone(), headers)
            .await
        {
            Some(result) => result.map_err(|error| {
                tracing::warn!(reason = %error, file, "Original media serve failed");
                "media_unavailable"
            })?,
            None => self.engine.serve(id, capability, file).await.map_err(|error| {
                if error == playback_engine::MSG_COPIED_HLS_GOP_INCOMPATIBLE || self.engine.segment_limit_exceeded(id) {
                    if !target.live && target.video_mode == "copy" {
                        if let Ok(mut sessions) = self.sessions.lock() {
                            sessions.fail_copied_vod(viewer, now);
                        }
                    }
                    tracing::warn!("HLS media exceeds the published delivery limits");
                    "compatible_delivery_required"
                } else {
                    tracing::warn!(reason = %error, file, "HLS media serve failed");
                    "media_unavailable"
                }
            })?,
        };
        if method == axum::http::Method::HEAD {
            *response.body_mut() = axum::body::Body::empty();
        }
        response.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            "no-store".parse().unwrap(),
        );
        response.headers_mut().insert(
            axum::http::header::REFERRER_POLICY,
            "no-referrer".parse().unwrap(),
        );
        Ok(lane.hold(response))
    }
}

#[derive(Clone)]
struct PreparationRecord {
    client_frame_ack: bool,
    namespace: String,
    input: crate::protocol::Input,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}
type ProgressRecords = Arc<Mutex<HashMap<(String, String), PreparationRecord>>>;
struct PreparationProgress {
    records: ProgressRecords,
    key: (String, String),
}
impl Drop for PreparationProgress {
    fn drop(&mut self) {
        if let Ok(mut records) = self.records.lock() {
            records.remove(&self.key);
        }
    }
}
struct SourcePreparation {
    sessions: Arc<Mutex<Sessions>>,
    sources: Arc<Sources>,
    engine: Arc<PlaybackManager>,
    route: Mutex<Option<Arc<TrustedRange>>>,
    runtime: tokio::runtime::Handle,
    id: String,
    promoted: std::sync::atomic::AtomicBool,
}
impl Drop for SourcePreparation {
    fn drop(&mut self) {
        if self.promoted.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let sessions = self.sessions.clone();
        let sources = self.sources.clone();
        let engine = self.engine.clone();
        let route = self
            .route
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let id = self.id.clone();
        self.runtime.spawn(async move {
            let _route = route;
            engine.settle_cancelled_inputs().await;
            // Failed/canceled setup can leave a torrent initialization task.
            // Keep its key charged until peer/cache teardown actually settles.
            loop {
                if sources.reap().await.is_ok() {
                    if let Ok(mut sessions) = sessions.lock() {
                        sessions.finish_source_preparation(&id);
                    }
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }
}
struct ActivationClaim<'a> {
    workers: &'a Workers,
    viewer: String,
}
impl Drop for ActivationClaim<'_> {
    fn drop(&mut self) {
        if let Ok(mut activating) = self.workers.activating.lock() {
            activating.remove(&self.viewer);
        }
    }
}
fn start_failure(reason: String) -> Failure {
    match reason.as_str() {
        playback_engine::MSG_PLAYBACK_CAPACITY => Failure::OutputCapacity,
        playback_engine::MSG_INGEST_CAPACITY => Failure::InputCapacity,
        playback_engine::MSG_COPIED_HLS_GOP_INCOMPATIBLE => Failure::UnsupportedOutput,
        _ => Failure::ProcessingFailed,
    }
}

struct Startup<'a> {
    workers: &'a Workers,
    job: String,
    timestamp: u64,
    failure: Failure,
    complete: bool,
}
impl Drop for Startup<'_> {
    fn drop(&mut self) {
        if self.complete {
            return;
        }
        if let Ok(mut sessions) = self.workers.sessions.lock() {
            sessions.fail(&self.job, self.failure, self.timestamp);
        }
        if let Ok(mut starting) = self.workers.starting.lock() {
            starting.remove(&self.job);
        }
        // Reaper performs async teardown. Dropping the in-flight prepared future
        // already schedules child termination in the engine; quotas stay held.
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use crate::{
        credentials::{KeySpec, Quotas},
        protocol::{Input, Output},
    };

    struct HttpSource {
        url: String,
        active: Arc<std::sync::atomic::AtomicUsize>,
        requests: Arc<std::sync::atomic::AtomicUsize>,
        server: tokio::task::JoinHandle<()>,
    }
    impl Drop for HttpSource {
        fn drop(&mut self) {
            self.server.abort();
        }
    }
    struct ConnectionCount(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for ConnectionCount {
        fn drop(&mut self) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    async fn http_source(bytes: Vec<u8>) -> HttpSource {
        http_source_with_interval(bytes, Duration::from_millis(30)).await
    }
    async fn http_source_with_interval(bytes: Vec<u8>, delay: Duration) -> HttpSource {
        http_source_with_repetition(bytes, delay, true).await
    }
    async fn http_source_with_repetition(
        bytes: Vec<u8>,
        delay: Duration,
        repeat: bool,
    ) -> HttpSource {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/live.ts", listener.local_addr().unwrap());
        let active = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let observed = active.clone();
        let opened = requests.clone();
        let bytes = Arc::new(bytes);
        let server = tokio::spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    incoming = listener.accept() => {
                        let Ok((mut socket, _)) = incoming else { break; };
                        let observed = observed.clone(); let opened = opened.clone(); let bytes = bytes.clone();
                        clients.spawn(async move {
                            let Some(request) = crate::port_probes::read_media_request(&mut socket).await else { return };
                            observed.fetch_add(1, Ordering::SeqCst); opened.fetch_add(1, Ordering::SeqCst);
                            let _count = ConnectionCount(observed);
                            assert!(!String::from_utf8_lossy(&request).contains("x-playback-egress-proxy"));
                            if socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n").await.is_err() { return; }
                            loop {
                                for chunk in bytes.chunks(188 * 100) {
                                    if socket.write_all(chunk).await.is_err() { return; }
                                    tokio::time::sleep(delay).await;
                                }
                                if !repeat {
                                    // Keep the live connection open without repeating container
                                    // headers or regressing timestamps. Detect reader teardown.
                                    let mut closed = [0u8; 1];
                                    let _ = socket.read(&mut closed).await;
                                    return;
                                }
                            }
                        });
                    },
                    _ = clients.join_next(), if !clients.is_empty() => {}
                }
            }
        });
        HttpSource {
            url,
            active,
            requests,
            server,
        }
    }
    async fn expect_connections(source: &HttpSource, expected: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while source.active.load(std::sync::atomic::Ordering::SeqCst) != expected {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("upstream connection count must settle");
    }

    async fn http_hls_source(
        parts: Vec<Vec<u8>>,
    ) -> (HttpSource, Arc<Mutex<BTreeMap<String, usize>>>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/index.m3u8", listener.local_addr().unwrap());
        let active = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let records = Arc::new(Mutex::new(BTreeMap::<String, usize>::new()));
        let observed = active.clone();
        let opened = requests.clone();
        let fetched = records.clone();
        let parts = Arc::new(parts);
        let started = Instant::now();
        let server = tokio::spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((mut socket, _)) = accepted else { break };
                        let observed = observed.clone(); let opened = opened.clone();
                        let fetched = fetched.clone(); let parts = parts.clone();
                        clients.spawn(async move {
                            let Some(request) = crate::port_probes::read_media_request(&mut socket).await else { return };
                            observed.fetch_add(1, Ordering::SeqCst);
                            opened.fetch_add(1, Ordering::SeqCst);
                            let _count = ConnectionCount(observed);
                            let text = String::from_utf8_lossy(&request);
                            let path = text.split_whitespace().nth(1).unwrap_or("").to_owned();
                            let (mime, body) = if path == "/index.m3u8" {
                                let sequence = started.elapsed().as_millis() as u64 / 500;
                                let mut playlist = format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{sequence}\n");
                                for part in sequence..sequence + 3 {
                                    playlist.push_str(&format!("#EXT-X-DISCONTINUITY\n#EXTINF:2,\npart-{part}.ts\n"));
                                }
                                ("application/vnd.apple.mpegurl", playlist.into_bytes())
                            } else if let Some(index) = path.strip_prefix("/part-").and_then(|p| p.strip_suffix(".ts")).and_then(|p| p.parse::<usize>().ok()) {
                                *fetched.lock().unwrap().entry(path).or_default() += 1;
                                ("video/mp2t", parts[index % parts.len()].clone())
                            } else { return };
                            let header = format!("HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&body).await;
                        });
                    },
                    _ = clients.join_next(), if !clients.is_empty() => {}
                }
            }
        });
        (
            HttpSource {
                url,
                active,
                requests,
                server,
            },
            records,
        )
    }

    #[tokio::test]
    #[ignore = "requires real FFmpeg/ffprobe; isolated HTTP HLS live fixture"]
    async fn real_hls_multi_output_reuses_ingest_without_duplicate_child_fetches() {
        check_real_hls_outputs(false).await;
    }

    #[tokio::test]
    #[ignore = "requires real FFmpeg/libx265/ffprobe; isolated HTTP HLS live fixture"]
    async fn real_hevc_hls_copy_and_encode_share_ingest_without_forced_copy_conversion() {
        check_real_hls_outputs(true).await;
    }

    async fn check_real_hls_outputs(native_hevc: bool) {
        let ffmpeg = std::env::var("PLAYBACK_TEST_FFMPEG").unwrap();
        let ffprobe = std::env::var("PLAYBACK_TEST_FFPROBE").unwrap();
        let root = tempfile::tempdir().unwrap();
        let generated = root.path().join("input.m3u8");
        let fixture_ffmpeg =
            std::env::var("PLAYBACK_FIXTURE_FFMPEG").unwrap_or_else(|_| ffmpeg.clone());
        let mut generation = tokio::process::Command::new(fixture_ffmpeg);
        generation.kill_on_drop(true).args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-map",
            "0:v",
            "-map",
            "1:a",
        ]);
        if !native_hevc {
            generation.args(["-map", "2:a"]);
        }
        if native_hevc {
            generation.args([
                "-x265-params",
                "pools=1:frame-threads=1:log-level=error:open-gop=0",
            ]);
        }
        generation
            .args([
                "-t",
                "8",
                "-c:v",
                if native_hevc { "libx265" } else { "libx264" },
                "-threads",
                "2",
                "-preset",
                "ultrafast",
                "-g",
                "50",
                "-c:a",
                "aac",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
            ])
            .arg(&generated);
        let result = tokio::time::timeout(Duration::from_secs(20), generation.output())
            .await
            .unwrap()
            .unwrap();
        assert!(result.status.success());
        let manifest = std::fs::read_to_string(generated).unwrap();
        let parts = manifest
            .lines()
            .filter(|line| line.ends_with(".ts"))
            .map(|line| std::fs::read(root.path().join(line)).unwrap())
            .collect();
        let (source, records) = http_hls_source(parts).await;
        let engine = PlaybackManager::new(playback_engine::Config {
            ffmpeg: ffmpeg.clone().into(),
            ffprobe: ffprobe.into(),
            root: root.path().join("media"),
            max_sessions: 2,
            ttl: Duration::from_secs(120),
        });
        let credentials = Arc::new(
            Credentials::from_connection(
                rusqlite::Connection::open_in_memory().unwrap(),
                BOOTSTRAP,
            )
            .unwrap(),
        );
        let key = credentials
            .issue(
                BOOTSTRAP,
                KeySpec {
                    label: "HLS fixture".into(),
                    namespaces: vec!["fixture".into()],
                    scopes: vec![Scope::Create, Scope::Read, Scope::Renew, Scope::Release],
                    quotas: Quotas {
                        inputs: 1,
                        outputs: 2,
                        viewers: 2,
                    },
                    expires_at: None,
                },
                0,
            )
            .unwrap();
        let principal = credentials.authenticate(&key.secret, 0).unwrap();
        let workers = Workers::new(engine, credentials, NetworkPolicy::loopback_fixture())
            .await
            .unwrap();
        let mut input = request(1920);
        input.input.url = source.url.clone();
        if native_hevc {
            input.output.video_codecs.push("hevc".into());
        }
        input.output.audio_track = Some(1);
        let first = workers
            .create(&principal, &input, "first", 0)
            .await
            .unwrap();
        let before = records.lock().unwrap().clone();
        if native_hevc {
            assert_eq!(
                workers
                    .delivery(&principal, &first, 5)
                    .unwrap()
                    .unwrap()
                    .video_mode,
                "copy"
            );
            let engine_id = workers.active.lock().unwrap()[&first.job_id].id.clone();
            let copy_playlist = root.path().join("media").join(engine_id).join("index.m3u8");
            let decoded = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::process::Command::new(&ffmpeg)
                    .kill_on_drop(true)
                    .args([
                        "-v",
                        "error",
                        "-protocol_whitelist",
                        "file",
                        "-allowed_extensions",
                        "ts",
                        "-i",
                    ])
                    .arg(copy_playlist)
                    .args(["-t", "1", "-f", "null", "-"])
                    .output(),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(
                decoded.status.success(),
                "native HEVC copy output must decode"
            );
        }
        input.output.max_width = 160;
        input.output.max_height = 90;
        let selected_audio = if native_hevc { 1 } else { 2 };
        input.output.audio_track = Some(selected_audio);
        let second = workers
            .create(&principal, &input, "second", 5)
            .await
            .unwrap();
        assert_ne!(first.job_id, second.job_id);
        let delivery = workers.delivery(&principal, &second, 5).unwrap().unwrap();
        assert_eq!(delivery.selected_audio.unwrap().input_index, selected_audio);
        assert_eq!(delivery.video_mode, "encode");
        let token = delivery.url.split('/').nth(3).unwrap();
        let playlist = workers
            .media(
                &second.id,
                token,
                "index.m3u8",
                5,
                axum::http::Method::GET,
                axum::http::HeaderMap::new(),
            )
            .await
            .unwrap();
        let playlist = axum::body::to_bytes(playlist.into_body(), 128 * 1024)
            .await
            .unwrap();
        let segment = std::str::from_utf8(&playlist)
            .unwrap()
            .lines()
            .find(|line| line.ends_with(".ts"))
            .unwrap();
        let body = workers
            .media(
                &second.id,
                token,
                segment,
                5,
                axum::http::Method::GET,
                axum::http::HeaderMap::new(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(body.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let sample = root.path().join("selected-audio.ts");
        std::fs::write(&sample, body).unwrap();
        let audio = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::process::Command::new(&ffmpeg)
                .kill_on_drop(true)
                .args(["-v", "error", "-i"])
                .arg(&sample)
                .args([
                    "-map", "0:a:0", "-vn", "-t", "1", "-ac", "1", "-ar", "48000", "-f", "f32le",
                    "pipe:1",
                ])
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(audio.status.success(), "selected replay audio must decode");
        let samples: Vec<_> = audio
            .stdout
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes))
            .collect();
        assert!(samples.len() > 24000);
        let crossings = samples
            .windows(2)
            .filter(|pair| pair[0].is_sign_negative() != pair[1].is_sign_negative())
            .count();
        let frequency = crossings as f64 * 48000.0 / (2.0 * samples.len() as f64);
        let expected = if native_hevc {
            350.0..550.0
        } else {
            750.0..1000.0
        };
        assert!(
            expected.contains(&frequency),
            "replay must retain the selected original audio content"
        );
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let after = records.lock().unwrap().clone();
        for (path, count) in &after {
            assert_eq!(
                *count,
                before.get(path).copied().unwrap_or(1),
                "another output must not refetch a provider segment"
            );
        }
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&principal, &first.id, 10)
            .unwrap();
        workers.reap(26).await.unwrap();
        let surviving_engine_id = workers.active.lock().unwrap()[&second.job_id].id.clone();
        assert!(workers.engine.input_running(&surviving_engine_id).await);
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&principal, &second.id, 26)
            .unwrap();
        workers.reap(41).await.unwrap();
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 0);
        workers.shutdown().await;
    }

    #[tokio::test]
    #[ignore = "requires real FFmpeg/ffprobe; isolated plain-HTTP live fixture"]
    async fn real_http_live_five_viewers_share_one_upstream_and_scopes_remain_isolated() {
        live_viewers_reuse_output_and_ingest(false).await;
    }

    #[tokio::test]
    #[ignore = "requires real FFmpeg/ffprobe; isolated plain-HTTP live fixture"]
    async fn real_stereo_aac_live_viewers_reuse_output_and_ingest() {
        live_viewers_reuse_output_and_ingest(true).await;
    }

    async fn live_viewers_reuse_output_and_ingest(stereo_aac: bool) {
        let ffmpeg = std::env::var("PLAYBACK_TEST_FFMPEG").unwrap();
        let ffprobe = std::env::var("PLAYBACK_TEST_FFPROBE").unwrap();
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("input.ts");
        let mut generate = tokio::process::Command::new(&ffmpeg);
        generate.kill_on_drop(true).args([
            "-v", "error", "-nostdin", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25",
        ]);
        if stereo_aac {
            generate.args([
                "-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000",
                "-c:a", "eac3", "-ac", "6",
            ]);
        }
        let output = tokio::time::timeout(
            Duration::from_secs(20),
            generate
                .args([
                    "-t",
                    "12",
                    "-c:v",
                    "libx264",
                    "-threads",
                    "2",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "25",
                    "-f",
                    "mpegts",
                ])
                .arg(&input)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(output.status.success(), "fixture generation must succeed");
        let source = http_source(std::fs::read(input).unwrap()).await;
        let engine = PlaybackManager::new(playback_engine::Config {
            ffmpeg: ffmpeg.clone().into(),
            ffprobe: ffprobe.clone().into(),
            root: root.path().join("media"),
            max_sessions: 3,
            ttl: Duration::from_secs(120),
        });
        let credentials = Arc::new(
            Credentials::from_connection(
                rusqlite::Connection::open_in_memory().unwrap(),
                BOOTSTRAP,
            )
            .unwrap(),
        );
        let spec = KeySpec {
            label: "real HTTP fixture".into(),
            namespaces: vec!["fixture".into(), "separate".into()],
            scopes: vec![Scope::Create, Scope::Read, Scope::Renew, Scope::Release],
            quotas: Quotas {
                inputs: 2,
                outputs: 3,
                viewers: 7,
            },
            expires_at: None,
        };
        let key = credentials.issue(BOOTSTRAP, spec, 0).unwrap();
        let principal = credentials.authenticate(&key.secret, 0).unwrap();
        let workers = Workers::new(engine, credentials, NetworkPolicy::loopback_fixture())
            .await
            .unwrap();
        let mut input = request(1920);
        input.input.url = source.url.clone();
        input.output.audio_policy = stereo_aac.then_some(crate::protocol::AudioPolicy::StereoAac);
        let first = workers
            .create(&principal, &input, "first", 0)
            .await
            .unwrap();
        expect_connections(&source, 1).await;
        let opened = source.requests.load(std::sync::atomic::Ordering::SeqCst);
        let mut viewers = vec![first];
        for index in 1..5 {
            input.output.max_width = if index % 2 == 0 { 1920 } else { 3840 };
            input.output.max_height = input.output.max_width / 16 * 9;
            viewers.push(
                workers
                    .create(&principal, &input, &format!("viewer-{index}"), 5)
                    .await
                    .unwrap(),
            );
        }
        assert!(viewers
            .iter()
            .all(|viewer| viewer.job_id == viewers[0].job_id));
        expect_connections(&source, 1).await;
        assert_eq!(
            source.requests.load(std::sync::atomic::Ordering::SeqCst),
            opened,
            "additional viewers must not re-open the provider stream"
        );
        let media = workers
            .delivery(&principal, &viewers[1], 5)
            .unwrap()
            .unwrap();
        assert_eq!(media.video_mode, "copy");
        assert_eq!(media.audio_mode, if stereo_aac { "encode" } else { "none" });
        let token = media.url.split('/').nth(3).unwrap();
        let playlist = workers
            .media(
                &viewers[1].id,
                token,
                "index.m3u8",
                5,
                axum::http::Method::GET,
                axum::http::HeaderMap::new(),
            )
            .await
            .unwrap();
        let playlist = axum::body::to_bytes(playlist.into_body(), 128 * 1024)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&playlist).contains(".ts"));
        // A late viewer requests a genuinely different normalized output.
        // It reads replay keyframes, not another provider stream.
        input.output.max_width = 160;
        input.output.max_height = 90;
        let resized = workers
            .create(&principal, &input, "resized", 5)
            .await
            .unwrap();
        assert_ne!(resized.job_id, viewers[0].job_id);
        let resized_delivery = workers.delivery(&principal, &resized, 5).unwrap().unwrap();
        assert_eq!(resized_delivery.video_mode, "encode");
        expect_connections(&source, 1).await;
        assert_eq!(
            source.requests.load(std::sync::atomic::Ordering::SeqCst),
            opened,
            "different output plan must not open the provider again"
        );
        // Releasing the entire first output must not stop the ingest still
        // owned by the resized output.
        for viewer in &viewers {
            workers
                .sessions
                .lock()
                .unwrap()
                .release(&principal, &viewer.id, 10)
                .unwrap();
        }
        workers.reap(26).await.unwrap();
        expect_connections(&source, 1).await;
        let token = resized_delivery.url.split('/').nth(3).unwrap();
        let playlist = workers
            .media(
                &resized.id,
                token,
                "index.m3u8",
                26,
                axum::http::Method::GET,
                axum::http::HeaderMap::new(),
            )
            .await
            .unwrap();
        let playlist = axum::body::to_bytes(playlist.into_body(), 128 * 1024)
            .await
            .unwrap();
        let text = std::str::from_utf8(&playlist).unwrap();
        let mut startup = Vec::new();
        let segment_limit = if stereo_aac { 8 } else { 1 };
        for segment in text.lines().filter(|line| line.ends_with(".ts")).take(segment_limit) {
            let media = workers
                .media(
                    &resized.id,
                    token,
                    segment,
                    26,
                    axum::http::Method::GET,
                    axum::http::HeaderMap::new(),
                )
                .await
                .unwrap();
            let bytes = axum::body::to_bytes(media.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
            startup.extend_from_slice(&bytes);
        }
        assert!(!startup.is_empty());
        let decoded = root.path().join("resized.ts");
        std::fs::write(&decoded, startup).unwrap();
        let mut decode = tokio::process::Command::new(&ffmpeg);
        decode.kill_on_drop(true).args(["-v", "error", "-i"]).arg(&decoded);
        if stereo_aac {
            decode.args(["-map", "0:v:0", "-map", "0:a:0"]);
        }
        let decode = tokio::time::timeout(
            Duration::from_secs(10),
            decode.args(["-f", "null", "-"]).output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            decode.status.success(),
            "late replay output must decode after first-output teardown: {}",
            String::from_utf8_lossy(&decode.stderr)
        );
        input.namespace = "separate".into();
        let separate = workers
            .create(&principal, &input, "separate", 26)
            .await
            .unwrap();
        assert_ne!(separate.job_id, viewers[0].job_id);
        expect_connections(&source, 2).await;
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&principal, &resized.id, 26)
            .unwrap();
        workers.reap(41).await.unwrap();
        expect_connections(&source, 1).await;
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&principal, &separate.id, 41)
            .unwrap();
        workers.reap(56).await.unwrap();
        expect_connections(&source, 0).await;
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 0);
        workers.shutdown().await;
    }

    /// Read at least `limit` more bytes of a live progressive body.
    #[tokio::test]
    #[ignore = "requires real FFmpeg/ffprobe; plain-HTTP live fixture that ends each response cleanly"]
    async fn real_live_source_ending_each_response_cleanly_keeps_one_monotonic_output() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        let ffmpeg = std::env::var("PLAYBACK_TEST_FFMPEG").unwrap();
        let ffprobe = std::env::var("PLAYBACK_TEST_FFPROBE").unwrap();
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("input.ts");
        let generated = tokio::process::Command::new(&ffmpeg)
            .kill_on_drop(true)
            .args([
                "-v", "error", "-nostdin", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25",
                "-f", "lavfi", "-i", "sine=f=440:r=48000", "-t", "6", "-c:v", "libx264",
                "-threads", "2", "-preset", "ultrafast", "-g", "25", "-c:a", "aac", "-f", "mpegts",
            ])
            .arg(&input)
            .output()
            .await
            .unwrap();
        assert!(generated.status.success());
        let bytes = Arc::new(std::fs::read(&input).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/live.ts", listener.local_addr().unwrap());
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let server = {
            let (active, peak, requests) = (active.clone(), peak.clone(), requests.clone());
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else { break };
                    let (active, peak, requests, bytes) =
                        (active.clone(), peak.clone(), requests.clone(), bytes.clone());
                    tokio::spawn(async move {
                        if crate::port_probes::read_media_request(&mut socket)
                            .await
                            .is_none()
                        {
                            return;
                        }
                        requests.fetch_add(1, Ordering::SeqCst);
                        peak.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                        let _count = ConnectionCount(active);
                        let head = format!("HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len());
                        if socket.write_all(head.as_bytes()).await.is_err() {
                            return;
                        }
                        let chunks: Vec<_> = bytes.chunks(188 * 50).collect();
                        let pace = Duration::from_secs(6) / chunks.len() as u32;
                        for chunk in chunks {
                            if socket.write_all(chunk).await.is_err() {
                                return;
                            }
                            tokio::time::sleep(pace).await;
                        }
                        let _ = socket.shutdown().await;
                    });
                }
            })
        };
        let engine = PlaybackManager::new(playback_engine::Config {
            ffmpeg: ffmpeg.clone().into(),
            ffprobe: ffprobe.clone().into(),
            root: root.path().join("media"),
            max_sessions: 2,
            ttl: Duration::from_secs(120),
        });
        let credentials = Arc::new(
            Credentials::from_connection(rusqlite::Connection::open_in_memory().unwrap(), BOOTSTRAP)
                .unwrap(),
        );
        let key = credentials
            .issue(
                BOOTSTRAP,
                KeySpec {
                    label: "clean EOF fixture".into(),
                    namespaces: vec!["fixture".into()],
                    scopes: vec![Scope::Create, Scope::Read, Scope::Renew, Scope::Release],
                    quotas: Quotas { inputs: 1, outputs: 1, viewers: 2 },
                    expires_at: None,
                },
                0,
            )
            .unwrap();
        let principal = credentials.authenticate(&key.secret, 0).unwrap();
        let workers = Workers::new(engine, credentials, NetworkPolicy::loopback_fixture())
            .await
            .unwrap();
        let mut request = request(1920);
        request.input.url = url;
        let viewer = workers.create(&principal, &request, "viewer", 0).await.unwrap();
        let token = workers
            .delivery(&principal, &viewer, 1)
            .unwrap()
            .unwrap()
            .url
            .split('/')
            .nth(3)
            .unwrap()
            .to_owned();
        let fetch = |file: String| {
            let workers = &workers;
            let viewer = viewer.id.clone();
            let token = token.clone();
            async move {
                let response = workers
                    .media(&viewer, &token, &file, 1, axum::http::Method::GET, axum::http::HeaderMap::new())
                    .await
                    .ok()?;
                axum::body::to_bytes(response.into_body(), 64 * 1024 * 1024).await.ok()
            }
        };
        let mut starts: Vec<(String, f64)> = Vec::new();
        let mut gateway_peak = 0;
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            gateway_peak = gateway_peak.max(workers.engine.upstream_connections());
            workers.reap(1).await.unwrap();
            if let Some(playlist) = fetch("index.m3u8".into()).await {
                for name in String::from_utf8_lossy(&playlist)
                    .lines()
                    .filter(|line| line.ends_with(".ts"))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
                {
                    if starts.iter().any(|(seen, _)| *seen == name) {
                        continue;
                    }
                    let Some(segment) = fetch(name.clone()).await else { continue };
                    let path = root.path().join("probe-segment.ts");
                    std::fs::write(&path, &segment).unwrap();
                    let probed = tokio::process::Command::new(&ffprobe)
                        .args(["-v", "error", "-show_entries", "format=start_time", "-of", "csv=p=0"])
                        .arg(&path)
                        .output()
                        .await
                        .unwrap();
                    if let Ok(start) = String::from_utf8_lossy(&probed.stdout).trim().parse::<f64>() {
                        starts.push((name, start));
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        assert!(requests.load(Ordering::SeqCst) >= 3, "the ingest must reconnect after each clean EOF");
        assert_eq!(peak.load(Ordering::SeqCst), 1, "ingest reconnects never overlap upstream");
        assert_eq!(gateway_peak, 1, "the gateway holds one upstream connection per live channel");
        assert_eq!(
            workers.sessions.lock().unwrap().get(&principal, &viewer.id, 1).unwrap().status,
            Status::Ready
        );
        let media_seconds = starts.last().unwrap().1 - starts[0].1;
        assert!(media_seconds > 8.0, "output kept advancing past one response: {starts:?}");
        assert!(
            starts.windows(2).all(|pair| pair[1].1 > pair[0].1),
            "output timestamps stay monotonic across reconnects: {starts:?}"
        );
        workers.shutdown().await;
        server.abort();
    }

    async fn read_live(body: &mut axum::body::Body, limit: usize) -> Vec<u8> {
        use axum::body::HttpBody;
        let mut bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(20), async {
            while bytes.len() < limit {
                let frame =
                    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *body).poll_frame(cx))
                        .await
                        .expect("live body ended early")
                        .expect("live body failed");
                if let Ok(data) = frame.into_data() {
                    bytes.extend_from_slice(&data);
                }
            }
        })
        .await
        .expect("progressive body must keep flowing");
        bytes
    }

    #[tokio::test]
    #[ignore = "requires real FFmpeg/ffprobe; isolated plain-HTTP progressive live fixture"]
    async fn real_progressive_viewers_share_one_upstream_late_join_decodes_and_last_release_reaps()
    {
        check_progressive_live(ProgressiveFixture::TS).await;
    }
    #[tokio::test]
    #[ignore = "requires real FFmpeg/ffprobe; FFV1/FLAC private Matroska replay, joined"]
    async fn real_matroska_ffv1_flac_progressive_viewers_share_late_join_decodes_and_reap() {
        check_progressive_live(ProgressiveFixture::MATROSKA_FFV1).await;
    }
    #[tokio::test]
    #[ignore = "requires real FFmpeg/ffprobe; H264/FLAC private Matroska replay, joined"]
    async fn real_matroska_h264_flac_progressive_viewers_share_late_join_decodes_and_reap() {
        check_progressive_live(ProgressiveFixture::MATROSKA_H264).await;
    }
    /// One same-container progressive fixture: source codecs and container,
    /// and what the viewer must receive.
    struct ProgressiveFixture {
        video: &'static str,
        encoder: &'static str,
        audio: &'static str,
        container: &'static str,
        file: &'static str,
        content_type: &'static str,
        magic: &'static [u8],
    }
    impl ProgressiveFixture {
        const TS: Self = Self {
            video: "h264",
            encoder: "libx264",
            audio: "aac",
            container: "mpegts",
            file: "stream.ts",
            content_type: "video/mp2t",
            magic: &[0x47],
        };
        const MATROSKA_FFV1: Self = Self {
            video: "ffv1",
            encoder: "ffv1",
            audio: "flac",
            container: "matroska",
            file: "stream.mkv",
            content_type: "video/x-matroska",
            magic: &[0x1a, 0x45, 0xdf, 0xa3],
        };
        const MATROSKA_H264: Self = Self {
            video: "h264",
            encoder: "libx264",
            audio: "flac",
            container: "matroska",
            file: "stream.mkv",
            content_type: "video/x-matroska",
            magic: &[0x1a, 0x45, 0xdf, 0xa3],
        };
    }
    async fn check_progressive_live(fixture: ProgressiveFixture) {
        let ProgressiveFixture {
            video,
            encoder,
            audio,
            container,
            file,
            content_type,
            magic,
        } = fixture;
        let ffmpeg = std::env::var("PLAYBACK_TEST_FFMPEG").unwrap();
        let ffprobe = std::env::var("PLAYBACK_TEST_FFPROBE").unwrap();
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join(format!("input.{container}"));
        let output = tokio::time::timeout(
            Duration::from_secs(20),
            tokio::process::Command::new(&ffmpeg)
                .kill_on_drop(true)
                .args([
                    "-v",
                    "error",
                    "-nostdin",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=320x180:rate=25",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=48000",
                    "-t",
                    "240",
                    "-c:v",
                    encoder,
                    "-threads",
                    "2",
                    "-g",
                    "25",
                    "-c:a",
                    audio,
                    "-f",
                    container,
                ])
                .args(if encoder == "libx264" {
                    &["-preset", "ultrafast"][..]
                } else {
                    &[]
                })
                .arg(&input)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(output.status.success(), "fixture generation must succeed");
        // One continuous container: repeating a short Matroska file emits new
        // EBML headers and resets its timestamps, unlike a live source.
        let source = http_source_with_repetition(
            std::fs::read(input).unwrap(),
            Duration::from_millis(30),
            false,
        )
        .await;
        let media_root = root.path().join("media");
        let engine = PlaybackManager::new(playback_engine::Config {
            ffmpeg: ffmpeg.clone().into(),
            ffprobe: ffprobe.clone().into(),
            root: media_root.clone(),
            max_sessions: 4,
            ttl: Duration::from_secs(120),
        });
        let credentials = Arc::new(
            Credentials::from_connection(
                rusqlite::Connection::open_in_memory().unwrap(),
                BOOTSTRAP,
            )
            .unwrap(),
        );
        let spec = KeySpec {
            label: "real progressive fixture".into(),
            namespaces: vec!["fixture".into()],
            scopes: vec![Scope::Create, Scope::Read, Scope::Renew, Scope::Release],
            quotas: Quotas {
                inputs: 1,
                outputs: 3,
                viewers: 5,
            },
            expires_at: None,
        };
        let key = credentials.issue(BOOTSTRAP, spec, 0).unwrap();
        let principal = credentials.authenticate(&key.secret, 0).unwrap();
        let workers = Workers::new(engine, credentials, NetworkPolicy::loopback_fixture())
            .await
            .unwrap();
        let mut request = request(1920);
        request.input.url = source.url.clone();
        request.output.protocol = OutputProtocol::Progressive;
        request.output.video_codecs = vec![video.into()];
        request.output.audio_codecs = vec![audio.into()];

        // Decoders the client cannot use fail explicitly, never via HLS.
        let mut undecodable = request.clone();
        undecodable.output.video_codecs = vec!["hevc".into()];
        assert_eq!(
            workers
                .create(&principal, &undecodable, "undecodable", 0)
                .await
                .unwrap_err(),
            "unsupported_output"
        );

        let first = workers
            .create(&principal, &request, "first", 0)
            .await
            .unwrap();
        expect_connections(&source, 1).await;
        let opened = source.requests.load(std::sync::atomic::Ordering::SeqCst);
        let delivery = workers.delivery(&principal, &first, 0).unwrap().unwrap();
        assert_eq!(delivery.format, container);
        assert_eq!(delivery.mode, "remux");
        assert_eq!(
            (delivery.video_mode.as_str(), delivery.audio_mode.as_str()),
            ("copy", "copy")
        );
        assert!(delivery.url.ends_with(&format!("/{file}")));
        let first_token = delivery.url.split('/').nth(3).unwrap().to_owned();
        let head = workers
            .media(
                &first.id,
                &first_token,
                file,
                0,
                axum::http::Method::HEAD,
                axum::http::HeaderMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(head.headers()["content-type"], content_type);
        assert_eq!(head.headers()["accept-ranges"], "none");
        let first_body = workers
            .media(
                &first.id,
                &first_token,
                file,
                0,
                axum::http::Method::GET,
                axum::http::HeaderMap::new(),
            )
            .await
            .unwrap();
        let mut first_body = first_body.into_body();
        let first_bytes = read_live(&mut first_body, 256 * 1024).await;
        assert!(first_bytes.starts_with(magic), "fresh container headers");
        // The first viewer keeps consuming while another viewer joins.
        let first_reader = tokio::spawn(async move {
            use axum::body::HttpBody;
            // Ends when the release tears this viewer's reader down.
            while let Some(Ok(_)) =
                std::future::poll_fn(|cx| std::pin::Pin::new(&mut first_body).poll_frame(cx)).await
            {
            }
        });

        // A late viewer gets a private reader over the same ingest.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let late = workers
            .create(&principal, &request, "late", 3)
            .await
            .unwrap();
        assert_ne!(late.job_id, first.job_id);
        expect_connections(&source, 1).await;
        assert_eq!(
            source.requests.load(std::sync::atomic::Ordering::SeqCst),
            opened,
            "a progressive late join must not re-open the provider"
        );
        let late_delivery = workers.delivery(&principal, &late, 3).unwrap().unwrap();
        let late_token = late_delivery.url.split('/').nth(3).unwrap().to_owned();
        // Viewer media authorization is independent.
        assert!(workers
            .media(
                &late.id,
                &first_token,
                file,
                3,
                axum::http::Method::GET,
                axum::http::HeaderMap::new()
            )
            .await
            .is_err());
        let late_body = workers
            .media(
                &late.id,
                &late_token,
                file,
                3,
                axum::http::Method::GET,
                axum::http::HeaderMap::new(),
            )
            .await
            .unwrap();
        let mut late_body = late_body.into_body();
        let late_bytes = read_live(&mut late_body, 512 * 1024).await;
        assert!(
            !first_reader.is_finished(),
            "the first viewer keeps receiving media"
        );
        let decoded = root.path().join(format!("late.{container}"));
        std::fs::write(&decoded, &late_bytes).unwrap();
        // The late output starts at a keyframe with fresh headers and decodes.
        let probe = tokio::process::Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-read_intervals",
                "%+#1",
                "-show_entries",
                "packet=flags",
                "-show_entries",
                "stream=codec_name",
                "-of",
                "csv=p=0",
            ])
            .arg(&decoded)
            .output()
            .await
            .unwrap();
        let facts = String::from_utf8_lossy(&probe.stdout);
        assert!(
            facts.contains(video),
            "late output carries the original codec: {facts}"
        );
        assert!(
            facts.lines().any(|line| line.starts_with('K')),
            "first video packet is a keyframe: {facts}"
        );
        let decode = tokio::process::Command::new(&ffmpeg)
            .args(["-v", "error", "-xerror", "-i"])
            .arg(&decoded)
            .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"])
            .output()
            .await
            .unwrap();
        assert!(
            decode.status.success(),
            "late progressive output must decode"
        );
        // A stream is single-consumer: a second GET on one viewer is refused.
        assert!(workers
            .media(
                &late.id,
                &late_token,
                file,
                3,
                axum::http::Method::GET,
                axum::http::HeaderMap::new()
            )
            .await
            .is_err());

        // A viewer that opens its body and never reads it is evicted once its
        // bounded channel stays full, while the other viewers keep flowing.
        let stalled = workers
            .create(&principal, &request, "stalled", 4)
            .await
            .unwrap();
        let stalled_delivery = workers.delivery(&principal, &stalled, 4).unwrap().unwrap();
        let stalled_token = stalled_delivery.url.split('/').nth(3).unwrap().to_owned();
        let stalled_body = workers
            .media(
                &stalled.id,
                &stalled_token,
                file,
                4,
                axum::http::Method::GET,
                axum::http::HeaderMap::new(),
            )
            .await
            .unwrap();
        let engine_id = workers.active.lock().unwrap()[&stalled.job_id].id.clone();
        let stall = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(90), async {
            while workers.engine.heartbeat(&engine_id).await {
                read_live(&mut late_body, 8 * 1024).await;
            }
        })
        .await
        .expect("a never-read progressive viewer is evicted");
        println!(
            "{container}: never-read viewer evicted after {:?}",
            stall.elapsed()
        );
        drop(stalled_body);
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&principal, &stalled.id, 5)
            .unwrap();
        // Releasing one viewer leaves the other reader and the ingest running.
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&principal, &first.id, 5)
            .unwrap();
        workers.reap(21).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), first_reader)
            .await
            .expect("a released viewer's stream ends")
            .unwrap();
        expect_connections(&source, 1).await;
        assert!(workers
            .media_target(&late.id, &late_token, 21)
            .await
            .is_ok());
        read_live(&mut late_body, 128 * 1024).await;
        drop(late_body);
        // The last release cancels the reader, then the ingest and its storage.
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&principal, &late.id, 21)
            .unwrap();
        workers.reap(37).await.unwrap();
        expect_connections(&source, 0).await;
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 0);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut entries = std::fs::read_dir(&media_root).unwrap();
                if entries.next().is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("replay storage is reclaimed after teardown");
        workers.shutdown().await;
    }

    pub(crate) const BOOTSTRAP: &str = "gateway-worker-fixture-bootstrap-key";
    #[tokio::test]
    #[ignore = "requires real FFmpeg/ffprobe; small software-only 4K copy fixture"]
    async fn real_shared_4k_copy_keeps_declared_dimensions_without_a_quality_clamp() {
        let ffmpeg = std::env::var("PLAYBACK_TEST_FFMPEG").unwrap();
        let ffprobe = std::env::var("PLAYBACK_TEST_FFPROBE").unwrap();
        let root = tempfile::tempdir().unwrap();
        let input_file = root.path().join("input-4k.ts");
        let generated = tokio::time::timeout(
            Duration::from_secs(30),
            tokio::process::Command::new(&ffmpeg)
                .kill_on_drop(true)
                .args([
                    "-v",
                    "error",
                    "-nostdin",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=black:size=3840x2160:rate=1",
                    "-t",
                    "4",
                    "-an",
                    "-c:v",
                    "libx264",
                    "-threads",
                    "2",
                    "-preset",
                    "ultrafast",
                    "-level:v",
                    "5.1",
                    "-g",
                    "1",
                    "-bf",
                    "0",
                    "-f",
                    "mpegts",
                ])
                .arg(&input_file)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(generated.status.success());
        let source = http_source(std::fs::read(input_file).unwrap()).await;
        let engine = PlaybackManager::new(playback_engine::Config {
            ffmpeg: ffmpeg.clone().into(),
            ffprobe: ffprobe.clone().into(),
            root: root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(120),
        });
        let credentials = Arc::new(
            Credentials::from_connection(
                rusqlite::Connection::open_in_memory().unwrap(),
                BOOTSTRAP,
            )
            .unwrap(),
        );
        let key = credentials
            .issue(
                BOOTSTRAP,
                KeySpec {
                    label: "4K fixture".into(),
                    namespaces: vec!["fixture".into()],
                    scopes: vec![Scope::Create, Scope::Read, Scope::Renew, Scope::Release],
                    quotas: Quotas {
                        inputs: 1,
                        outputs: 1,
                        viewers: 2,
                    },
                    expires_at: None,
                },
                0,
            )
            .unwrap();
        let principal = credentials.authenticate(&key.secret, 0).unwrap();
        let workers = Workers::new(engine, credentials, NetworkPolicy::loopback_fixture())
            .await
            .unwrap();
        let mut input = request(3840);
        input.input.url = source.url.clone();
        let first = workers
            .create(&principal, &input, "first", 0)
            .await
            .unwrap();
        expect_connections(&source, 1).await;
        let opened = source.requests.load(std::sync::atomic::Ordering::SeqCst);
        input.output.max_width = 7680;
        input.output.max_height = 4320;
        let second = workers
            .create(&principal, &input, "headroom", 5)
            .await
            .unwrap();
        assert_eq!(first.job_id, second.job_id);
        assert_eq!(
            source.requests.load(std::sync::atomic::Ordering::SeqCst),
            opened
        );
        let delivery = workers.delivery(&principal, &second, 5).unwrap().unwrap();
        assert_eq!(delivery.video_mode, "copy");
        assert_eq!(delivery.mode, "remux");
        let token = delivery.url.split('/').nth(3).unwrap();
        let response = workers
            .media(
                &second.id,
                token,
                "index.m3u8",
                5,
                axum::http::Method::GET,
                axum::http::HeaderMap::new(),
            )
            .await
            .unwrap();
        let playlist = axum::body::to_bytes(response.into_body(), 128 * 1024)
            .await
            .unwrap();
        let segment = std::str::from_utf8(&playlist)
            .unwrap()
            .lines()
            .find(|line| line.ends_with(".ts"))
            .unwrap();
        let response = workers
            .media(
                &second.id,
                token,
                segment,
                5,
                axum::http::Method::GET,
                axum::http::HeaderMap::new(),
            )
            .await
            .unwrap();
        let sample = root.path().join("output-4k.ts");
        std::fs::write(
            &sample,
            axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let inspected = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::process::Command::new(&ffprobe)
                .kill_on_drop(true)
                .args(["-v", "error", "-show_streams", "-of", "json", "-i"])
                .arg(&sample)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(inspected.status.success());
        let facts: serde_json::Value = serde_json::from_slice(&inspected.stdout).unwrap();
        let video = facts["streams"]
            .as_array()
            .unwrap()
            .iter()
            .find(|stream| stream["codec_type"] == "video")
            .unwrap();
        assert_eq!(video["width"], 3840);
        assert_eq!(video["height"], 2160);
        let decoded = tokio::time::timeout(
            Duration::from_secs(15),
            tokio::process::Command::new(&ffmpeg)
                .kill_on_drop(true)
                .args(["-v", "error", "-threads", "2", "-i"])
                .arg(&sample)
                .args(["-frames:v", "1", "-f", "null", "-"])
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            decoded.status.success(),
            "copied 4K output must decode a frame"
        );
        for viewer in [first, second] {
            workers
                .sessions
                .lock()
                .unwrap()
                .release(&principal, &viewer.id, 10)
                .unwrap();
        }
        workers.reap(26).await.unwrap();
        expect_connections(&source, 0).await;
        workers.shutdown().await;
    }
    #[tokio::test]
    #[ignore = "requires real FFmpeg/ffprobe; isolated nonshared MPEG4 source fixture"]
    async fn real_fallback_outputs_reserve_each_physical_input_and_share_identical_jobs() {
        check_live_codec_ingest(false, false, false, None).await;
    }
    #[tokio::test]
    #[ignore = "requires real FFmpeg/ffprobe; isolated shared MPEG2 live source fixture"]
    async fn real_mpeg2_live_differing_encoded_outputs_share_ingest_and_input_quota() {
        check_live_codec_ingest(true, false, false, None).await;
    }
    #[tokio::test]
    #[ignore = "requires real FFmpeg/ffprobe; isolated FFV1/FLAC private Matroska replay"]
    async fn real_matroska_av_live_outputs_share_indices_late_join_eviction_and_reap() {
        check_live_codec_ingest(true, true, false, None).await;
    }
    #[tokio::test]
    #[ignore = "requires real FFmpeg/ffprobe; H264 copy and FLAC private replay"]
    async fn real_matroska_h264_flac_copy_and_encoded_live_outputs_share_ingest() {
        check_live_codec_ingest(true, true, true, None).await;
    }
    #[tokio::test]
    #[ignore = "requires real FFmpeg/ffprobe; configured private Matroska replay watchdog"]
    async fn real_matroska_budget_failure_holds_input_until_actual_output_teardown() {
        check_live_codec_ingest(true, true, false, Some(2 * 1024 * 1024)).await;
    }
    async fn check_live_codec_ingest(
        shared: bool,
        matroska: bool,
        copy_source: bool,
        budget: Option<u64>,
    ) {
        let ffmpeg = std::env::var("PLAYBACK_TEST_FFMPEG").unwrap();
        let ffprobe = std::env::var("PLAYBACK_TEST_FFPROBE").unwrap();
        let root = tempfile::tempdir().unwrap();
        let input_file = root.path().join(if matroska {
            "private-source.mkv"
        } else if shared {
            "mpeg2.ts"
        } else {
            "fallback.mkv"
        });
        let generated = tokio::time::timeout(
            Duration::from_secs(20),
            tokio::process::Command::new(&ffmpeg)
                .kill_on_drop(true)
                .args([
                    "-v",
                    "error",
                    "-nostdin",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=320x180:rate=25",
                ])
                .args(if matroska {
                    &[
                        "-f",
                        "lavfi",
                        "-i",
                        "sine=frequency=880:sample_rate=48000",
                        "-f",
                        "lavfi",
                        "-i",
                        "sine=frequency=440:sample_rate=48000",
                        "-map",
                        "1:a",
                        "-map",
                        "0:v",
                        "-map",
                        "2:a",
                        "-c:a",
                        "flac",
                        "-metadata:s:a:0",
                        "language=spa",
                        "-metadata:s:a:1",
                        "language=eng",
                    ][..]
                } else {
                    &[][..]
                })
                .args([
                    "-t",
                    if matroska && copy_source {
                        "180"
                    } else if matroska {
                        "40"
                    } else {
                        "8"
                    },
                    "-c:v",
                    if copy_source {
                        "libx264"
                    } else if matroska {
                        "ffv1"
                    } else if shared {
                        "mpeg2video"
                    } else {
                        "mpeg4"
                    },
                    "-threads",
                    "2",
                    "-g",
                    "25",
                    "-f",
                    if shared && !matroska {
                        "mpegts"
                    } else {
                        "matroska"
                    },
                ])
                .args(if matroska { &[][..] } else { &["-an"][..] })
                .arg(&input_file)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(generated.status.success());
        let bytes = std::fs::read(input_file).unwrap();
        let delay = if copy_source {
            Duration::from_millis((188 * 100 * 45_000u64 / bytes.len() as u64).max(1))
        } else {
            Duration::from_millis(30)
        };
        // A Matroska byte-loop repeats EBML headers and resets timestamps.
        // Keep this valid-live regression on one continuous recording; the
        // H.264 recording lasts beyond the late join and output decoding.
        let source = http_source_with_repetition(bytes, delay, !matroska).await;
        let config = playback_engine::Config {
            ffmpeg: ffmpeg.clone().into(),
            ffprobe: ffprobe.clone().into(),
            root: root.path().join("media"),
            max_sessions: 3,
            ttl: Duration::from_secs(120),
        };
        let engine = match budget {
            Some(bytes) => {
                PlaybackManager::new_with_hardware_and_replay_budget(config, None, None, bytes)
            }
            None => PlaybackManager::new(config),
        };
        let credentials = Arc::new(
            Credentials::from_connection(
                rusqlite::Connection::open_in_memory().unwrap(),
                BOOTSTRAP,
            )
            .unwrap(),
        );
        let key = credentials
            .issue(
                BOOTSTRAP,
                KeySpec {
                    label: "fallback fixture".into(),
                    namespaces: vec!["fixture".into()],
                    scopes: vec![Scope::Create, Scope::Read, Scope::Renew, Scope::Release],
                    quotas: Quotas {
                        inputs: if shared { 1 } else { 2 },
                        outputs: 3,
                        viewers: 4,
                    },
                    expires_at: None,
                },
                0,
            )
            .unwrap();
        let principal = credentials.authenticate(&key.secret, 0).unwrap();
        let workers = Workers::new(engine, credentials, NetworkPolicy::loopback_fixture())
            .await
            .unwrap();
        let mut input = request(1920);
        input.input.url = source.url.clone();
        if matroska {
            input.output.audio_track = Some(2);
        }
        let first = workers
            .create(&principal, &input, "first", 0)
            .await
            .unwrap();
        if budget.is_some() {
            let engine_id = workers.active.lock().unwrap()[&first.job_id].id.clone();
            tokio::time::timeout(Duration::from_secs(20), async {
                while workers.engine.input_running(&engine_id).await {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .expect("configured replay watchdog must terminate the actual producer");
            expect_connections(&source, 0).await;
            assert_eq!(
                workers.available(&principal, 2).unwrap().inputs,
                0,
                "ledger must retain admission while output cleanup has not run"
            );
            workers.reap(3).await.unwrap();
            assert_eq!(workers.available(&principal, 3).unwrap().inputs, 1);
            assert!(std::fs::read_dir(root.path().join("media"))
                .unwrap()
                .next()
                .is_none());
            workers.shutdown().await;
            return;
        }
        expect_connections(&source, 1).await;
        let opened = source.requests.load(std::sync::atomic::Ordering::SeqCst);
        let same = workers.create(&principal, &input, "same", 1).await.unwrap();
        assert_eq!(same.job_id, first.job_id);
        assert_eq!(
            source.requests.load(std::sync::atomic::Ordering::SeqCst),
            opened
        );
        if matroska {
            let replay = std::fs::read_dir(root.path().join("media"))
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .find(|dir| {
                    std::fs::read_to_string(dir.join("index.m3u8"))
                        .is_ok_and(|text| text.contains(".mkv"))
                })
                .unwrap();
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let manifest = std::fs::read_to_string(replay.join("index.m3u8")).unwrap();
                    let sequence = manifest
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:")
                                .and_then(|sequence| sequence.parse::<u64>().ok())
                        })
                        .unwrap_or(0);
                    if sequence >= 4 && !replay.join("segment-000000000.mkv").exists() {
                        break;
                    }
                    let engine_id = workers
                        .active
                        .lock()
                        .unwrap()
                        .get(&first.job_id)
                        .unwrap()
                        .id
                        .clone();
                    assert!(workers.engine.input_running(&engine_id).await);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .expect("private replay must evict old segments before late join");
            let count = std::fs::read_dir(&replay)
                .unwrap()
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".mkv"))
                .count();
            assert!(
                count <= 16,
                "playlist, three delete-grace segments and one open file are bounded"
            );
            let manifest = std::fs::read_to_string(replay.join("index.m3u8")).unwrap();
            let completed = manifest
                .lines()
                .find(|line| line.ends_with(".mkv"))
                .unwrap();
            let inspected = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::process::Command::new(&ffprobe)
                    .kill_on_drop(true)
                    .args([
                        "-v",
                        "error",
                        "-show_streams",
                        "-show_packets",
                        "-show_entries",
                        "stream=index,codec_name,codec_type:packet=stream_index,pts_time,dts_time",
                        "-of",
                        "json",
                        "-i",
                    ])
                    .arg(replay.join(completed))
                    .output(),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(inspected.status.success());
            let facts: serde_json::Value = serde_json::from_slice(&inspected.stdout).unwrap();
            assert_eq!(
                facts["streams"][0]["codec_name"],
                if copy_source { "h264" } else { "ffv1" }
            );
            assert_eq!(facts["streams"][1]["codec_name"], "flac");
            assert_eq!(facts["streams"][2]["codec_name"], "flac");
            let mut last = [None; 3];
            for packet in facts["packets"].as_array().unwrap() {
                let stream = packet["stream_index"].as_u64().unwrap() as usize;
                let pts = packet["pts_time"].as_str().unwrap().parse::<f64>().unwrap();
                assert!(
                    pts >= 7.9,
                    "private replay must preserve the evicted window's absolute media clock"
                );
                if let Some(dts) = packet["dts_time"]
                    .as_str()
                    .and_then(|dts| dts.parse::<f64>().ok())
                {
                    if let Some(previous) = last[stream] {
                        assert!(
                            dts >= previous,
                            "packet DTS must be monotonic per retained track"
                        );
                    }
                    last[stream] = Some(dts);
                }
            }
            assert!(last.iter().all(Option::is_some));
            assert_eq!(
                source.requests.load(std::sync::atomic::Ordering::SeqCst),
                opened
            );
        }
        input.output.max_width = 160;
        input.output.max_height = 90;
        let second = workers
            .create(&principal, &input, "second", 1)
            .await
            .unwrap();
        assert_ne!(first.job_id, second.job_id);
        expect_connections(&source, if shared { 1 } else { 2 }).await;
        if shared {
            assert_eq!(
                source.requests.load(std::sync::atomic::Ordering::SeqCst),
                opened,
                "MPEG2 differing output plans must use the already running ingest"
            );
        }
        assert_eq!(workers.available(&principal, 1).unwrap().inputs, 0);
        if shared {
            for (viewer, width, height) in [(&first, 320, 180), (&second, 160, 90)] {
                let delivery = workers.delivery(&principal, viewer, 2).unwrap().unwrap();
                assert_eq!(
                    delivery.video_mode,
                    if copy_source && width == 320 {
                        "copy"
                    } else {
                        "encode"
                    }
                );
                if matroska {
                    assert_eq!(delivery.selected_audio.as_ref().unwrap().input_index, 2);
                }
                let token = delivery.url.split('/').nth(3).unwrap();
                let playlist = workers
                    .media(
                        &viewer.id,
                        token,
                        "index.m3u8",
                        2,
                        axum::http::Method::GET,
                        axum::http::HeaderMap::new(),
                    )
                    .await
                    .unwrap();
                let playlist = axum::body::to_bytes(playlist.into_body(), 128 * 1024)
                    .await
                    .unwrap();
                let filename = std::str::from_utf8(&playlist)
                    .unwrap()
                    .lines()
                    .find(|line| line.ends_with(".ts"))
                    .unwrap();
                assert!(
                    !std::str::from_utf8(&playlist).unwrap().contains(".mkv"),
                    "private Matroska is never a public HLS format"
                );
                let segment = workers
                    .media(
                        &viewer.id,
                        token,
                        filename,
                        2,
                        axum::http::Method::GET,
                        axum::http::HeaderMap::new(),
                    )
                    .await
                    .unwrap();
                let segment = axum::body::to_bytes(segment.into_body(), 16 * 1024 * 1024)
                    .await
                    .unwrap();
                let sample = root.path().join(format!("decoded-{width}.ts"));
                std::fs::write(&sample, segment).unwrap();
                let inspected = tokio::time::timeout(
                    Duration::from_secs(10),
                    tokio::process::Command::new(&ffprobe)
                        .kill_on_drop(true)
                        .args(["-v", "error", "-show_streams", "-of", "json", "-i"])
                        .arg(&sample)
                        .output(),
                )
                .await
                .unwrap()
                .unwrap();
                assert!(inspected.status.success());
                let facts: serde_json::Value = serde_json::from_slice(&inspected.stdout).unwrap();
                assert_eq!(facts["streams"][0]["codec_name"], "h264");
                assert_eq!(facts["streams"][0]["width"], width);
                assert_eq!(facts["streams"][0]["height"], height);
                if matroska {
                    assert_eq!(facts["streams"][1]["codec_name"], "aac");
                    let start = |index: usize| {
                        facts["streams"][index]["start_time"]
                            .as_str()
                            .unwrap()
                            .parse::<f64>()
                            .unwrap()
                    };
                    assert!(
                        (start(0) - start(1)).abs() < 0.1,
                        "replayed audio/video must retain their timestamp alignment"
                    );
                    let decoded = tokio::time::timeout(
                        Duration::from_secs(10),
                        tokio::process::Command::new(&ffmpeg)
                            .kill_on_drop(true)
                            .args(["-v", "error", "-threads", "2", "-i"])
                            .arg(&sample)
                            .args([
                                "-map", "0:a:0", "-vn", "-t", "1", "-ac", "1", "-ar", "48000",
                                "-f", "f32le", "pipe:1",
                            ])
                            .output(),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                    assert!(decoded.status.success());
                    let samples: Vec<f32> = decoded
                        .stdout
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|bytes| f32::from_le_bytes(*bytes))
                        .collect();
                    assert!(samples.len() > 24000);
                    let crossings = samples
                        .windows(2)
                        .filter(|pair| pair[0].is_sign_negative() != pair[1].is_sign_negative())
                        .count();
                    let frequency = crossings as f64 * 48000.0 / (2.0 * samples.len() as f64);
                    assert!(
                        (350.0..550.0).contains(&frequency),
                        "original audio2 must remain the selected440Hz track, not audio0/880Hz"
                    );
                }
                let decoded = tokio::time::timeout(
                    Duration::from_secs(10),
                    tokio::process::Command::new(&ffmpeg)
                        .kill_on_drop(true)
                        .args(["-v", "error", "-threads", "2", "-i"])
                        .arg(&sample)
                        .args(["-frames:v", "1", "-f", "null", "-"])
                        .output(),
                )
                .await
                .unwrap()
                .unwrap();
                assert!(
                    decoded.status.success(),
                    "each differing MPEG2-derived output must decode"
                );
            }
        }
        if !shared {
            input.output.max_width = 80;
            input.output.max_height = 44;
            assert_eq!(
                workers
                    .create(&principal, &input, "third", 1)
                    .await
                    .unwrap_err(),
                "input_capacity"
            );
        }
        for viewer in [first, same] {
            workers
                .sessions
                .lock()
                .unwrap()
                .release(&principal, &viewer.id, 10)
                .unwrap();
        }
        workers.reap(26).await.unwrap();
        expect_connections(&source, 1).await;
        assert_eq!(
            workers.available(&principal, 26).unwrap().inputs,
            if shared { 0 } else { 1 }
        );
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&principal, &second.id, 26)
            .unwrap();
        workers.reap(41).await.unwrap();
        expect_connections(&source, 0).await;
        assert_eq!(
            workers.available(&principal, 41).unwrap().inputs,
            if shared { 1 } else { 2 }
        );
        workers.shutdown().await;
    }
    #[tokio::test]
    async fn global_output_pressure_reuses_then_replaces_a_released_vod_for_audio_recovery() {
        let (root, workers, mut p) = fixture(false).await;
        // The stereo policy checks for an ADTS audio PES before publishing.
        let mut packet = [0; 188];
        packet[..15].copy_from_slice(&[
            0x47, 0x41, 1, 0x10, 0, 0, 1, 0xc0, 0, 178, 0x80, 0, 0, 0xff, 0xf1,
        ]);
        std::fs::write(root.path().join("encoder.ts"), packet).unwrap();
        p.key.spec.quotas.inputs = 4;
        p.key.spec.quotas.outputs = 4;
        let mut vod = request(640);
        vod.input.live = false;
        let first = workers.create(&p, &vod, "first", 0).await.unwrap();
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&p, &first.id, 1)
            .unwrap();
        let again = workers.create(&p, &vod, "rejoin", 2).await.unwrap();
        assert_eq!(again.job_id, first.job_id, "joining costs no output slot");
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&p, &again.id, 3)
            .unwrap();
        vod.output.conversion = crate::protocol::Conversion::Audio;
        vod.output.audio_policy = Some(crate::protocol::AudioPolicy::StereoAac);
        let recovered = workers.create(&p, &vod, "recover", 4).await.unwrap();
        assert_ne!(recovered.job_id, first.job_id);
        assert_eq!(recovered.status, Status::Ready);
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 1);
        assert_eq!(workers.engine.active_count().await, 1);
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&p, &recovered.id, 5)
            .unwrap();
        vod.position_seconds = 4.3;
        let sought = workers.create(&p, &vod, "seek", 6).await.unwrap();
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&p, &sought.id, 7)
            .unwrap();
        let resumed = workers.create(&p, &vod, "resume", 8).await.unwrap();
        assert_eq!(resumed.job_id, sought.job_id);
        assert_eq!(
            std::fs::read(root.path().join("encoder.probes")).unwrap(),
            b"x"
        );
        vod.position_seconds = 4.4;
        let nearby = workers.create(&p, &vod, "nearby", 9).await.unwrap();
        assert_eq!(nearby.job_id, sought.job_id);
        let repeat = workers.create(&p, &vod, "nearby-again", 10).await.unwrap();
        assert_eq!(repeat.job_id, sought.job_id);
        assert_eq!(
            std::fs::read(root.path().join("encoder.probes")).unwrap(),
            b"xx"
        );
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn global_output_pressure_rejects_a_live_viewer_before_reclaiming_vod() {
        let (_root, workers, mut p) = fixture_with_outputs(false, 2).await;
        p.key.spec.quotas.inputs = 2;
        p.key.spec.quotas.viewers = 1;
        let mut vod = request(640);
        vod.input.live = false;
        let idle = workers.create(&p, &vod, "idle", 0).await.unwrap();
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&p, &idle.id, 1)
            .unwrap();
        vod.input.url.push_str("/active");
        let playing = workers.create(&p, &vod, "playing", 2).await.unwrap();
        assert_eq!(
            workers
                .create(&p, &request(640), "live", 3)
                .await
                .unwrap_err(),
            "viewer_capacity"
        );
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 2);
        assert_ne!(idle.job_id, playing.job_id);
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn global_output_pressure_does_not_restart_a_matching_vod_at_the_key_limit() {
        let (_root, workers, p) = fixture(false).await;
        let mut vod = request(640);
        vod.input.live = false;
        let first = workers.create(&p, &vod, "first", 0).await.unwrap();
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&p, &first.id, 1)
            .unwrap();
        let resumed = workers.create(&p, &vod, "resume", 2).await.unwrap();
        assert_eq!(first.job_id, resumed.job_id);
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&p, &resumed.id, 3)
            .unwrap();
        vod.position_seconds = 4.3;
        let sought = workers.create(&p, &vod, "seek", 4).await.unwrap();
        assert_ne!(resumed.job_id, sought.job_id);
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn global_output_pressure_preserves_an_active_viewer_and_a_prepared_seek() {
        let (_root, workers, mut p) = fixture(false).await;
        p.key.spec.quotas.inputs = 4;
        p.key.spec.quotas.outputs = 4;
        let mut vod = request(640);
        vod.input.live = false;
        let first = workers.create(&p, &vod, "first", 0).await.unwrap();
        vod.position_seconds = 4.3;
        let pending = workers.create_prepared(&p, &vod, "seek", 1).await.unwrap();
        assert_eq!(
            workers.activate(&p, &pending.id, 2).await.unwrap_err(),
            "output_capacity"
        );
        {
            let mut sessions = workers.sessions.lock().unwrap();
            assert_eq!(
                sessions.get(&p, &first.id, 2).unwrap().status,
                Status::Ready
            );
            assert_eq!(
                sessions.get(&p, &pending.id, 2).unwrap().status,
                Status::Prepared
            );
            sessions.release(&p, &first.id, 3).unwrap();
        }
        let sought = workers.activate(&p, &pending.id, 4).await.unwrap();
        assert_eq!(sought.id, pending.id);
        assert_ne!(sought.job_id, first.job_id);
        assert_eq!(sought.status, Status::Ready);
        assert_eq!(workers.engine.active_count().await, 1);
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn rapid_replacements_reclaim_released_jobs_before_the_idle_grace_elapses() {
        let (_root, workers, principal) = fixture_with_outputs(false, 2).await;
        let mut input = request(640);
        let first = workers
            .create(&principal, &input, "first", 0)
            .await
            .unwrap();
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&principal, &first.id, 1)
            .unwrap();
        input.input.url.push_str("/replacement");
        let second = workers
            .create(&principal, &input, "second", 2)
            .await
            .unwrap();
        assert_eq!(
            workers
                .sessions
                .lock()
                .unwrap()
                .get(&principal, &second.id, 2)
                .unwrap()
                .status,
            Status::Ready
        );
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&principal, &second.id, 3)
            .unwrap();
        input.input.url.push_str("/captions");
        let third = workers
            .create(&principal, &input, "third", 4)
            .await
            .unwrap();
        assert_eq!(third.status, Status::Ready);
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 1);
        workers.shutdown().await;
    }
    const HANG_GUARD: Duration = Duration::from_secs(120);
    const BEFORE_RENEWAL: Duration = Duration::from_secs(15);

    async fn eventually<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
        tokio::time::timeout(HANG_GUARD, async {
            loop {
                if let Some(found) = check() {
                    return found;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never happened: {what}"))
    }

    async fn script_ran(root: &tempfile::TempDir, count: &str) {
        eventually(count, || {
            let written = std::fs::metadata(root.path().join(count)).map_or(0, |file| file.len());
            (written > 0).then_some(())
        })
        .await
    }

    pub(crate) async fn fixture(stall: bool) -> (tempfile::TempDir, Arc<Workers>, Principal) {
        fixture_with_outputs(stall, 1).await
    }
    pub(super) async fn fixture_with_outputs(
        stall: bool,
        outputs: usize,
    ) -> (tempfile::TempDir, Arc<Workers>, Principal) {
        let root = tempfile::tempdir().unwrap();
        let probe = root.path().join("probe");
        crate::scripts::install_script(&probe, r#"#!/bin/sh
printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360,"pix_fmt":"yuv420p","profile":"High","level":31,"avg_frame_rate":"30/1","r_frame_rate":"30/1","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"format_name":"mpegts"}}'
"#);
        let encoder = root.path().join("encoder");
        let script = if stall {
            r#"#!/bin/sh
for arg do
    case "$arg" in
        *omit_endlist*)
            for last do :; done
            dir=${last%/*}
            printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n' > "$last.tmp"
            for n in 000000000 000000001 000000002; do
                printf 'fixture' > "$dir/segment-$n.ts"
                printf '#EXTINF:2,\nsegment-%s.ts\n' "$n" >> "$last.tmp"
            done
            mv "$last.tmp" "$last"
            exec sleep 30
            ;;
    esac
done
printf x >> "$0.count"
exec sleep 30
"#
        } else {
            r#"#!/bin/sh
for arg do
    if test "$arg" = framecrc && test -f "$0.ts"; then
        printf x >> "$0.probes"
        printf '#tb 0: 1/1000\n#media_type 0: video\n0, 4000, 4000, 40, 5000, 0x1234\n'
        exit 0
    fi
done
printf x >> "$0.count"
printf '%s\n' "$$" >> "$0.pids"
for arg do case "$arg" in *independent_segments*) printf '%s\n' "$*" >> "$0.ingest-args"; printf '%s' "$$" > "$0.ingest-pid" ;; esac; done
for last do :; done
dir=${last%/*}
printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n' > "$last.tmp"
for n in 000000000 000000001 000000002; do
    if test -f "$0.ts"; then cat "$0.ts"; else printf 'fixture'; fi > "$dir/segment-$n.ts"
    printf '#EXTINF:2,\nsegment-%s.ts\n' "$n" >> "$last.tmp"
done
mv "$last.tmp" "$last"
case "$*" in *independent_segments*)
    while test -e "$0" && ! test -e "$0.silent"; do
        sleep 1
        now=$(date +%s)
        cp "$dir/segment-000000002.ts" "$dir/segment-$now.ts"
        # No length: a reconnect resumes at the sum of all lengths.
        printf '#EXTINF:0,\nsegment-%s.ts\n' "$now" >> "$last"
    done ;;
esac
exec sleep 30
"#
        };
        crate::scripts::install_script(&encoder, script);
        let engine = PlaybackManager::new(playback_engine::Config {
            ffmpeg: encoder,
            ffprobe: probe,
            root: root.path().join("media"),
            max_sessions: outputs,
            ttl: Duration::from_secs(60),
        });
        let credentials = Arc::new(
            Credentials::from_connection(
                rusqlite::Connection::open_in_memory().unwrap(),
                BOOTSTRAP,
            )
            .unwrap(),
        );
        let key = credentials
            .issue(
                BOOTSTRAP,
                KeySpec {
                    label: "fixture".into(),
                    namespaces: vec!["fixture".into()],
                    scopes: vec![Scope::Create, Scope::Read, Scope::Renew, Scope::Release],
                    quotas: Quotas {
                        inputs: 1,
                        outputs: outputs as u32,
                        viewers: 5,
                    },
                    expires_at: None,
                },
                0,
            )
            .unwrap();
        let principal = credentials.authenticate(&key.secret, 0).unwrap();
        (
            root,
            Arc::new(
                Workers::new(engine, credentials, NetworkPolicy::default())
                    .await
                    .unwrap(),
            ),
            principal,
        )
    }
    pub(crate) fn request(width: u32) -> CreateSession {
        CreateSession {
            client_frame_ack: false,
            deferred: false,
            namespace: "fixture".into(),
            input: Input {
                url: "https://fixture.invalid/source".into(),
                headers: BTreeMap::new(),
                live: true,
                file_index: None,
                archive_index: None,
                expected_file_size: None,
                trackers: Vec::new(),
            },
            output: Output {
                audio_policy: None,
                conversion: crate::protocol::Conversion::Auto,
                audio_language: None,
                preferred_audio_language: None,
                preferred_subtitle_language: None,
                subtitle_mode: None,
                subtitles_off: false,
                receiver: None,
                protocol: OutputProtocol::Hls,
                video_codecs: vec!["h264".into()],
                audio_codecs: vec!["aac".into()],
                max_width: width,
                max_height: width / 16 * 9,
                audio_track: None,
                required_audio_index: None,
                subtitle_track: None,
            },
            position_seconds: 0.0,
        }
    }

    // H264/AAC in Matroska has an MPEG-TS private replay: a same-container
    // remux is impossible, so it is refused rather than converted.
    #[tokio::test]
    async fn matroska_progressive_without_a_matroska_replay_is_refused_before_any_media_job() {
        let (root, workers, p) = fixture(false).await;
        crate::scripts::install_script(&root.path().join("probe"), r#"#!/bin/sh
printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360,"pix_fmt":"yuv420p","avg_frame_rate":"25/1","r_frame_rate":"25/1","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"aac","channels":2}],"format":{"format_name":"matroska,webm"}}'
"#);
        let mut matroska = request(1920);
        matroska.output.protocol = OutputProtocol::Progressive;
        matroska.output.video_codecs = vec!["h264".into()];
        matroska.output.audio_codecs = vec!["aac".into()];
        assert_eq!(
            workers.create(&p, &matroska, "mkv", 0).await.unwrap_err(),
            "unsupported_output"
        );
        assert!(
            !root.path().join("encoder.count").exists(),
            "refused at request time: no ingest or reader is started"
        );
        assert_eq!(workers.engine.active_count().await, 0);
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 0);
        workers.engine.shutdown().await;
    }

    #[tokio::test]
    async fn opening_a_film_again_after_its_source_was_cut_starts_a_new_job() {
        let (root, workers, p) = fixture_with_outputs(false, 3).await;
        crate::scripts::install_script(&root.path().join("probe"), r#"#!/bin/sh
case "$*" in *packet=pts_time:format=size*) exit 1 ;; esac
printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360,"pix_fmt":"yuv420p","profile":"High","level":31,"avg_frame_rate":"30/1","r_frame_rate":"30/1","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"format_name":"mpegts","duration":"60"}}'
"#);
        let encoder = root.path().join("encoder");
        let script = std::fs::read_to_string(&encoder).unwrap();
        crate::scripts::install_script(&encoder, script.replace("exec sleep 30", "exit 0"));
        let mut film = request(1920);
        film.input.live = false;
        let first = workers.create(&p, &film, "first", 0).await.unwrap();
        let engine_id = workers.active.lock().unwrap()[&first.job_id].id.clone();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !workers.engine.source_cut(&engine_id).await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let again = workers.create(&p, &film, "again", 1).await.unwrap();
        assert_eq!(again.status, Status::Ready);
        assert_ne!(again.job_id, first.job_id);
        workers.reap(2).await.unwrap();
        let playing = workers.sessions.lock().unwrap().get(&p, &first.id, 2).unwrap();
        assert_eq!(playing.status, Status::Ready, "its viewer plays on");
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn five_viewers_use_one_worker_and_media_is_independently_authorized() {
        let (root, workers, p) = fixture(false).await;
        let mut viewers = Vec::new();
        for index in 0..5 {
            let viewer = workers
                .create(
                    &p,
                    &request(if index % 2 == 0 { 1920 } else { 3840 }),
                    &format!("v{index}"),
                    0,
                )
                .await
                .unwrap();
            assert_eq!(viewer.status, Status::Ready);
            viewers.push(viewer);
        }
        assert!(viewers
            .iter()
            .all(|viewer| viewer.job_id == viewers[0].job_id));
        assert_eq!(workers.engine.active_count().await, 1);
        assert_eq!(
            std::fs::read_to_string(root.path().join("encoder.count")).unwrap(),
            "xx",
            "one ingest and one output, regardless of viewer count"
        );
        let token = workers
            .sessions
            .lock()
            .unwrap()
            .issue_media(&p, &viewers[1].id, 1)
            .unwrap();
        let response = workers
            .media(
                &viewers[1].id,
                &token.token,
                "index.m3u8",
                1,
                axum::http::Method::GET,
                axum::http::HeaderMap::new(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let playlist = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(playlist.contains("segment-000000000.ts"));
        assert!(!playlist.contains("/media/") && !playlist.contains("fixture.invalid"));
        assert!(workers
            .media_target(&viewers[0].id, &token.token, 1)
            .await
            .is_err());
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&p, &viewers[0].id, 2)
            .unwrap();
        workers.reap(18).await.unwrap();
        assert!(workers
            .media_target(&viewers[1].id, &token.token, 18)
            .await
            .is_ok());
        workers.credentials.revoke(BOOTSTRAP, &p.key.id).unwrap();
        assert!(workers
            .media_target(&viewers[1].id, &token.token, 18)
            .await
            .is_err());
        workers.reap(18).await.unwrap();
        workers.reap(33).await.unwrap();
        assert_eq!(workers.engine.active_count().await, 0);
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 0);
        workers.engine.shutdown().await;
    }

    #[tokio::test]
    async fn a_crashed_shared_ingest_reconnects_in_place_without_failing_its_outputs() {
        let (root, workers, principal) = fixture_with_outputs(false, 2).await;
        let first = workers
            .create(&principal, &request(1920), "first", 0)
            .await
            .unwrap();
        let second = workers
            .create(&principal, &request(320), "second", 0)
            .await
            .unwrap();
        assert_ne!(first.job_id, second.job_id);
        assert_eq!(workers.engine.upstream_connections(), 1);
        let pid = std::fs::read_to_string(root.path().join("encoder.ingest-pid")).unwrap();
        assert!(pid.bytes().all(|byte| byte.is_ascii_digit()));
        assert!(tokio::process::Command::new("/bin/kill")
            .args(["-KILL", &pid])
            .status()
            .await
            .unwrap()
            .success());
        eventually("a second ingest", || {
            let now = std::fs::read_to_string(root.path().join("encoder.ingest-pid")).unwrap();
            (!now.is_empty() && now != pid).then_some(())
        })
        .await;
        let args = std::fs::read_to_string(root.path().join("encoder.ingest-args")).unwrap();
        let resumed = args.lines().last().unwrap();
        assert!(resumed.contains("+append_list") && resumed.contains("-output_ts_offset 6.100000"));
        assert_eq!(workers.engine.upstream_connections(), 1);
        workers.reap(1).await.unwrap();
        for viewer in [&first, &second] {
            assert_eq!(
                workers
                    .sessions
                    .lock()
                    .unwrap()
                    .get(&principal, &viewer.id, 1)
                    .unwrap()
                    .status,
                Status::Ready
            );
        }
        workers.shutdown().await;
        assert_eq!(workers.engine.upstream_connections(), 0);
    }

    #[tokio::test]
    async fn a_new_live_viewer_replaces_a_stalled_job_instead_of_joining_it() {
        let (root, workers, principal) = fixture(false).await;
        let first = workers
            .create(&principal, &request(1920), "first", 0)
            .await
            .unwrap();
        let rejoined = workers
            .create(&principal, &request(1920), "rejoined", 0)
            .await
            .unwrap();
        assert_eq!(rejoined.job_id, first.job_id);
        std::fs::write(root.path().join("encoder.silent"), "").unwrap();
        let engine_id = workers.active.lock().unwrap()[&first.job_id].id.clone();
        tokio::time::timeout(HANG_GUARD, async {
            while !workers.engine.live_output_stalled(&engine_id).await {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("a silent source must count as stalled");
        let fresh = workers
            .create(&principal, &request(1920), "fresh", 7)
            .await
            .unwrap();
        assert_ne!(fresh.job_id, first.job_id);
        assert_eq!(fresh.status, Status::Ready);
        let failed = workers
            .sessions
            .lock()
            .unwrap()
            .get(&principal, &first.id, 7)
            .unwrap();
        assert_eq!(failed.status, Status::Failed);
        assert_eq!(workers.engine.upstream_connections(), 1);
        assert_eq!(
            std::fs::read_to_string(root.path().join("encoder.ingest-args"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn failed_output_releases_its_slot_without_stopping_shared_ingest() {
        let (root, workers, principal) = fixture_with_outputs(false, 2).await;
        let first = workers
            .create(&principal, &request(1920), "first", 0)
            .await
            .unwrap();
        let second = workers
            .create(&principal, &request(320), "second", 0)
            .await
            .unwrap();
        let pids = std::fs::read_to_string(root.path().join("encoder.pids")).unwrap();
        let output_pid = pids.lines().nth(1).unwrap();
        assert!(output_pid.bytes().all(|byte| byte.is_ascii_digit()));
        assert!(tokio::process::Command::new("/bin/kill")
            .args(["-KILL", output_pid])
            .status()
            .await
            .unwrap()
            .success());
        tokio::time::timeout(HANG_GUARD, async {
            loop {
                workers.reap(1).await.unwrap();
                if workers.sessions.lock().unwrap().job_count() == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            workers
                .sessions
                .lock()
                .unwrap()
                .get(&principal, &first.id, 1)
                .unwrap()
                .status,
            Status::Failed
        );
        assert_eq!(
            workers
                .sessions
                .lock()
                .unwrap()
                .get(&principal, &second.id, 1)
                .unwrap()
                .status,
            Status::Ready
        );
        assert_eq!(workers.available(&principal, 1).unwrap().inputs, 0);
        assert_eq!(workers.available(&principal, 1).unwrap().outputs, 1);
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&principal, &second.id, 1)
            .unwrap();
        workers.reap(16).await.unwrap();
        assert_eq!(
            std::fs::read_dir(root.path().join("media"))
                .unwrap()
                .count(),
            0
        );
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn cancelling_start_reaps_the_worker_before_releasing_quota() {
        let (root, workers, p) = fixture(true).await;
        let task = {
            let workers = workers.clone();
            tokio::spawn(async move { workers.create(&p, &request(1920), "cancel", 0).await })
        };
        script_ran(&root, "encoder.count").await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 1);
        workers.reap(1).await.unwrap();
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 0);
        assert_eq!(workers.engine.active_count().await, 0);
        assert_eq!(
            std::fs::read_dir(root.path().join("media"))
                .unwrap()
                .count(),
            0
        );
        workers.engine.shutdown().await;
    }

    #[tokio::test]
    async fn a_start_in_flight_at_its_budget_is_not_reaped_or_failed() {
        let (root, workers, p) = fixture(true).await;
        let owner = p.key.id.clone();
        let task = {
            let workers = workers.clone();
            tokio::spawn(async move { workers.create(&p, &request(1920), "budget", 0).await })
        };
        script_ran(&root, "encoder.count").await;
        workers.reap(30).await.unwrap();
        assert!(workers.sessions.lock().unwrap().stopping_jobs().is_empty());
        assert_eq!(
            workers.sessions.lock().unwrap().active_owners(),
            vec![owner]
        );
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        workers.reap(31).await.unwrap();
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 0);
        workers.engine.shutdown().await;
    }

    #[tokio::test]
    async fn cancelled_activation_returns_source_preparation_cancelled_and_starts_no_job() {
        let (root, workers, p) = fixture(true).await;
        let prepared = workers
            .create_prepared(&p, &request(1920), "deferred", 0)
            .await
            .unwrap();
        assert_eq!(prepared.status, Status::Prepared);
        let activation = tokio::spawn({
            let workers = workers.clone();
            let principal = p.clone();
            let id = prepared.id.clone();
            async move { workers.activate(&principal, &id, 0).await }
        });
        script_ran(&root, "encoder.count").await;
        workers
            .cancel_preparation_in_namespace(&p, "deferred", Some("fixture"))
            .unwrap();
        assert_eq!(
            tokio::time::timeout(BEFORE_RENEWAL, activation)
                .await
                .expect("a cancelled activation must unwind promptly")
                .unwrap()
                .err(),
            Some("source_preparation_cancelled")
        );
        workers.reap(1).await.unwrap();
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 0);
        assert_eq!(workers.engine.active_count().await, 0);
        assert_eq!(
            std::fs::read_dir(root.path().join("media"))
                .unwrap()
                .count(),
            0
        );
        let viewer = workers
            .sessions
            .lock()
            .unwrap()
            .get(&p, &prepared.id, 1)
            .unwrap();
        assert_eq!(viewer.status, Status::Failed);
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn key_revocation_during_activation_ends_startup_promptly() {
        let (root, workers, p) = fixture(true).await;
        let prepared = workers
            .create_prepared(&p, &request(1920), "deferred", 0)
            .await
            .unwrap();
        let activation = tokio::spawn({
            let workers = workers.clone();
            let principal = p.clone();
            let id = prepared.id.clone();
            async move { workers.activate(&principal, &id, 0).await }
        });
        script_ran(&root, "encoder.count").await;
        workers.credentials.revoke(BOOTSTRAP, &p.key.id).unwrap();
        assert_eq!(
            tokio::time::timeout(BEFORE_RENEWAL, activation)
                .await
                .expect("an activation with a revoked key must unwind promptly")
                .unwrap()
                .err(),
            Some("unauthorized")
        );
        workers.reap(1).await.unwrap();
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 0);
        assert_eq!(workers.engine.active_count().await, 0);
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn a_concurrent_second_activation_is_refused_before_inspecting_the_source() {
        let (root, workers, p) = fixture(false).await;
        crate::scripts::install_script(&root.path().join("probe"), r#"#!/bin/sh
printf x >> "$0.count"
while test -e "$0" && ! test -e "$0.go"; do sleep 0.05; done
printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360,"pix_fmt":"yuv420p","profile":"High","level":31,"avg_frame_rate":"30/1","r_frame_rate":"30/1","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"format_name":"mpegts"}}'
"#);
        let prepared = workers
            .create_prepared(&p, &request(1920), "deferred", 0)
            .await
            .unwrap();
        let first = tokio::spawn({
            let workers = workers.clone();
            let principal = p.clone();
            let id = prepared.id.clone();
            async move { workers.activate(&principal, &id, 0).await }
        });
        script_ran(&root, "probe.count").await;
        assert_eq!(
            workers.activate(&p, &prepared.id, 0).await.err(),
            Some("session_not_found")
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("probe.count")).unwrap(),
            "x",
            "a refused activation must not inspect the source"
        );
        std::fs::write(root.path().join("probe.go"), "").unwrap();
        let activated = tokio::time::timeout(HANG_GUARD, first)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(activated.status, Status::Ready);
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&p, &activated.id, 2)
            .unwrap();
        workers.reap(18).await.unwrap();
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 0);
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn a_start_that_misses_its_budget_reports_startup_timeout() {
        let (root, workers, p) = fixture(true).await;
        let start = {
            let workers = workers.clone();
            tokio::spawn(async move { workers.create(&p, &request(1920), "slow", 0).await })
        };
        script_ran(&root, "encoder.count").await;
        tokio::time::pause();
        let outcome = start.await.unwrap();
        tokio::time::resume();
        assert_eq!(outcome.unwrap_err(), "startup_timeout");
        assert_eq!(workers.sessions.lock().unwrap().stopping_jobs().len(), 1);
        workers.engine.shutdown().await;
    }

    struct FakeEngine {
        stop_hang: Arc<Mutex<HashMap<String, usize>>>,
        engine: Arc<PlaybackManager>,
    }

    impl super::EngineTeardown for FakeEngine {
        fn stop(
            &self,
            id: &str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
            let hang = match self.stop_hang.lock().unwrap().get_mut(id) {
                Some(asked) => {
                    *asked += 1;
                    true
                }
                None => false,
            };
            let id = id.to_owned();
            Box::pin(async move {
                if hang {
                    std::future::pending::<()>().await;
                }
                self.engine.stop(&id).await
            })
        }
        fn settle_cancelled_inputs(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async {})
        }
    }

    async fn fixture_with_fake_teardown(
        outputs: usize,
    ) -> (
        tempfile::TempDir,
        Arc<Workers>,
        Principal,
        Arc<Mutex<HashMap<String, usize>>>,
    ) {
        let root = tempfile::tempdir().unwrap();
        let probe = root.path().join("probe");
        crate::scripts::install_script(&probe, r#"#!/bin/sh
printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360,"pix_fmt":"yuv420p","profile":"High","level":31,"avg_frame_rate":"30/1","r_frame_rate":"30/1","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"format_name":"mpegts"}}'
"#);
        let encoder = root.path().join("encoder");
        crate::scripts::install_script(&encoder, r#"#!/bin/sh
printf x >> "$0.count"
printf '%s\n' "$$" >> "$0.pids"
for arg do case "$arg" in *independent_segments*) printf '%s' "$$" > "$0.ingest-pid" ;; esac; done
for last do :; done
dir=${last%/*}
printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n' > "$last.tmp"
for n in 000000000 000000001 000000002; do
    printf 'fixture' > "$dir/segment-$n.ts"
    printf '#EXTINF:2,\nsegment-%s.ts\n' "$n" >> "$last.tmp"
done
mv "$last.tmp" "$last"
exec sleep 30
"#);
        let engine = PlaybackManager::new(playback_engine::Config {
            ffmpeg: encoder,
            ffprobe: probe,
            root: root.path().join("media"),
            max_sessions: outputs,
            ttl: Duration::from_secs(60),
        });
        let credentials = Arc::new(
            Credentials::from_connection(
                rusqlite::Connection::open_in_memory().unwrap(),
                BOOTSTRAP,
            )
            .unwrap(),
        );
        let key = credentials
            .issue(
                BOOTSTRAP,
                KeySpec {
                    label: "fixture".into(),
                    namespaces: vec!["fixture".into()],
                    scopes: vec![Scope::Create, Scope::Read, Scope::Renew, Scope::Release],
                    quotas: Quotas {
                        inputs: 1,
                        outputs: outputs as u32,
                        viewers: 5,
                    },
                    expires_at: None,
                },
                0,
            )
            .unwrap();
        let principal = credentials.authenticate(&key.secret, 0).unwrap();
        let stop_hang = Arc::new(Mutex::new(HashMap::new()));
        let teardown = Arc::new(FakeEngine {
            stop_hang: stop_hang.clone(),
            engine: engine.clone(),
        });
        let workers = Arc::new(
            Workers::new_with_teardown(engine, teardown, credentials, NetworkPolicy::default())
                .await
                .unwrap(),
        );
        (root, workers, principal, stop_hang)
    }

    #[tokio::test]
    async fn global_output_pressure_leaves_an_unrelated_stuck_stop_to_the_reaper() {
        let (_root, workers, mut principal, hang) = fixture_with_fake_teardown(2).await;
        principal.key.spec.quotas.inputs = 4;
        principal.key.spec.quotas.outputs = 4;
        let mut vod = request(640);
        vod.input.live = false;
        let stuck = workers.create(&principal, &vod, "stuck", 0).await.unwrap();
        vod.input.url.push_str("/idle");
        let idle = workers.create(&principal, &vod, "idle", 0).await.unwrap();
        let stuck_engine = workers.active.lock().unwrap()[&stuck.job_id].id.clone();
        hang.lock().unwrap().insert(stuck_engine.clone(), 0);
        {
            let mut sessions = workers.sessions.lock().unwrap();
            sessions.fail(&stuck.job_id, Failure::ProcessingFailed, 1);
            sessions.release(&principal, &idle.id, 1).unwrap();
        }
        vod.input.url.push_str("/replacement");
        let started = workers.create(&principal, &vod, "replacement", 2).await;
        let asked = hang.lock().unwrap().remove(&stuck_engine);
        assert_eq!(started.unwrap().status, Status::Ready);
        assert_eq!(asked, Some(0), "the start must leave the stuck stop alone");
        assert_eq!(workers.pending_teardowns(), 1);
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn a_stuck_stop_keeps_the_job_active_and_retries_it_on_the_next_tick() {
        let (_root, workers, principal, stop_hang) = fixture_with_fake_teardown(1).await;
        let viewer = workers
            .create(&principal, &request(1920), "stuck", 0)
            .await
            .unwrap();
        let job = viewer.job_id.clone();
        let engine_id = workers.active.lock().unwrap()[&job].id.clone();
        workers
            .sessions
            .lock()
            .unwrap()
            .fail(&job, Failure::ProcessingFailed, 0);
        stop_hang.lock().unwrap().insert(engine_id.clone(), 0);
        assert_eq!(workers.reap(1).await, Err("cleanup_pending"));
        assert!(workers.active.lock().unwrap().contains_key(&job));
        assert!(workers.sessions.lock().unwrap().stopping_jobs().contains(&job));
        stop_hang.lock().unwrap().remove(&engine_id);
        workers.reap(1).await.unwrap();
        assert!(workers.active.lock().unwrap().is_empty());
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 0);
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn one_stuck_stop_does_not_skip_other_jobs_teardown() {
        let (_root, workers, principal, stop_hang) = fixture_with_fake_teardown(2).await;
        let first = workers
            .create(&principal, &request(1920), "first", 0)
            .await
            .unwrap();
        let second = workers
            .create(&principal, &request(320), "second", 0)
            .await
            .unwrap();
        assert_ne!(first.job_id, second.job_id);
        let first_job = first.job_id.clone();
        let second_job = second.job_id.clone();
        let first_engine = workers.active.lock().unwrap()[&first_job].id.clone();
        for job in [&first_job, &second_job] {
            workers
                .sessions
                .lock()
                .unwrap()
                .fail(job, Failure::ProcessingFailed, 0);
        }
        stop_hang.lock().unwrap().insert(first_engine, 0);
        assert_eq!(workers.reap(1).await, Err("cleanup_pending"));
        assert!(workers.active.lock().unwrap().contains_key(&first_job));
        assert!(!workers.active.lock().unwrap().contains_key(&second_job));
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 1);
        assert!(workers.sessions.lock().unwrap().stopping_jobs().contains(&first_job));
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn a_stuck_teardown_does_not_flip_admission_or_hide_the_pending_count() {
        let (_root, workers, principal, stop_hang) = fixture_with_fake_teardown(2).await;
        let viewer = workers
            .create(&principal, &request(1920), "stuck", 0)
            .await
            .unwrap();
        let job = viewer.job_id.clone();
        let engine_id = workers.active.lock().unwrap()[&job].id.clone();
        workers
            .sessions
            .lock()
            .unwrap()
            .fail(&job, Failure::ProcessingFailed, 0);
        stop_hang.lock().unwrap().insert(engine_id, 0);
        assert_eq!(workers.reap(1).await, Err("cleanup_pending"));
        assert!(workers.can_admit());
        assert_eq!(workers.pending_teardowns(), 1);
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn live_start_uses_one_upstream_connection_and_reuses_ingest_facts_across_joiners() {
        let (root, workers, principal) = fixture_with_outputs(false, 2).await;
        crate::scripts::install_script(
            &root.path().join("probe"),
            r#"#!/bin/sh
prev=""
for arg do
    if [ "$prev" = "-i" ]; then
        printf '%s\n' "$arg" >> "$0.inputs"
    fi
    prev="$arg"
done
printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360,"pix_fmt":"yuv420p","profile":"High","level":31,"avg_frame_rate":"30/1","r_frame_rate":"30/1","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2,"tags":{"language":"eng"}}],"format":{"format_name":"mpegts"}}'
"#,
        );
        let req = request(1920);
        let first = workers
            .create(&principal, &req, "first", 0)
            .await
            .unwrap();
        assert_eq!(workers.engine.upstream_connections(), 1);
        assert_eq!(
            workers.engine.source_upstream_connections(&req.input.url),
            1
        );
        let joined = workers
            .create(&principal, &request(3840), "joined", 0)
            .await
            .unwrap();
        assert_eq!(joined.job_id, first.job_id);
        let resized = workers
            .create(&principal, &request(320), "resized", 0)
            .await
            .unwrap();
        assert_ne!(resized.job_id, first.job_id);
        assert_eq!(workers.engine.upstream_connections(), 1);
        assert_eq!(
            workers.engine.source_upstream_connections(&req.input.url),
            1
        );
        let inputs = std::fs::read_to_string(root.path().join("probe.inputs")).unwrap();
        let lines: Vec<_> = inputs.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].starts_with("http"));
        assert_eq!(lines[0], "pipe:0");
        assert_eq!(
            std::fs::read_to_string(root.path().join("encoder.count")).unwrap(),
            "xxx"
        );
        let first_delivery = workers.delivery(&principal, &first, 1).unwrap().unwrap();
        assert_eq!(first_delivery.video_mode, "copy");
        assert_eq!(first_delivery.audio_tracks.len(), 1);
        assert_eq!(first_delivery.selected_audio.unwrap().input_index, 1);
        let resized_delivery = workers.delivery(&principal, &resized, 1).unwrap().unwrap();
        assert_eq!(resized_delivery.video_mode, "encode");
        assert_eq!(resized_delivery.audio_tracks.len(), 1);
        for viewer in [&first, &joined, &resized] {
            workers
                .sessions
                .lock()
                .unwrap()
                .release(&principal, &viewer.id, 2)
                .unwrap();
        }
        workers.reap(3).await.unwrap();
        assert_eq!(workers.engine.upstream_connections(), 0);
        assert_eq!(
            workers.engine.source_upstream_connections(&req.input.url),
            0
        );
        assert_eq!(
            std::fs::read_dir(root.path().join("media"))
                .unwrap()
                .count(),
            0
        );
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn failed_live_ingest_before_first_segment_cleans_up_without_separate_probe() {
        let (root, workers, principal) = fixture(false).await;
        crate::scripts::install_script(
            &root.path().join("probe"),
            "#!/bin/sh\nprintf x >> \"$0.count\"\nexit 1\n",
        );
        crate::scripts::install_script(
            &root.path().join("encoder"),
            "#!/bin/sh\nprintf 'HTTP error 503 Service Unavailable\\n' >&2\nexit 1\n",
        );
        let req = request(1920);
        assert_eq!(
            workers.create(&principal, &req, "fail", 0).await.unwrap_err(),
            "source_preparation_failed"
        );
        assert!(!root.path().join("probe.count").exists());
        assert_eq!(workers.engine.upstream_connections(), 0);
        assert_eq!(
            workers.engine.source_upstream_connections(&req.input.url),
            0
        );
        assert_eq!(workers.sessions.lock().unwrap().job_count(), 0);
        assert_eq!(
            std::fs::read_dir(root.path().join("media"))
                .unwrap()
                .count(),
            0
        );
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn native_mp4_accepts_hevc_hdr_and_eac3_direct_plan() {
        use axum::{body::Body, http::{HeaderMap, Response}, routing::get, Router};

        let mut bytes = vec![0x00u8; 4096];
        bytes[..24].copy_from_slice(b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom");
        let body = Arc::new(bytes);
        let router = Router::new().route(
            "/movie.mp4",
            get({
                let body = body.clone();
                move |headers: HeaderMap| {
                    let body = body.clone();
                    async move {
                        let range = headers
                            .get("range")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|v| v.strip_prefix("bytes="));
                        if let Some((start, end)) = range.and_then(|r| r.split_once('-')) {
                            let start: usize = start.parse().unwrap_or(0);
                            let end: usize = end
                                .parse()
                                .unwrap_or(body.len() - 1)
                                .min(body.len() - 1);
                            return Response::builder()
                                .status(206)
                                .header("accept-ranges", "bytes")
                                .header("content-type", "video/mp4")
                                .header(
                                    "content-range",
                                    format!("bytes {start}-{end}/{}", body.len()),
                                )
                                .body(Body::from(body[start..=end].to_vec()))
                                .unwrap();
                        }
                        Response::builder()
                            .status(200)
                            .header("accept-ranges", "bytes")
                            .header("content-type", "video/mp4")
                            .header("content-length", body.len())
                            .body(Body::from((*body).clone()))
                            .unwrap()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/movie.mp4", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let root = tempfile::tempdir().unwrap();
        let probe = root.path().join("probe");
        crate::scripts::install_script(
            &probe,
            r#"#!/bin/sh
printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc","width":3840,"height":2160,"pix_fmt":"yuv420p10le","profile":"Main 10","level":153,"color_transfer":"smpte2084","avg_frame_rate":"24000/1001","r_frame_rate":"24000/1001","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"eac3","channels":6,"tags":{"language":"eng"}}],"format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2","duration":"180.0"}}'
"#,
        );
        let encoder = root.path().join("encoder");
        crate::scripts::install_script(&encoder, "#!/bin/sh\nprintf x >> \"$0.count\"\nexit 1\n");
        let engine = PlaybackManager::new(playback_engine::Config {
            ffmpeg: encoder,
            ffprobe: probe,
            root: root.path().join("media"),
            max_sessions: 1,
            ttl: Duration::from_secs(60),
        });
        let credentials = Arc::new(
            Credentials::from_connection(
                rusqlite::Connection::open_in_memory().unwrap(),
                BOOTSTRAP,
            )
            .unwrap(),
        );
        let key = credentials
            .issue(
                BOOTSTRAP,
                KeySpec {
                    label: "native-mp4".into(),
                    namespaces: vec!["fixture".into()],
                    scopes: vec![Scope::Create, Scope::Read, Scope::Renew, Scope::Release],
                    quotas: Quotas {
                        inputs: 1,
                        outputs: 1,
                        viewers: 2,
                    },
                    expires_at: None,
                },
                0,
            )
            .unwrap();
        let principal = credentials.authenticate(&key.secret, 0).unwrap();
        let workers = Workers::new(engine, credentials, NetworkPolicy::loopback_fixture())
            .await
            .unwrap();

        let mut req = request(3840);
        req.input.live = false;
        req.input.url = url;
        req.output.protocol = OutputProtocol::NativeMp4;
        req.output.max_width = 3840;
        req.output.max_height = 2160;
        req.output.video_codecs = vec!["h264".into(), "hevc".into()];
        req.output.audio_codecs = vec!["aac".into(), "ac3".into(), "eac3".into()];
        req.output.receiver = Some(crate::protocol::Receiver {
            ten_bit: true,
            hdr: true,
            video: vec![crate::protocol::ReceiverVideo {
                codec: "hevc".into(),
                max_width: Some(3840),
                max_height: 2160,
                ten_bit: true,
                hdr: true,
                hdr_formats: vec!["hdr10".into(), "hlg".into()],
                max_level: Some(153),
            }],
            demuxed_audio: false,
            hls_ts_only: false,
            eac3_channels: None,
        });

        let viewer = workers
            .create(&principal, &req, "native-hevc-eac3", 0)
            .await
            .unwrap();
        assert_eq!(viewer.status, Status::Ready);
        let delivery = workers.delivery(&principal, &viewer, 0).unwrap().unwrap();
        assert_eq!(delivery.mode, "direct");
        assert_eq!(delivery.format, "mp4");
        assert_eq!(delivery.video_mode, "copy");
        assert_eq!(delivery.audio_mode, "copy");
        assert!(
            !root.path().join("encoder.count").exists(),
            "NativeMp4 HEVC+EAC3 proxy must not spawn FFmpeg"
        );
        workers.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn a_poisoned_session_store_denies_admission() {
        let (_root, workers, _principal) = fixture(false).await;
        let sessions = workers.sessions.clone();
        let handle = std::thread::spawn(move || {
            let _guard = sessions.lock().unwrap();
            panic!("poison the session store");
        });
        assert!(handle.join().is_err());
        assert!(!workers.can_admit());
        workers.shutdown().await;
    }
}
