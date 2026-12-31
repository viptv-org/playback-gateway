//! Atomic lifecycle bookkeeping. Engine work happens outside this lock; stopping
//! jobs retain their admission reservation until the engine confirms teardown.
use crate::{
    credentials::{hash, random_hex, Credentials, Principal, Scope},
    protocol::{CreateSession, IDLE_GRACE_SECONDS, VIEWER_LEASE_SECONDS},
};
use serde::Serialize;
mod captions;
mod subtitle_sync;
use std::collections::{BTreeMap, BTreeSet};

const COPY_REJECTION_SECONDS: u64 = 300;
const MAX_REJECTED_COPIES: usize = 1024;

/// Use the engine's inspected plan, never a parallel control-layer approximation.
pub use playback_engine::OutputPlan as ExecutionPlan;

/// Progressive same-container remux: one private reader per viewer over the
/// shared live ingest. Such outputs are never joined by another viewer.
pub fn single_consumer(plan: &ExecutionPlan) -> bool {
    plan.segmentation == "progressive"
        && plan.shared_ingest
        && !plan.shareable
        && matches!(plan.format.as_str(), "mpegts" | "matroska")
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Prepared,
    Starting,
    Ready,
    Failed,
    Released,
    Expired,
}
fn alive(status: Status, expires_at: u64, now: u64) -> bool {
    expires_at > now && matches!(status, Status::Prepared | Status::Starting | Status::Ready)
}
#[derive(Clone, Debug, Serialize)]
pub struct Viewer {
    pub id: String,
    pub job_id: String,
    pub status: Status,
    pub expires_at: u64,
    pub error_code: Option<String>,
}
#[derive(Clone, Debug)]
pub struct Reservation {
    pub viewer: Viewer,
    pub start_job: bool,
    pub(crate) stopped_idle: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobState {
    Starting,
    Ready,
    Stopping,
}
struct Job {
    id: String,
    input: String,
    source: [u8; 32],
    fingerprint: String,
    state: JobState,
    created: u64,
    startup_seconds: u64,
    idle_since: Option<u64>,
    viewers: BTreeSet<String>,
    reservations: BTreeSet<String>,
    plan: ExecutionPlan,
    live: bool,
    source_cut: bool,
}
impl Job {
    fn encodes_video(&self) -> bool {
        self.plan.video_mode == "encode"
    }

    fn idle_vod(&self) -> bool {
        !self.live
            && self.state == JobState::Ready
            && self.viewers.is_empty()
            && self.idle_since.is_some()
    }
}
struct OwnedViewer {
    view: Viewer,
    was_ready: bool,
    owner: String,
    request: Option<CreateSession>,
    request_hash: [u8; 32],
    recovery: Option<VideoRecovery>,
    client_frame_ack: bool,
    namespace: String,
    idempotency: String,
    media_hash: Option<[u8; 32]>,
    media_token: Option<String>,
    captions: BTreeMap<String, std::sync::Arc<str>>,
    subtitle_sync: Option<crate::subtitle_sync::Entry>,
}

struct VideoRecovery {
    position_micros: u64,
    width: u32,
    height: u32,
}

impl VideoRecovery {
    fn for_copy(request: &CreateSession, plan: &ExecutionPlan) -> Option<Self> {
        if request.input.live
            || request.output.conversion != crate::protocol::Conversion::Auto
            || plan.video_mode != "copy"
            || plan.format != "hls"
            || plan.mode == "direct"
        {
            return None;
        }
        let (width, height) = request.output.capabilities().h264_encode_bounds()?;
        Some(Self {
            position_micros: (request.position_seconds * 1_000_000.0).round() as u64,
            width,
            height,
        })
    }

    fn accepts(&self, plan: &ExecutionPlan) -> bool {
        self.position_micros == plan.position_micros
            && plan.width <= self.width
            && plan.height <= self.height
    }
}

pub(crate) enum VideoRetry {
    Joined,
    Start,
    Reclaim(Vec<String>),
}

/// Returned only on issuance. Never include this capability in logs or a
/// control-plane session representation. Rotation invalidates the previous one.
#[derive(Serialize)]
pub struct MediaCredential {
    pub token: String,
}
impl std::fmt::Debug for MediaCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MediaCredential(<redacted>)")
    }
}

/// Allowlisted public failures, never raw engine diagnostics or upstream URLs.
#[derive(Clone, Copy, Debug)]
pub enum Failure {
    SourceUnavailable,
    SourcePreparationFailed,
    SourceConnectionLimit,
    UnsupportedMedia,
    UnsupportedOutput,
    CompatibleDeliveryRequired,
    InputCapacity,
    OutputCapacity,
    EncoderCapacity,
    ProcessingFailed,
    StartupTimeout,
}
impl Failure {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::SourceUnavailable => "source_unavailable",
            Self::SourcePreparationFailed => "source_preparation_failed",
            Self::SourceConnectionLimit => "source_connection_limit",
            Self::UnsupportedMedia => "unsupported_media",
            Self::UnsupportedOutput => "unsupported_output",
            Self::CompatibleDeliveryRequired => "compatible_delivery_required",
            Self::InputCapacity => "input_capacity",
            Self::OutputCapacity => "output_capacity",
            Self::EncoderCapacity => "encoder_capacity",
            Self::ProcessingFailed => "processing_failed",
            Self::StartupTimeout => "startup_timeout",
        }
    }
    fn from_code(code: &str) -> Option<Self> {
        [
            Self::SourceUnavailable,
            Self::SourcePreparationFailed,
            Self::SourceConnectionLimit,
            Self::UnsupportedMedia,
            Self::UnsupportedOutput,
            Self::CompatibleDeliveryRequired,
            Self::InputCapacity,
            Self::OutputCapacity,
            Self::EncoderCapacity,
            Self::ProcessingFailed,
            Self::StartupTimeout,
        ]
        .into_iter()
        .find(|failure| failure.code() == code)
    }
}

struct OutputAdmission {
    input: String,
    fingerprint: String,
    request_hash: [u8; 32],
    key_refusal: Option<&'static str>,
    full: bool,
    encoder_full: bool,
}

impl OutputAdmission {
    fn refusal(&self) -> Option<&'static str> {
        self.key_refusal
            .or(self.encoder_full.then_some("encoder_capacity"))
            .or(self.full.then_some("output_capacity"))
    }
}

pub struct Sessions {
    jobs: BTreeMap<String, Job>,
    incompatible_copies: BTreeMap<String, u64>,
    viewers: BTreeMap<String, OwnedViewer>,
    preparing: BTreeMap<String, PendingSource>,
    idle_grace: u64,
    max_records: usize,
    max_outputs: usize,
    max_video_encodes: Option<usize>,
}
struct PendingSource {
    owner: String,
    source: [u8; 32],
    request: [u8; 32],
}
impl Default for Sessions {
    fn default() -> Self {
        Self {
            jobs: BTreeMap::new(),
            incompatible_copies: BTreeMap::new(),
            viewers: BTreeMap::new(),
            preparing: BTreeMap::new(),
            idle_grace: IDLE_GRACE_SECONDS,
            max_records: 16384,
            max_outputs: usize::MAX,
            max_video_encodes: None,
        }
    }
}
impl Sessions {
    pub(crate) fn with_output_limit(max_outputs: usize) -> Self {
        Self {
            max_outputs,
            ..Self::default()
        }
    }

    pub fn limit_video_encodes(&mut self, limit: Option<usize>) {
        self.max_video_encodes = limit;
    }
    fn encoders_full(&self) -> bool {
        self.max_video_encodes.is_some_and(|limit| {
            self.jobs.values().filter(|job| job.encodes_video()).count() >= limit
        })
    }
    /// Reject a new opt-in transport before it allocates cache or contacts peers.
    /// Existing source preparations may still join when their input slot is full.
    pub fn check_source_admission(
        &self,
        principal: &Principal,
        request: &CreateSession,
        now: u64,
    ) -> Result<(), &'static str> {
        let available = self.available(principal, now);
        if available.viewers == 0 {
            return Err("viewer_capacity");
        }
        let existing = self.jobs.values().any(|job| {
            job.source == source_identity(request)
                && job.reservations.contains(&principal.key.id)
                && job.state != JobState::Stopping
        }) || self.preparing.values().any(|pending| {
            pending.owner == principal.key.id && pending.source == source_identity(request)
        });
        if !existing && available.inputs == 0 {
            return Err("input_capacity");
        }
        if !existing && available.outputs == 0 {
            return Err("output_capacity");
        }
        Ok(())
    }
    pub fn begin_source_preparation(
        &mut self,
        principal: &Principal,
        request: &CreateSession,
        now: u64,
    ) -> Result<String, &'static str> {
        self.check_source_admission(principal, request, now)?;
        if self.preparing.len() >= 1024 {
            return Err("input_capacity");
        }
        let id = random_hex(16);
        self.preparing.insert(
            id.clone(),
            PendingSource {
                owner: principal.key.id.clone(),
                source: source_identity(request),
                request: request_digest(request)?,
            },
        );
        Ok(id)
    }
    pub fn finish_source_preparation(&mut self, id: &str) {
        self.preparing.remove(id);
    }
    pub fn reserve_prepared_source(
        &mut self,
        pending: &str,
        principal: &Principal,
        request: &CreateSession,
        plan: &ExecutionPlan,
        idempotency: &str,
        now: u64,
    ) -> Result<Reservation, &'static str> {
        let record = self
            .preparing
            .remove(pending)
            .ok_or("input_cleanup_pending")?;
        let result = self.reserve(principal, request, plan, idempotency, now);
        if result.is_err() {
            self.preparing.insert(pending.to_owned(), record);
        }
        result
    }
    fn pending_counts(&self, principal: &Principal) -> (u32, u32, u32) {
        let pending: Vec<_> = self
            .preparing
            .values()
            .filter(|pending| pending.owner == principal.key.id)
            .collect();
        let active_sources: BTreeSet<_> = self
            .jobs
            .values()
            .filter(|job| job.reservations.contains(&principal.key.id))
            .map(|job| job.source)
            .collect();
        let active_requests: BTreeSet<_> = self
            .viewers
            .values()
            .filter(|viewer| {
                viewer.owner == principal.key.id
                    && matches!(viewer.view.status, Status::Starting | Status::Ready)
            })
            .map(|viewer| viewer.request_hash)
            .collect();
        let inputs = pending
            .iter()
            .filter(|pending| !active_sources.contains(&pending.source))
            .map(|pending| pending.source)
            .collect::<BTreeSet<_>>()
            .len() as u32;
        let outputs = pending
            .iter()
            .filter(|pending| !active_requests.contains(&pending.request))
            .map(|pending| pending.request)
            .collect::<BTreeSet<_>>()
            .len() as u32;
        (inputs, outputs, pending.len() as u32)
    }
    /// Per-key admission hints; stopping jobs stay charged until teardown.
    pub fn available(&self, principal: &Principal, now: u64) -> crate::credentials::Quotas {
        let jobs: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.reservations.contains(&principal.key.id))
            .collect();
        let inputs = jobs
            .iter()
            .map(|job| job.input.as_str())
            .collect::<BTreeSet<_>>()
            .len() as u32;
        let viewers = self
            .viewers
            .values()
            .filter(|viewer| {
                viewer.owner == principal.key.id
                    && alive(viewer.view.status, viewer.view.expires_at, now)
            })
            .count() as u32;
        let (pending_inputs, pending_outputs, pending_viewers) = self.pending_counts(principal);
        crate::credentials::Quotas {
            inputs: principal
                .key
                .spec
                .quotas
                .inputs
                .saturating_sub(inputs.saturating_add(pending_inputs)),
            outputs: principal
                .key
                .spec
                .quotas
                .outputs
                .saturating_sub((jobs.len() as u32).saturating_add(pending_outputs)),
            viewers: principal
                .key
                .spec
                .quotas
                .viewers
                .saturating_sub(viewers.saturating_add(pending_viewers)),
        }
    }
    /// Cache reuse must not prevent the next explicit seek/track replacement.
    /// Reclaim only this key's fully released jobs under admission pressure;
    /// stopping jobs remain charged until the worker confirms physical teardown.
    pub fn reclaim_idle_for_admission(&mut self, principal: &Principal, now: u64) -> bool {
        let available = self.available(principal, now);
        if available.inputs > 0 && available.outputs > 0 && !self.encoders_full() {
            return false;
        }
        let mut reclaimed = false;
        for job in self.jobs.values_mut() {
            if job.reservations.contains(&principal.key.id)
                && job.viewers.is_empty()
                && job.idle_since.is_some()
                && job.state == JobState::Ready
            {
                job.state = JobState::Stopping;
                reclaimed = true;
            }
        }
        reclaimed
    }
    pub fn reclaim_idle_vod_for_capacity(
        &mut self,
        principal: &Principal,
        request: &CreateSession,
        now: u64,
    ) -> bool {
        !self.reclaim_for_source(principal, request, now).is_empty()
    }

    pub(crate) fn reclaim_for_source(
        &mut self,
        principal: &Principal,
        request: &CreateSession,
        now: u64,
    ) -> Vec<String> {
        match self.check_source_admission(principal, request, now) {
            Err("input_capacity" | "output_capacity") => self.stop_idle_vod(principal, true, false),
            _ => Vec::new(),
        }
    }

    pub(crate) fn reclaim_for_output(
        &mut self,
        principal: &Principal,
        request: &CreateSession,
        plan: &ExecutionPlan,
        now: u64,
        pending_id: Option<&str>,
        activating: bool,
    ) -> Result<Vec<String>, &'static str> {
        if !self.jobs.values().any(Job::idle_vod) {
            return Ok(Vec::new());
        }
        // A pending inspection already holds the slot that this viewer will take.
        let pending = pending_id.and_then(|id| self.preparing.remove_entry(id));
        let admission = self.output_admission(principal, request, plan, now, activating);
        if let Some((id, record)) = pending {
            self.preparing.insert(id, record);
        }
        let admission = admission?;
        if admission.refusal().is_none() {
            return Ok(Vec::new());
        }
        Ok(self.stop_idle_vod(
            principal,
            admission.key_refusal.is_some(),
            admission.encoder_full,
        ))
    }

    fn stop_idle_vod(
        &mut self,
        principal: &Principal,
        key_full: bool,
        encoder_full: bool,
    ) -> Vec<String> {
        let owned = |job: &Job| job.reservations.contains(&principal.key.id);
        let mut idle: Vec<_> = self
            .jobs
            .values_mut()
            .filter(|job| job.idle_vod())
            .collect();
        idle.sort_by_key(|job| (!owned(job), job.idle_since, job.created));
        let Some(index) = idle
            .iter()
            .position(|job| !encoder_full || job.encodes_video())
        else {
            return Vec::new();
        };
        let mut retired = Vec::new();
        if key_full && !owned(idle[index]) {
            let Some(own) = idle.iter_mut().find(|job| owned(job)) else {
                return Vec::new();
            };
            own.state = JobState::Stopping;
            retired.push(own.id.clone());
        }
        idle[index].state = JobState::Stopping;
        retired.push(idle[index].id.clone());
        retired
    }
    /// Resolve idempotent retries before performing any source network I/O.
    pub fn replay(
        &self,
        principal: &Principal,
        request: &CreateSession,
        idempotency: &str,
        now: u64,
    ) -> Result<Option<Viewer>, &'static str> {
        request.validate()?;
        principal.require(&request.namespace, Scope::Create)?;
        if idempotency.is_empty()
            || idempotency.len() > 128
            || !idempotency
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err("invalid_idempotency_key");
        }
        let request_hash = request_digest(request)?;
        let Some(existing) = self
            .viewers
            .values()
            .find(|v| v.owner == principal.key.id && v.idempotency == idempotency)
        else {
            return Ok(None);
        };
        if existing.request_hash != request_hash {
            return Err("idempotency_conflict");
        }
        let mut view = existing.view.clone();
        if view.expires_at <= now
            && matches!(
                view.status,
                Status::Prepared | Status::Starting | Status::Ready
            )
        {
            view.status = Status::Expired;
        }
        Ok(Some(view))
    }
    fn cached_vod(
        &self,
        principal: &Principal,
        request: &CreateSession,
        now: u64,
    ) -> Result<Option<&Job>, &'static str> {
        if request.input.live || request.input.torrent() || request.input.archive() {
            return Ok(None);
        }
        let digest = request_digest(request)?;
        Ok(self
            .viewers
            .values()
            .filter(|viewer| {
                viewer.was_ready && viewer.owner == principal.key.id && viewer.request_hash == digest
            })
            .filter_map(|viewer| self.jobs.get(&viewer.view.job_id))
            .find(|job| {
                job.state == JobState::Ready
                    && !job.source_cut
                    && job.reservations.contains(&principal.key.id)
                    && job
                        .idle_since
                        .is_none_or(|at| now.saturating_sub(at) < self.idle_grace)
            }))
    }

    pub(crate) fn rejoin_vod(
        &mut self,
        principal: &Principal,
        request: &CreateSession,
        idempotency: &str,
        now: u64,
        adopt: Option<&str>,
    ) -> Result<Option<Reservation>, &'static str> {
        let Some(job) = self.cached_vod(principal, request, now)? else {
            return Ok(None);
        };
        let plan = job.plan.clone();
        match adopt {
            Some(id) => self.activate(principal, id, &plan, None, now),
            None => self.reserve(principal, request, &plan, idempotency, now),
        }
        .map(Some)
    }

    pub fn reserve(
        &mut self,
        principal: &Principal,
        request: &CreateSession,
        plan: &ExecutionPlan,
        idempotency: &str,
        now: u64,
    ) -> Result<Reservation, &'static str> {
        if let Some(viewer) = self.replay(principal, request, idempotency, now)? {
            return Ok(Reservation {
                viewer,
                start_job: false,
                stopped_idle: false,
            });
        }
        self.reserve_new(principal, request, plan, idempotency, now, None)
    }
    pub fn prepare(
        &mut self,
        principal: &Principal,
        request: &CreateSession,
        idempotency: &str,
        now: u64,
    ) -> Result<Viewer, &'static str> {
        if let Some(viewer) = self.replay(principal, request, idempotency, now)? {
            return Ok(viewer);
        }
        if self.viewers.len() >= self.max_records {
            return Err("session_capacity");
        }
        let own = self
            .viewers
            .values()
            .filter(|v| v.owner == principal.key.id && alive(v.view.status, v.view.expires_at, now))
            .count();
        if own + self.pending_counts(principal).2 as usize
            >= principal.key.spec.quotas.viewers as usize
        {
            return Err("viewer_capacity");
        }
        let request_hash = request_digest(request)?;
        let id = format!("viewer_{}", random_hex(16));
        let view = Viewer {
            id: id.clone(),
            job_id: String::new(),
            status: Status::Prepared,
            expires_at: now + VIEWER_LEASE_SECONDS,
            error_code: None,
        };
        self.viewers.insert(
            id,
            OwnedViewer {
                view: view.clone(),
                was_ready: false,
                owner: principal.key.id.clone(),
                request: Some(request.clone()),
                request_hash,
                recovery: None,
                client_frame_ack: request.client_frame_ack,
                namespace: request.namespace.clone(),
                idempotency: idempotency.into(),
                media_hash: None,
                media_token: None,
                captions: BTreeMap::new(),
                subtitle_sync: None,
            },
        );
        Ok(view)
    }
    pub fn activate(
        &mut self,
        principal: &Principal,
        id: &str,
        plan: &ExecutionPlan,
        pending: Option<&str>,
        now: u64,
    ) -> Result<Reservation, &'static str> {
        self.can_activate(principal, id, now)?;
        let (request, idempotency) = self.activation(principal, id, now)?;
        let removed = pending.and_then(|pending| self.preparing.remove(pending));
        let result =
            self.reserve_new(principal, &request, plan, &idempotency, now, Some(id.to_owned()));
        if result.is_err() {
            if let (Some(pending), Some(record)) = (pending, removed) {
                self.preparing.insert(pending.to_owned(), record);
            }
        }
        result
    }
    pub fn activation(
        &self,
        principal: &Principal,
        id: &str,
        now: u64,
    ) -> Result<(CreateSession, String), &'static str> {
        self.can_activate(principal, id, now)?;
        let viewer = self
            .viewers
            .get(id)
            .filter(|v| v.owner == principal.key.id)
            .ok_or("session_not_found")?;
        let request = viewer
            .request
            .clone()
            .ok_or("session_not_found")?;
        Ok((request, viewer.idempotency.clone()))
    }
    pub fn can_activate(&self, principal: &Principal, id: &str, now: u64) -> Result<(), &'static str> {
        let viewer = self
            .viewers
            .get(id)
            .filter(|v| v.owner == principal.key.id)
            .ok_or("session_not_found")?;
        if viewer.view.status != Status::Prepared || viewer.view.expires_at <= now {
            return Err(if viewer.view.status == Status::Prepared {
                "session_expired"
            } else {
                "session_not_found"
            });
        }
        principal.require(&viewer.namespace, Scope::Create)
    }
    fn output_admission(
        &self,
        principal: &Principal,
        request: &CreateSession,
        plan: &ExecutionPlan,
        now: u64,
        activating: bool,
    ) -> Result<OutputAdmission, &'static str> {
        let single = single_consumer(plan);
        if !plan.shareable && !(single && request.input.live) {
            return Err("unsupported_output");
        }
        let request_hash = request_digest(request)?;
        let available = self.available(principal, now);
        if !activating {
            if self.viewers.len() >= self.max_records {
                return Err("session_capacity");
            }
            if available.viewers == 0 {
                return Err("viewer_capacity");
            }
        }
        let (input, shared_fingerprint) = job_identity(request, plan)?;
        // A single-consumer output is a distinct job for each viewer; only its
        // input identity (and so the input quota) is shared.
        let fingerprint = if single {
            format!("single_{}", random_hex(16))
        } else {
            shared_fingerprint
        };
        let existing = self
            .jobs
            .values()
            .find(|job| job.fingerprint == fingerprint && !job.source_cut);
        if existing.is_some_and(|job| job.state == JobState::Stopping) {
            return Err("input_cleanup_pending");
        }
        let own_jobs: BTreeSet<_> = self
            .jobs
            .values()
            .filter(|job| job.reservations.contains(&principal.key.id))
            .map(|job| job.id.as_str())
            .collect();
        let own_inputs: BTreeSet<_> = own_jobs
            .iter()
            .filter_map(|id| self.jobs.get(*id).map(|j| j.input.as_str()))
            .collect();
        let pending_source = self.preparing.values().any(|pending| {
            pending.owner == principal.key.id && pending.source == source_identity(request)
        });
        let pending_output = self
            .preparing
            .values()
            .any(|pending| pending.owner == principal.key.id && pending.request == request_hash);
        let key_refusal = if !own_inputs.contains(input.as_str())
            && (own_inputs.len() >= principal.key.spec.quotas.inputs as usize
                || (available.inputs == 0 && !pending_source))
        {
            Some("input_capacity")
        } else if !existing.is_some_and(|job| own_jobs.contains(job.id.as_str()))
            && (own_jobs.len() >= principal.key.spec.quotas.outputs as usize
                || (available.outputs == 0 && !pending_output))
        {
            Some("output_capacity")
        } else {
            None
        };
        let full = existing.is_none() && self.jobs.len() >= self.max_outputs;
        let encoder_full =
            existing.is_none() && plan.video_mode == "encode" && self.encoders_full();
        Ok(OutputAdmission {
            input,
            fingerprint,
            request_hash,
            key_refusal,
            full,
            encoder_full,
        })
    }

    fn reserve_new(
        &mut self,
        principal: &Principal,
        request: &CreateSession,
        plan: &ExecutionPlan,
        idempotency: &str,
        now: u64,
        adopt: Option<String>,
    ) -> Result<Reservation, &'static str> {
        let admission = self.output_admission(principal, request, plan, now, adopt.is_some())?;
        if let Some(code) = admission.refusal() {
            return Err(code);
        }
        let OutputAdmission {
            input,
            fingerprint,
            request_hash,
            ..
        } = admission;
        let id = adopt.unwrap_or_else(|| format!("viewer_{}", random_hex(16)));
        let existing = self
            .jobs
            .values()
            .find(|job| job.fingerprint == fingerprint && !job.source_cut);
        let (job_id, start_job) = existing
            .map(|job| (job.id.clone(), false))
            .unwrap_or_else(|| (format!("job_{}", random_hex(16)), true));
        let job = self.jobs.entry(job_id.clone()).or_insert_with(|| Job {
            id: job_id.clone(),
            input,
            source: source_identity(request),
            fingerprint,
            state: JobState::Starting,
            created: now,
            startup_seconds: request.input.startup_seconds(),
            idle_since: None,
            viewers: BTreeSet::new(),
            reservations: BTreeSet::new(),
            plan: plan.clone(),
            live: request.input.live,
            source_cut: false,
        });
        let view = Viewer {
            id: id.clone(),
            job_id,
            status: if job.state == JobState::Ready {
                Status::Ready
            } else {
                Status::Starting
            },
            expires_at: now + VIEWER_LEASE_SECONDS,
            error_code: None,
        };
        job.viewers.insert(id.clone());
        job.reservations.insert(principal.key.id.clone());
        job.idle_since = None;
        let keep_fingerprint =
            (!request.input.live && job.encodes_video()).then(|| job.fingerprint.clone());
        self.viewers.insert(
            id,
            OwnedViewer {
                view: view.clone(),
                was_ready: view.status == Status::Ready,
                owner: principal.key.id.clone(),
                request: None,
                request_hash,
                recovery: VideoRecovery::for_copy(request, plan),
                client_frame_ack: request.client_frame_ack,
                namespace: request.namespace.clone(),
                idempotency: idempotency.into(),
                media_hash: None,
                media_token: None,
                captions: BTreeMap::new(),
                subtitle_sync: None,
            },
        );
        let stopped_idle = keep_fingerprint
            .as_deref()
            .is_some_and(|keep| !self.stop_idle_vod_encodes_for_owner(&principal.key.id, keep).is_empty());
        Ok(Reservation {
            viewer: view,
            start_job,
            stopped_idle,
        })
    }
    pub(crate) fn copy_candidates(
        &self,
        principal: &Principal,
        request: &CreateSession,
        plan: Option<&ExecutionPlan>,
        now: u64,
    ) -> Result<Vec<String>, &'static str> {
        if request.input.live || plan.is_some_and(|plan| plan.video_mode != "copy") {
            return Ok(Vec::new());
        }
        let source = source_identity(request);
        let fingerprint = match plan {
            Some(plan) => Some(job_identity(request, plan)?.1),
            None => self.cached_vod(principal, request, now)?.map(|job| job.fingerprint.clone()),
        };
        Ok(self.jobs.values()
            .filter(|job| {
                job.state != JobState::Starting
                    && job.plan.video_mode == "copy"
                    && job.plan.mode != "direct"
                    && job.plan.format == "hls"
                    && (fingerprint.as_ref() == Some(&job.fingerprint)
                        || plan.is_none() && job.source == source)
            })
            .map(|job| job.id.clone())
            .collect())
    }

    pub(crate) fn incompatible_copy(
        &self,
        request: &CreateSession,
        plan: &ExecutionPlan,
        now: u64,
    ) -> Result<bool, &'static str> {
        if request.input.live || plan.video_mode != "copy" || self.incompatible_copies.is_empty() {
            return Ok(false);
        }
        let (_, fingerprint) = job_identity(request, plan)?;
        Ok(self
            .incompatible_copies
            .get(&fingerprint)
            .is_some_and(|until| *until > now))
    }

    pub(crate) fn reject_copy(&mut self, id: &str, now: u64) {
        let Some(job) = self.jobs.get(id) else {
            return;
        };
        if job.state == JobState::Stopping
            || job.live
            || job.plan.video_mode != "copy"
            || job.plan.format != "hls"
            || job.plan.mode == "direct"
        {
            return;
        }
        self.incompatible_copies.retain(|_, until| *until > now);
        self.incompatible_copies.insert(
            job.fingerprint.clone(),
            now.saturating_add(COPY_REJECTION_SECONDS),
        );
        if self.incompatible_copies.len() > MAX_REJECTED_COPIES {
            if let Some((oldest, _)) = self.incompatible_copies.iter().min_by_key(|(_, until)| *until) {
                self.incompatible_copies.remove(&oldest.clone());
            }
        }
    }

    pub(crate) fn fail_copied_vod(&mut self, viewer: &str, now: u64) {
        if let Some(viewer) = self.viewers.get(viewer) {
            let job = viewer.view.job_id.clone();
            self.fail(&job, Failure::CompatibleDeliveryRequired, now);
        }
    }

    pub(crate) fn retry_video(
        &mut self,
        id: &str,
        principal: &Principal,
        request: &CreateSession,
        plan: &ExecutionPlan,
        now: u64,
        can_reclaim: bool,
    ) -> Result<VideoRetry, Failure> {
        let job = self.jobs.get(id).ok_or(Failure::ProcessingFailed)?;
        if job.live
            || job.state != JobState::Starting
            || job.plan.video_mode != "copy"
            || plan.video_mode != "encode"
            || plan.format != "hls"
            || !plan.shareable
            || job.plan.audio_track != plan.audio_track
            || job.plan.subtitle_track != plan.subtitle_track
            || job.viewers.is_empty()
        {
            return Err(Failure::UnsupportedOutput);
        }
        let ineligible: Vec<_> = job.viewers.iter().filter_map(|id| {
            let viewer = self.viewers.get(id)?;
            let status = if viewer.view.expires_at <= now {
                Status::Expired
            } else if viewer.recovery.as_ref().is_none_or(|bounds| !bounds.accepts(plan)) {
                Status::Failed
            } else {
                return None;
            };
            Some((id.clone(), status))
        }).collect();
        if ineligible.len() == job.viewers.len() {
            return Err(Failure::UnsupportedOutput);
        }
        for (id, status) in ineligible {
            self.detach(&id, status, now);
            if status == Status::Failed {
                if let Some(viewer) = self.viewers.get_mut(&id) {
                    viewer.view.error_code = Some(Failure::UnsupportedOutput.code().into());
                }
            }
        }
        let (input, fingerprint) = job_identity(request, plan).map_err(|_| Failure::UnsupportedOutput)?;
        if can_reclaim {
            let idle = self.stop_idle_vod_encodes_for_owner(&principal.key.id, &fingerprint);
            if !idle.is_empty() {
                return Ok(VideoRetry::Reclaim(idle));
            }
        }
        if let Some(existing) = self.jobs.values()
            .find(|other| other.fingerprint == fingerprint && !other.source_cut)
        {
            if existing.state == JobState::Stopping {
                return Err(Failure::OutputCapacity);
            }
            let target = existing.id.clone();
            let old = self.jobs.get_mut(id).ok_or(Failure::ProcessingFailed)?;
            old.state = JobState::Stopping;
            let viewers = std::mem::take(&mut old.viewers);
            let shared = self.jobs.get_mut(&target).ok_or(Failure::ProcessingFailed)?;
            shared.idle_since = None;
            for id in viewers {
                let viewer = self.viewers.get_mut(&id).expect("validated starting viewer");
                viewer.view.job_id = shared.id.clone();
                if shared.state == JobState::Ready {
                    viewer.view.status = Status::Ready;
                    viewer.was_ready = true;
                }
                shared.reservations.insert(viewer.owner.clone());
                shared.viewers.insert(id);
            }
            return Ok(VideoRetry::Joined);
        }
        if self.encoders_full() {
            if can_reclaim {
                let idle = self.stop_idle_vod(principal, false, true);
                if !idle.is_empty() {
                    return Ok(VideoRetry::Reclaim(idle));
                }
            }
            return Err(Failure::EncoderCapacity);
        }
        let job = self.jobs.get_mut(id).ok_or(Failure::ProcessingFailed)?;
        job.input = input;
        job.fingerprint = fingerprint;
        job.plan = plan.clone();
        Ok(VideoRetry::Start)
    }

    pub fn ready(&mut self, id: &str, now: u64) -> bool {
        let Some(job) = self.jobs.get_mut(id) else {
            return false;
        };
        if job.state != JobState::Starting
            || !job.viewers.iter().any(|id| {
                self.viewers
                    .get(id)
                    .is_some_and(|v| v.view.expires_at > now)
            })
        {
            return false;
        }
        job.state = JobState::Ready;
        for id in &job.viewers {
            if let Some(viewer) = self.viewers.get_mut(id) {
                if viewer.view.expires_at > now {
                    viewer.view.status = Status::Ready;
                    viewer.was_ready = true;
                }
            }
        }
        true
    }
    pub fn get(&self, principal: &Principal, id: &str, now: u64) -> Result<Viewer, &'static str> {
        if !principal.key.spec.scopes.contains(&Scope::Read) {
            return Err("forbidden");
        }
        let viewer = self
            .viewers
            .get(id)
            .filter(|v| v.owner == principal.key.id)
            .ok_or("session_not_found")?;
        let mut view = viewer.view.clone();
        if view.expires_at <= now
            && matches!(
                view.status,
                Status::Prepared | Status::Starting | Status::Ready
            )
        {
            view.status = Status::Expired;
        }
        Ok(view)
    }
    pub fn first_frame_viewer(
        &self,
        principal: &Principal,
        id: &str,
        now: u64,
    ) -> Result<Viewer, &'static str> {
        if !principal.key.spec.scopes.contains(&Scope::Renew) {
            return Err("forbidden");
        }
        let view = self.get(principal, id, now)?;
        if !self
            .viewers
            .get(id)
            .is_some_and(|viewer| viewer.client_frame_ack)
        {
            return Err("unsupported_output");
        }
        if matches!(
            view.status,
            Status::Expired | Status::Released | Status::Failed
        ) {
            return Err("session_expired");
        }
        principal.require(
            &self.viewers.get(id).ok_or("session_not_found")?.namespace,
            Scope::Renew,
        )?;
        if view.status != Status::Ready {
            return Err("session_not_ready");
        }
        Ok(view)
    }
    /// Call only with a freshly authenticated control principal. A media token
    /// can never mint another token or authorize a control operation.
    pub fn issue_media(
        &mut self,
        principal: &Principal,
        id: &str,
        now: u64,
    ) -> Result<MediaCredential, &'static str> {
        let view = self.get(principal, id, now)?;
        if !matches!(view.status, Status::Starting | Status::Ready) {
            return Err("session_expired");
        }
        let token = format!("pgm_{}", random_hex(32));
        self.viewers
            .get_mut(id)
            .ok_or("session_not_found")?
            .media_hash = Some(hash(&token));
        self.viewers
            .get_mut(id)
            .ok_or("session_not_found")?
            .media_token = Some(token.clone());
        Ok(MediaCredential { token })
    }
    /// Stable capability for idempotent create responses and polling. Explicit
    /// issue_media remains the rotation operation. Tokens exist only in memory.
    pub(crate) fn ensure_media(
        &mut self,
        principal: &Principal,
        id: &str,
        now: u64,
    ) -> Result<MediaCredential, &'static str> {
        if !principal
            .key
            .spec
            .scopes
            .iter()
            .any(|scope| matches!(scope, Scope::Create | Scope::Read | Scope::Renew))
        {
            return Err("forbidden");
        }
        let viewer = self
            .viewers
            .get_mut(id)
            .filter(|viewer| viewer.owner == principal.key.id)
            .ok_or("session_not_found")?;
        if viewer.view.expires_at <= now
            || !matches!(viewer.view.status, Status::Starting | Status::Ready)
        {
            tracing::warn!(session_tag = %crate::diagnostics::tag(id), expires_at = viewer.view.expires_at, now, "Viewer renewal refused: expired or terminal");
            return Err("session_expired");
        }
        if let Some(token) = &viewer.media_token {
            return Ok(MediaCredential {
                token: token.clone(),
            });
        }
        let token = format!("pgm_{}", random_hex(32));
        viewer.media_hash = Some(hash(&token));
        viewer.media_token = Some(token.clone());
        Ok(MediaCredential { token })
    }
    /// Every media resource (including child playlists, keys and subtitles)
    /// must pass this check. Reads never extend the viewer lease. The returned
    /// job ID is internal routing data, not an engine/media credential.
    pub fn authorize_media(
        &self,
        credentials: &Credentials,
        id: &str,
        token: &str,
        now: u64,
    ) -> Result<String, &'static str> {
        let denied = "media_unauthorized";
        if token.len() != 68 || !token.starts_with("pgm_") {
            return Err(denied);
        }
        let viewer = self.viewers.get(id).ok_or(denied)?;
        let expected = viewer.media_hash.ok_or(denied)?;
        let supplied = hash(token);
        let difference = expected
            .iter()
            .zip(supplied)
            .fold(0u8, |difference, (a, b)| difference | (a ^ b));
        if difference != 0 {
            return Err(denied);
        }
        let failure = (viewer.view.status == Status::Failed)
            .then(|| viewer.view.error_code.as_deref().and_then(Failure::from_code))
            .flatten();
        if failure.is_none() && viewer.view.status != Status::Ready {
            return Err(denied);
        }
        if matches!(failure, None | Some(Failure::CompatibleDeliveryRequired))
            && viewer.view.expires_at <= now
        {
            return Err(denied);
        }
        let timestamp = i64::try_from(now).map_err(|_| denied)?;
        // Fail closed even if the credential store is unavailable. Consult the
        // current record, not the principal cached when the job was created.
        if !credentials
            .active(&viewer.owner, timestamp)
            .map_err(|_| denied)?
        {
            return Err(denied);
        }
        if let Some(failure) = failure {
            return Err(failure.code());
        }
        if !self
            .jobs
            .get(&viewer.view.job_id)
            .is_some_and(|job| job.state == JobState::Ready)
        {
            return Err(denied);
        }
        Ok(viewer.view.job_id.clone())
    }
    /// Its viewers play what was made before the cut; nobody else joins it.
    pub fn source_cut(&mut self, id: &str) {
        if let Some(job) = self.jobs.get_mut(id) {
            job.source_cut = true;
        }
    }
    /// Mark all viewers failed immediately, but keep capacity reserved until
    /// the worker has stopped and calls finish_stop. Returns true once only.
    pub fn fail(&mut self, id: &str, failure: Failure, now: u64) -> bool {
        if matches!(failure, Failure::CompatibleDeliveryRequired) {
            self.reject_copy(id, now);
        }
        let Some(job) = self.jobs.get_mut(id) else {
            return false;
        };
        if job.state == JobState::Stopping {
            return false;
        }
        job.state = JobState::Stopping;
        tracing::warn!(job_tag = %crate::diagnostics::tag(id), error_code = failure.code(), viewers = job.viewers.len(), "Output job failed");
        for id in &job.viewers {
            if let Some(viewer) = self.viewers.get_mut(id) {
                if matches!(viewer.view.status, Status::Starting | Status::Ready) {
                    viewer.view.status = Status::Failed;
                    viewer.view.error_code = Some(failure.code().into());
                    if !matches!(failure, Failure::CompatibleDeliveryRequired) {
                        viewer.view.expires_at = now;
                    }
                    viewer.captions.clear();
                    viewer.subtitle_sync = None;
                }
            }
        }
        true
    }
    pub fn renew(
        &mut self,
        principal: &Principal,
        id: &str,
        now: u64,
    ) -> Result<Viewer, &'static str> {
        if !principal.key.spec.scopes.contains(&Scope::Renew) {
            return Err("forbidden");
        }
        let viewer = self
            .viewers
            .get_mut(id)
            .filter(|v| v.owner == principal.key.id)
            .ok_or("session_not_found")?;
        if viewer.view.expires_at <= now
            || !alive(viewer.view.status, viewer.view.expires_at, now)
        {
            return Err("session_expired");
        }
        viewer.view.expires_at = now + VIEWER_LEASE_SECONDS;
        Ok(viewer.view.clone())
    }
    pub fn release(
        &mut self,
        principal: &Principal,
        id: &str,
        now: u64,
    ) -> Result<(), &'static str> {
        if !principal.key.spec.scopes.contains(&Scope::Release) {
            return Err("forbidden");
        }
        // Unknown and foreign IDs are both a no-op; release is idempotent and
        // must not become an existence oracle for another integration's viewer.
        if let Some(viewer) = self.viewers.get(id) {
            if viewer.owner != principal.key.id {
                return Ok(());
            }
        }
        self.detach(id, Status::Released, now);
        Ok(())
    }
    fn detach(&mut self, id: &str, status: Status, now: u64) {
        let Some(viewer) = self.viewers.get_mut(id) else {
            return;
        };
        viewer.media_hash = None;
        viewer.media_token = None;
        if !matches!(
            viewer.view.status,
            Status::Prepared | Status::Starting | Status::Ready
        ) {
            return;
        }
        viewer.view.status = status;
        tracing::info!(session_tag = %crate::diagnostics::tag(id), status = ?status, expires_at = viewer.view.expires_at, now, "Viewer detached");
        viewer.captions.clear();
        viewer.subtitle_sync = None;
        viewer.view.expires_at = now;
        let job_id = viewer.view.job_id.clone();
        let owner = viewer.owner.clone();
        let mut stop_detached = false;
        if let Some(job) = self.jobs.get_mut(&job_id) {
            job.viewers.remove(id);
            if job.viewers.is_empty() {
                job.idle_since = Some(now);
                stop_detached = !job.live && job.encodes_video() && job.state == JobState::Ready;
            } else if !job
                .viewers
                .iter()
                .any(|id| self.viewers.get(id).is_some_and(|v| v.owner == owner))
            {
                job.reservations.remove(&owner);
            }
        }
        if stop_detached {
            let owner_has_other_vod_encode = self.jobs.values().any(|other| {
                other.id != job_id
                    && !other.live
                    && other.encodes_video()
                    && other.state != JobState::Stopping
                    && !other.viewers.is_empty()
                    && other.reservations.contains(&owner)
            });
            if owner_has_other_vod_encode {
                if let Some(job) = self.jobs.get_mut(&job_id) {
                    job.state = JobState::Stopping;
                }
            }
        }
    }
    pub fn revoke(&mut self, key_id: &str, now: u64) {
        let ids: Vec<_> = self
            .viewers
            .iter()
            .filter(|(_, v)| v.owner == key_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.detach(&id, Status::Released, now);
        }
    }
    /// Returns jobs whose teardown must be completed, without freeing admission.
    /// A start in flight owns its own budget; reaping it would race a start that
    /// finishes exactly at it.
    pub fn reap(&mut self, now: u64, in_flight: &BTreeSet<String>) -> Vec<String> {
        let expired: Vec<_> = self
            .viewers
            .iter()
            .filter(|(_, v)| {
                v.view.expires_at <= now
                    && matches!(
                        v.view.status,
                        Status::Prepared | Status::Starting | Status::Ready
                    )
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            self.detach(&id, Status::Expired, now);
        }
        let mut stopping = Vec::new();
        for job in self.jobs.values_mut() {
            let timed_out = job.state == JobState::Starting
                && !in_flight.contains(&job.id)
                && now.saturating_sub(job.created) >= job.startup_seconds;
            let grace = if job.live { 0 } else { self.idle_grace };
            if (timed_out
                || job
                    .idle_since
                    .is_some_and(|at| now.saturating_sub(at) >= grace))
                && job.state != JobState::Stopping
            {
                job.state = JobState::Stopping;
                stopping.push(job.id.clone());
                for id in &job.viewers {
                    if let Some(viewer) = self.viewers.get_mut(id) {
                        viewer.view.status = Status::Failed;
                        viewer.view.error_code = Some("startup_timeout".into());
                        viewer.view.expires_at = now;
                    }
                }
            }
        }
        self.viewers.retain(|_, v| {
            matches!(v.view.status, Status::Starting | Status::Ready)
                || now.saturating_sub(v.view.expires_at) < 300
        });
        stopping
    }
    pub fn joinable_live_job(
        &self,
        request: &CreateSession,
        plan: &ExecutionPlan,
    ) -> Option<(String, bool)> {
        if !request.input.live || single_consumer(plan) {
            return None;
        }
        let (_, fingerprint) = job_identity(request, plan).ok()?;
        self.jobs
            .values()
            .find(|job| job.fingerprint == fingerprint)
            .map(|job| (job.id.clone(), job.state == JobState::Stopping))
    }
    pub fn stop_idle_live_except(&mut self, request: &CreateSession) -> bool {
        let source = source_identity(request);
        let mut stopped = false;
        for job in self.jobs.values_mut() {
            if job.live
                && job.viewers.is_empty()
                && job.idle_since.is_some()
                && job.state == JobState::Ready
                && job.source != source
            {
                job.state = JobState::Stopping;
                stopped = true;
            }
        }
        stopped
    }
    pub fn stop_idle_vod_encodes_except(
        &mut self,
        principal: &Principal,
        request: &CreateSession,
        plan: &ExecutionPlan,
    ) -> bool {
        if request.input.live || plan.video_mode != "encode" {
            return false;
        }
        let Ok((_, fingerprint)) = job_identity(request, plan) else {
            return false;
        };
        !self.stop_idle_vod_encodes_for_owner(&principal.key.id, &fingerprint).is_empty()
    }
    fn stop_idle_vod_encodes_for_owner(&mut self, owner: &str, keep_fingerprint: &str) -> Vec<String> {
        let mut stopped = Vec::new();
        for job in self.jobs.values_mut() {
            if !job.live
                && job.encodes_video()
                && job.viewers.is_empty()
                && job.idle_since.is_some()
                && job.state == JobState::Ready
                && job.reservations.contains(owner)
                && job.fingerprint != keep_fingerprint
            {
                job.state = JobState::Stopping;
                stopped.push(job.id.clone());
            }
        }
        stopped
    }
    pub fn finish_stop(&mut self, id: &str) -> bool {
        if self
            .jobs
            .get(id)
            .is_some_and(|job| job.state == JobState::Stopping)
        {
            self.jobs.remove(id);
            true
        } else {
            false
        }
    }
    pub fn job_count(&self) -> usize {
        self.jobs.len()
    }
    pub fn stopping_jobs(&self) -> Vec<String> {
        self.jobs
            .values()
            .filter(|job| job.state == JobState::Stopping)
            .map(|job| job.id.clone())
            .collect()
    }
    pub fn active_owners(&self) -> Vec<String> {
        self.viewers
            .values()
            .filter(|viewer| {
                matches!(
                    viewer.view.status,
                    Status::Prepared | Status::Starting | Status::Ready
                )
            })
            .map(|viewer| viewer.owner.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

fn request_digest(request: &CreateSession) -> Result<[u8; 32], &'static str> {
    serde_json::to_string(&(request, request.client_frame_ack))
        .map(|body| hash(&body))
        .map_err(|_| "invalid_request")
}

fn job_identity(
    request: &CreateSession,
    plan: &ExecutionPlan,
) -> Result<(String, String), &'static str> {
    // Headers are case-insensitive. Structural validation rejects duplicate
    // spellings so identity cannot depend on an ambiguous wire representation.
    let headers: BTreeMap<_, _> = request
        .input
        .headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v))
        .collect();
    if headers.len() != request.input.headers.len() {
        return Err("invalid_headers");
    }
    let identity = serde_json::json!([
        request.namespace,
        request.input.url,
        headers,
        request.input.live,
        request.input.file_index,
        request.input.archive_index,
        request.input.expected_file_size,
        request.input.trackers,
        request.client_frame_ack,
        // A seek starts another provider pipeline. Only live outputs have
        // a common realtime origin independent of the output plan.
        if request.input.live {
            0
        } else {
            plan.position_micros
        }
    ]);
    // Without a physical shared ingest, each distinct normalized output
    // starts another upstream pipeline. Identical plans still join a job.
    let input = if request.input.live && plan.shared_ingest {
        hex(&hash(&identity.to_string()))
    } else {
        hex(&hash(&serde_json::json!([identity, plan]).to_string()))
    };
    let fingerprint = hex(&hash(&serde_json::json!([input, plan]).to_string()));
    Ok((input, fingerprint))
}
fn source_identity(request: &CreateSession) -> [u8; 32] {
    let headers: BTreeMap<_, _> = request
        .input
        .headers
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value))
        .collect();
    hash(
        &serde_json::json!([
            request.namespace,
            request.input.url,
            headers,
            request.input.live,
            request.input.file_index,
            request.client_frame_ack,
            request.input.archive_index,
            request.input.expected_file_size,
            request.input.trackers,
            request.position_seconds
        ])
        .to_string(),
    )
}
fn hex(value: &[u8]) -> String {
    value.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_ack_mode_fences_sharing_replay_scope_and_expiry() {
        let principal = principal("owner", "fixture");
        let mut legacy = request("fixture");
        legacy.input.url = "magnet:?xt=urn:btih:1111111111111111111111111111111111111111".into();
        legacy.input.live = false;
        let mut modern = legacy.clone();
        modern.client_frame_ack = true;
        let mut sessions = Sessions::default();
        let old = sessions
            .reserve(&principal, &legacy, &plan(), "legacy", 0)
            .unwrap();
        let new = sessions
            .reserve(&principal, &modern, &plan(), "modern", 0)
            .unwrap();
        assert_ne!(old.viewer.job_id, new.viewer.job_id);
        assert_eq!(
            sessions.replay(&principal, &modern, "legacy", 0).err(),
            Some("idempotency_conflict")
        );
        assert_eq!(
            sessions
                .first_frame_viewer(&principal, &old.viewer.id, 0)
                .err(),
            Some("unsupported_output")
        );
        assert_eq!(
            sessions
                .first_frame_viewer(&principal, &new.viewer.id, 0)
                .err(),
            Some("session_not_ready")
        );
        sessions.ready(&new.viewer.job_id, 1);
        let before = sessions
            .get(&principal, &new.viewer.id, 1)
            .unwrap()
            .expires_at;
        assert!(sessions
            .first_frame_viewer(&principal, &new.viewer.id, 1)
            .is_ok());
        assert_eq!(
            sessions
                .get(&principal, &new.viewer.id, 1)
                .unwrap()
                .expires_at,
            before
        );
        let other = self::principal("other", "fixture");
        assert_eq!(
            sessions.first_frame_viewer(&other, &new.viewer.id, 1).err(),
            Some("session_not_found")
        );
        let mut denied_namespace = principal.clone();
        denied_namespace.key.spec.namespaces = vec!["different".into()];
        assert_eq!(
            sessions
                .first_frame_viewer(&denied_namespace, &new.viewer.id, 1)
                .err(),
            Some("forbidden")
        );
        assert_eq!(
            sessions
                .first_frame_viewer(&principal, &new.viewer.id, before)
                .err(),
            Some("session_expired")
        );
        sessions.release(&principal, &new.viewer.id, 2).unwrap();
        assert_eq!(
            sessions
                .first_frame_viewer(&principal, &new.viewer.id, 2)
                .err(),
            Some("session_expired")
        );
        let mut wire = serde_json::to_value(&legacy).unwrap();
        wire["client_frame_ack"] = serde_json::json!(true);
        assert!(
            serde_json::from_value::<CreateSession>(wire).is_err(),
            "v1 must not accept the private route-selected mode"
        );
    }
    #[test]
    fn pending_source_admission_blocks_another_input_and_can_promote_shared_viewers() {
        let mut sessions = Sessions::default();
        let mut principal = principal("key", "one");
        principal.key.spec.quotas.inputs = 1;
        let first = request("one");
        let initial = sessions
            .begin_source_preparation(&principal, &first, 0)
            .unwrap();
        assert_eq!(sessions.available(&principal, 0).inputs, 0);
        let shared = sessions
            .begin_source_preparation(&principal, &first, 0)
            .unwrap();
        let mut other = first.clone();
        other.input.url = "https://another.invalid/movie".into();
        assert_eq!(
            sessions
                .begin_source_preparation(&principal, &other, 0)
                .err(),
            Some("input_capacity")
        );
        let view = sessions
            .reserve_prepared_source(&initial, &principal, &first, &plan(), "first", 0)
            .unwrap();
        let second = sessions
            .reserve_prepared_source(&shared, &principal, &first, &plan(), "second", 0)
            .unwrap();
        assert_eq!(view.viewer.job_id, second.viewer.job_id);
        assert_eq!(sessions.available(&principal, 0).inputs, 0);
        sessions.finish_source_preparation(&initial);
        assert_eq!(sessions.available(&principal, 0).inputs, 0);
    }
    use crate::{
        credentials::{KeyRecord, KeySpec, Quotas},
        protocol::{Input, Output, OutputProtocol},
    };
    fn principal(id: &str, namespace: &str) -> Principal {
        Principal {
            key: KeyRecord {
                id: id.into(),
                created_at: 0,
                revoked: false,
                spec: KeySpec {
                    label: "Fixture".into(),
                    namespaces: vec![namespace.into()],
                    scopes: vec![Scope::Create, Scope::Read, Scope::Renew, Scope::Release],
                    quotas: Quotas {
                        inputs: 2,
                        outputs: 3,
                        viewers: 10,
                    },
                    expires_at: None,
                },
            },
        }
    }
    fn request(namespace: &str) -> CreateSession {
        CreateSession {
            client_frame_ack: false,
            deferred: false,
            namespace: namespace.into(),
            input: Input {
                url: "https://provider.invalid/channel".into(),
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
                max_width: 3840,
                max_height: 2160,
                audio_track: None,
                required_audio_index: None,
                subtitle_track: None,
            },
            position_seconds: 0.0,
        }
    }
    fn plan() -> ExecutionPlan {
        ExecutionPlan {
            mode: "remux".into(),
            format: "hls".into(),
            video_codec: "h264".into(),
            audio_codec: Some("aac".into()),
            video_mode: "copy".into(),
            audio_mode: "copy".into(),
            width: 1920,
            height: 1080,
            audio_track: None,
            subtitle_track: None,
            position_micros: 0,
            segmentation: "mpegts:split".into(),
            shareable: true,
            shared_ingest: true,
        }
    }
    #[test]
    fn admission_pressure_reclaims_only_released_owned_jobs_without_freeing_quota_early() {
        let p = principal("one", "family");
        let other = principal("other", "family");
        let mut sessions = Sessions::default();
        let first = sessions
            .reserve(&p, &request("family"), &plan(), "first", 0)
            .unwrap();
        let mut different = request("family");
        different.input.url.push_str("/different");
        let current = sessions
            .reserve(&p, &different, &plan(), "current", 0)
            .unwrap();
        let mut foreign = request("family");
        foreign.input.url.push_str("/foreign");
        let foreign = sessions
            .reserve(&other, &foreign, &plan(), "foreign", 0)
            .unwrap();
        for viewer in [&first, &current, &foreign] {
            sessions.ready(&viewer.viewer.job_id, 0);
        }
        sessions.release(&p, &first.viewer.id, 1).unwrap();
        sessions.release(&other, &foreign.viewer.id, 1).unwrap();
        assert!(sessions.reclaim_idle_for_admission(&p, 2));
        assert_eq!(sessions.stopping_jobs(), vec![first.viewer.job_id.clone()]);
        assert_eq!(
            sessions.available(&p, 2).inputs,
            0,
            "quota stays charged during teardown"
        );
        assert_eq!(
            sessions.get(&p, &current.viewer.id, 2).unwrap().status,
            Status::Ready
        );
        assert!(sessions.finish_stop(&first.viewer.job_id));
        assert_eq!(sessions.available(&p, 2).inputs, 1);
        assert!(
            !sessions.reclaim_idle_for_admission(&other, 2),
            "preserve the idle reuse window without pressure"
        );
    }
    #[test]
    fn video_encodes_beyond_the_gateway_budget_are_refused_until_one_stops() {
        let p = principal("one", "family");
        let other = principal("other", "family");
        let mut sessions = Sessions::default();
        sessions.limit_video_encodes(Some(1));
        let encode = ExecutionPlan {
            mode: "transcode".into(),
            video_mode: "encode".into(),
            audio_mode: "encode".into(),
            ..plan()
        };
        let first = sessions
            .reserve(&p, &request("family"), &encode, "first", 0)
            .unwrap();
        sessions.ready(&first.viewer.job_id, 0);
        let joined = sessions
            .reserve(&other, &request("family"), &encode, "joined", 0)
            .unwrap();
        assert_eq!(joined.viewer.job_id, first.viewer.job_id);
        let mut different = request("family");
        different.input.url.push_str("/different");
        assert_eq!(
            sessions
                .reserve(&other, &different, &encode, "refused", 0)
                .err(),
            Some("encoder_capacity")
        );
        sessions
            .reserve(&other, &different, &plan(), "copy", 0)
            .unwrap();
        sessions.release(&p, &first.viewer.id, 1).unwrap();
        sessions.release(&other, &joined.viewer.id, 1).unwrap();
        assert!(sessions.reclaim_idle_for_admission(&other, 2));
        assert!(sessions.finish_stop(&first.viewer.job_id));
        let mut third = request("family");
        third.input.url.push_str("/third");
        sessions
            .reserve(&other, &third, &encode, "admitted", 2)
            .unwrap();
    }
    fn progressive_plan() -> ExecutionPlan {
        ExecutionPlan {
            format: "mpegts".into(),
            segmentation: "progressive".into(),
            shareable: false,
            ..plan()
        }
    }
    #[test]
    fn progressive_viewers_get_private_jobs_over_one_counted_input() {
        let p = principal("one", "family");
        let mut sessions = Sessions::default();
        let mut progressive = request("family");
        progressive.output.protocol = OutputProtocol::Progressive;
        let first = sessions
            .reserve(&p, &progressive, &progressive_plan(), "p-1", 0)
            .unwrap();
        let second = sessions
            .reserve(&p, &progressive, &progressive_plan(), "p-2", 0)
            .unwrap();
        // Each viewer starts its own reader; neither joins the other's output.
        assert!(first.start_job && second.start_job);
        assert_ne!(first.viewer.job_id, second.viewer.job_id);
        // An HLS output of the same live input shares the same physical input.
        let hls = sessions
            .reserve(&p, &request("family"), &plan(), "h-1", 0)
            .unwrap();
        assert!(hls.start_job);
        let available = sessions.available(&p, 0);
        assert_eq!(available.inputs, 1);
        assert_eq!(available.outputs, 0);
        // The output quota bounds readers; a fourth output is refused.
        assert_eq!(
            sessions
                .reserve(&p, &progressive, &progressive_plan(), "p-3", 0)
                .unwrap_err(),
            "output_capacity"
        );
        // Releasing one reader stops only its own job after the idle grace.
        assert!(sessions.ready(&first.viewer.job_id, 1));
        assert!(sessions.ready(&second.viewer.job_id, 1));
        assert!(sessions.ready(&hls.viewer.job_id, 1));
        sessions.release(&p, &first.viewer.id, 2).unwrap();
        assert_eq!(
            sessions.reap(40, &BTreeSet::new()),
            vec![first.viewer.job_id.clone()]
        );
        assert_eq!(
            sessions.get(&p, &second.viewer.id, 40).unwrap().status,
            Status::Ready
        );
        // Single-consumer plans are never accepted for on-demand input or
        // without the shared ingest.
        let mut on_demand = progressive.clone();
        on_demand.input.live = false;
        assert_eq!(
            sessions
                .reserve(&p, &on_demand, &progressive_plan(), "p-4", 40)
                .unwrap_err(),
            "unsupported_output"
        );
        let unshared = ExecutionPlan {
            shared_ingest: false,
            ..progressive_plan()
        };
        assert!(!single_consumer(&unshared));
        assert!(!single_consumer(&ExecutionPlan {
            shareable: false,
            ..plan()
        }));
    }
    #[test]
    fn five_viewers_share_one_job_and_single_stop_does_not_interrupt_others() {
        let p = principal("one", "family");
        let mut sessions = Sessions::default();
        let mut input = request("family");
        input.input.live = false;
        let viewers: Vec<_> = (0..5)
            .map(|i| {
                sessions
                    .reserve(&p, &input, &plan(), &format!("request-{i}"), 0)
                    .unwrap()
            })
            .collect();
        assert_eq!(viewers.iter().filter(|v| v.start_job).count(), 1);
        assert_eq!(sessions.job_count(), 1);
        assert!(sessions.ready(&viewers[0].viewer.job_id, 1));
        sessions.release(&p, &viewers[0].viewer.id, 2).unwrap();
        assert!(sessions.reap(20, &BTreeSet::new()).is_empty());
        assert_eq!(
            sessions.get(&p, &viewers[1].viewer.id, 20).unwrap().status,
            Status::Ready
        );
        for viewer in &viewers[1..] {
            sessions.release(&p, &viewer.viewer.id, 21).unwrap();
        }
        assert!(sessions.reap(35, &BTreeSet::new()).is_empty());
        assert_eq!(
            sessions.reap(36, &BTreeSet::new()),
            vec![viewers[0].viewer.job_id.clone()]
        );
        assert!(sessions
            .reserve(&p, &input, &plan(), "during-cleanup", 36)
            .is_err());
        assert!(sessions.finish_stop(&viewers[0].viewer.job_id));
        assert_eq!(sessions.job_count(), 0);
    }
    #[test]
    fn a_job_whose_source_was_cut_is_left_to_its_viewers() {
        let p = principal("one", "family");
        let mut sessions = Sessions::default();
        let mut input = request("family");
        input.input.live = false;
        let cut = sessions.reserve(&p, &input, &plan(), "cut", 0).unwrap();
        assert!(sessions.ready(&cut.viewer.job_id, 1));
        let joined = sessions.rejoin_vod(&p, &input, "joined", 2, None).unwrap();
        assert_eq!(joined.unwrap().viewer.job_id, cut.viewer.job_id);

        sessions.source_cut(&cut.viewer.job_id);
        assert!(sessions
            .rejoin_vod(&p, &input, "again", 3, None)
            .unwrap()
            .is_none());
        let again = sessions.reserve(&p, &input, &plan(), "again", 3).unwrap();
        assert!(again.start_job);
        assert_ne!(again.viewer.job_id, cut.viewer.job_id);
        assert_eq!(
            sessions.get(&p, &cut.viewer.id, 3).unwrap().status,
            Status::Ready
        );

        assert!(sessions.fail(&cut.viewer.job_id, Failure::SourceUnavailable, 4));
        let failed = sessions.get(&p, &cut.viewer.id, 4).unwrap();
        assert_eq!(failed.status, Status::Failed);
        assert_eq!(failed.error_code.as_deref(), Some("source_unavailable"));
        let third = sessions.reserve(&p, &input, &plan(), "third", 4).unwrap();
        assert_eq!(third.viewer.job_id, again.viewer.job_id);
    }
    #[test]
    fn live_jobs_stop_when_their_last_viewer_leaves_and_stalled_lookups_find_them() {
        let p = principal("one", "family");
        let mut sessions = Sessions::default();
        let first = sessions
            .reserve(&p, &request("family"), &plan(), "first", 0)
            .unwrap();
        assert!(sessions.ready(&first.viewer.job_id, 1));
        assert_eq!(
            sessions.joinable_live_job(&request("family"), &plan()),
            Some((first.viewer.job_id.clone(), false))
        );
        sessions.release(&p, &first.viewer.id, 2).unwrap();
        assert_eq!(
            sessions.reap(2, &BTreeSet::new()),
            vec![first.viewer.job_id.clone()]
        );
        assert_eq!(
            sessions.joinable_live_job(&request("family"), &plan()),
            Some((first.viewer.job_id.clone(), true))
        );
        assert!(sessions.finish_stop(&first.viewer.job_id));
        assert_eq!(sessions.joinable_live_job(&request("family"), &plan()), None);
    }
    #[test]
    fn a_new_live_source_stops_only_idle_live_jobs_of_other_sources() {
        let p = principal("one", "family");
        let mut sessions = Sessions::default();
        let mut other = request("family");
        other.input.url.push_str("/other");
        let idle = sessions
            .reserve(&p, &other, &plan(), "idle", 0)
            .unwrap();
        assert!(sessions.ready(&idle.viewer.job_id, 1));
        sessions.release(&p, &idle.viewer.id, 2).unwrap();
        let same = sessions
            .reserve(&p, &request("family"), &plan(), "same", 2)
            .unwrap();
        assert!(sessions.ready(&same.viewer.job_id, 3));
        sessions.release(&p, &same.viewer.id, 3).unwrap();
        assert!(sessions.stop_idle_live_except(&request("family")));
        assert_eq!(sessions.stopping_jobs(), vec![idle.viewer.job_id.clone()]);
        assert!(!sessions.stop_idle_live_except(&request("family")));
    }
    #[test]
    fn namespaces_idempotency_and_revocation_are_independent() {
        let p = principal("one", "family");
        let other = principal("two", "other");
        let mut sessions = Sessions::default();
        let first = sessions
            .reserve(&p, &request("family"), &plan(), "a", 0)
            .unwrap();
        assert_eq!(
            sessions
                .reserve(&p, &request("family"), &plan(), "a", 1)
                .unwrap()
                .viewer
                .id,
            first.viewer.id
        );
        let mut different = request("family");
        different.input.url.push_str("/another");
        assert_eq!(
            sessions
                .reserve(&p, &different, &plan(), "a", 1)
                .unwrap_err(),
            "idempotency_conflict"
        );
        assert!(sessions
            .reserve(&other, &request("family"), &plan(), "b", 1)
            .is_err());
        let second = sessions
            .reserve(&other, &request("other"), &plan(), "b", 1)
            .unwrap();
        assert_ne!(first.viewer.job_id, second.viewer.job_id);
        assert!(sessions.get(&other, &first.viewer.id, 1).is_err());
        sessions.ready(&second.viewer.job_id, 2);
        sessions.revoke("one", 2);
        assert_eq!(
            sessions.get(&other, &second.viewer.id, 3).unwrap().status,
            Status::Ready
        );
    }
    #[test]
    fn distinct_vod_origins_reserve_distinct_inputs_until_actual_teardown() {
        let mut p = principal("one", "family");
        p.key.spec.quotas.inputs = 1;
        let mut sessions = Sessions::default();
        let mut source = request("family");
        source.input.live = false;
        let first = sessions.reserve(&p, &source, &plan(), "first", 0).unwrap();
        source.position_seconds = 30.0;
        let mut sought = plan();
        sought.position_micros = 30_000_000;
        assert_eq!(
            sessions
                .reserve(&p, &source, &sought, "sought", 1)
                .unwrap_err(),
            "input_capacity"
        );
        sessions.release(&p, &first.viewer.id, 1).unwrap();
        assert_eq!(
            sessions.reap(16, &BTreeSet::new()),
            vec![first.viewer.job_id.clone()]
        );
        assert_eq!(
            sessions
                .reserve(&p, &source, &sought, "sought", 16)
                .unwrap_err(),
            "input_capacity"
        );
        sessions.finish_stop(&first.viewer.job_id);
        assert!(
            sessions
                .reserve(&p, &source, &sought, "sought", 17)
                .unwrap()
                .start_job
        );
    }

    #[test]
    fn different_live_outputs_share_input_admission_but_credential_changes_do_not() {
        let mut p = principal("one", "family");
        p.key.spec.quotas.inputs = 1;
        let mut sessions = Sessions::default();
        let mut source = request("family");
        source
            .input
            .headers
            .insert("Authorization".into(), "Bearer fixture-a".into());
        sessions.reserve(&p, &source, &plan(), "first", 0).unwrap();
        let mut encoded = plan();
        encoded.video_mode = "encode".into();
        encoded.mode = "transcode".into();
        let second = sessions
            .reserve(&p, &source, &encoded, "second", 1)
            .unwrap();
        assert!(second.start_job);
        assert_eq!(sessions.available(&p, 1).inputs, 0);
        source
            .input
            .headers
            .insert("Authorization".into(), "Bearer fixture-b".into());
        assert_eq!(
            sessions
                .reserve(&p, &source, &encoded, "rotated", 2)
                .unwrap_err(),
            "input_capacity"
        );
    }
    #[test]
    fn expiry_and_late_start_cannot_revive_sessions() {
        let p = principal("one", "family");
        let mut sessions = Sessions::default();
        let first = sessions
            .reserve(&p, &request("family"), &plan(), "a", 0)
            .unwrap();
        assert_eq!(
            sessions.reap(30, &BTreeSet::new()),
            vec![first.viewer.job_id.clone()]
        );
        assert!(!sessions.ready(&first.viewer.job_id, 31));
        assert!(sessions.renew(&p, &first.viewer.id, 31).is_err());
        assert_eq!(
            sessions
                .get(&p, &first.viewer.id, 31)
                .unwrap()
                .error_code
                .as_deref(),
            Some("startup_timeout")
        );
    }
    #[test]
    fn a_start_in_flight_at_its_budget_is_not_reaped_and_becomes_ready() {
        let p = principal("one", "family");
        let mut sessions = Sessions::default();
        let first = sessions
            .reserve(&p, &request("family"), &plan(), "a", 0)
            .unwrap();
        let in_flight: BTreeSet<String> = [first.viewer.job_id.clone()].into();
        assert!(sessions.reap(30, &in_flight).is_empty());
        assert_eq!(
            sessions.get(&p, &first.viewer.id, 30).unwrap().error_code,
            None
        );
        assert!(sessions.ready(&first.viewer.job_id, 30));
        assert_eq!(
            sessions.get(&p, &first.viewer.id, 31).unwrap().status,
            Status::Ready
        );
        assert!(sessions.reap(31, &in_flight).is_empty());
    }
    #[test]
    fn a_startup_timeout_fails_the_viewer_with_the_code_the_request_reports() {
        let p = principal("one", "family");
        let mut sessions = Sessions::default();
        let first = sessions
            .reserve(&p, &request("family"), &plan(), "a", 0)
            .unwrap();
        assert!(sessions.fail(&first.viewer.job_id, Failure::StartupTimeout, 30));
        assert_eq!(Failure::StartupTimeout.code(), "startup_timeout");
        assert_eq!(
            sessions
                .get(&p, &first.viewer.id, 30)
                .unwrap()
                .error_code
                .as_deref(),
            Some("startup_timeout")
        );
        assert!(!sessions.ready(&first.viewer.job_id, 30));
    }
    #[test]
    fn fallback_plans_charge_physical_inputs_and_hold_them_until_teardown() {
        let p = principal("one", "family");
        let mut sessions = Sessions::default();
        let source = request("family");
        let mut fallback = plan();
        fallback.shared_ingest = false;
        let first = sessions.reserve(&p, &source, &fallback, "one", 0).unwrap();
        let same = sessions.reserve(&p, &source, &fallback, "same", 0).unwrap();
        assert!(!same.start_job);
        assert_eq!(same.viewer.job_id, first.viewer.job_id);
        let mut distinct = fallback.clone();
        distinct.video_mode = "encode".into();
        distinct.mode = "transcode".into();
        let second = sessions.reserve(&p, &source, &distinct, "two", 0).unwrap();
        assert!(second.start_job);
        assert_eq!(sessions.available(&p, 0).inputs, 0);
        let mut third = distinct.clone();
        third.width = 640;
        assert_eq!(
            sessions
                .reserve(&p, &source, &third, "three", 1)
                .unwrap_err(),
            "input_capacity"
        );
        sessions.release(&p, &first.viewer.id, 1).unwrap();
        sessions.release(&p, &same.viewer.id, 1).unwrap();
        sessions.reap(16, &BTreeSet::new());
        assert_eq!(
            sessions
                .reserve(&p, &source, &third, "three", 16)
                .unwrap_err(),
            "input_capacity"
        );
        sessions.finish_stop(&first.viewer.job_id);
        assert!(
            sessions
                .reserve(&p, &source, &third, "three", 17)
                .unwrap()
                .start_job
        );
        let serialized = serde_json::to_string(&fallback).unwrap();
        assert!(!serialized.contains("shared_ingest"));
    }
    #[test]
    fn vod_output_pipelines_cannot_claim_realtime_input_sharing() {
        let mut p = principal("one", "family");
        p.key.spec.quotas.inputs = 1;
        let mut source = request("family");
        source.input.live = false;
        let mut sessions = Sessions::default();
        sessions.reserve(&p, &source, &plan(), "first", 0).unwrap();
        let mut other = plan();
        other.width = 640;
        other.video_mode = "encode".into();
        assert_eq!(
            sessions
                .reserve(&p, &source, &other, "second", 1)
                .unwrap_err(),
            "input_capacity"
        );
    }
    #[test]
    fn cleanup_retains_key_capacity_even_for_a_different_input() {
        let mut p = principal("one", "family");
        p.key.spec.quotas.inputs = 1;
        let mut sessions = Sessions::default();
        let first = sessions
            .reserve(&p, &request("family"), &plan(), "a", 0)
            .unwrap();
        sessions.ready(&first.viewer.job_id, 1);
        sessions.release(&p, &first.viewer.id, 2).unwrap();
        sessions.reap(17, &BTreeSet::new());
        assert_eq!(
            sessions.available(&p, 17).inputs,
            0,
            "cleanup must remain charged in capacity hints"
        );
        let mut next = request("family");
        next.input.url.push_str("/other");
        assert_eq!(
            sessions.reserve(&p, &next, &plan(), "b", 17).unwrap_err(),
            "input_capacity"
        );
        sessions.finish_stop(&first.viewer.job_id);
        assert_eq!(sessions.available(&p, 18).inputs, 1);
        assert!(sessions.reserve(&p, &next, &plan(), "b", 18).is_ok());
    }

    #[test]
    fn media_capabilities_are_viewer_scoped_revocable_and_do_not_renew() {
        let bootstrap = "test-bootstrap-key-long-enough-for-fixture";
        let credentials = Credentials::from_connection(
            rusqlite::Connection::open_in_memory().unwrap(),
            bootstrap,
        )
        .unwrap();
        let issued = credentials
            .issue(bootstrap, principal("template", "family").key.spec, 0)
            .unwrap();
        let p = credentials.authenticate(&issued.secret, 0).unwrap();
        let mut sessions = Sessions::default();
        let one = sessions
            .reserve(&p, &request("family"), &plan(), "one", 0)
            .unwrap()
            .viewer;
        let two = sessions
            .reserve(&p, &request("family"), &plan(), "two", 0)
            .unwrap()
            .viewer;
        let old = sessions.issue_media(&p, &one.id, 0).unwrap();
        assert!(!format!("{old:?}").contains(&old.token));
        assert!(sessions
            .authorize_media(&credentials, &one.id, &old.token, 0)
            .is_err());
        assert!(sessions.ready(&one.job_id, 1));
        let fresh = sessions.issue_media(&p, &one.id, 1).unwrap();
        let second = sessions.issue_media(&p, &two.id, 1).unwrap();
        assert!(sessions
            .authorize_media(&credentials, &one.id, &old.token, 1)
            .is_err());
        assert!(sessions
            .authorize_media(&credentials, &two.id, &fresh.token, 1)
            .is_err());
        assert!(sessions
            .authorize_media(&credentials, &one.id, &issued.secret, 1)
            .is_err());
        assert!(credentials.authenticate(&fresh.token, 1).is_err());
        assert_eq!(
            sessions
                .authorize_media(&credentials, &one.id, &fresh.token, 59)
                .unwrap(),
            one.job_id
        );
        assert!(sessions
            .authorize_media(&credentials, &one.id, &fresh.token, 60)
            .is_err());
        sessions.renew(&p, &two.id, 59).unwrap();
        assert!(sessions
            .authorize_media(&credentials, &two.id, &second.token, 60)
            .is_ok());
        // Revocation works before the background reaper or explicit revoke hook.
        credentials.revoke(bootstrap, &p.key.id).unwrap();
        assert!(sessions
            .authorize_media(&credentials, &two.id, &second.token, 60)
            .is_err());
    }

    #[test]
    fn media_for_a_failed_job_answers_its_failure_only_to_the_viewer_credential() {
        let bootstrap = "test-bootstrap-key-long-enough-for-fixture";
        let credentials = Credentials::from_connection(
            rusqlite::Connection::open_in_memory().unwrap(),
            bootstrap,
        )
        .unwrap();
        let issued = credentials
            .issue(bootstrap, principal("template", "family").key.spec, 0)
            .unwrap();
        let p = credentials.authenticate(&issued.secret, 0).unwrap();
        let mut sessions = Sessions::default();
        let one = sessions
            .reserve(&p, &request("family"), &plan(), "one", 0)
            .unwrap()
            .viewer;
        let two = sessions
            .reserve(&p, &request("family"), &plan(), "two", 0)
            .unwrap()
            .viewer;
        assert_eq!(one.job_id, two.job_id);
        assert!(sessions.ready(&one.job_id, 1));
        let token = sessions.issue_media(&p, &one.id, 1).unwrap();
        let other = sessions.issue_media(&p, &two.id, 1).unwrap();
        assert!(sessions.fail(&one.job_id, Failure::ProcessingFailed, 2));
        assert_eq!(
            sessions.authorize_media(&credentials, &one.id, &token.token, 2),
            Err("processing_failed")
        );
        assert_eq!(
            sessions.authorize_media(&credentials, &one.id, &other.token, 2),
            Err("media_unauthorized")
        );
        assert!(sessions.renew(&p, &one.id, 2).is_err());
        credentials.revoke(bootstrap, &p.key.id).unwrap();
        assert_eq!(
            sessions.authorize_media(&credentials, &one.id, &token.token, 2),
            Err("media_unauthorized")
        );
    }

    #[test]
    fn failed_jobs_deny_late_ready_and_retain_capacity_until_teardown() {
        let p = principal("one", "family");
        let mut sessions = Sessions::default();
        let one = sessions
            .reserve(&p, &request("family"), &plan(), "one", 0)
            .unwrap()
            .viewer;
        let two = sessions
            .reserve(&p, &request("family"), &plan(), "two", 0)
            .unwrap()
            .viewer;
        assert!(sessions.fail(&one.job_id, Failure::SourceConnectionLimit, 1));
        assert!(!sessions.fail(&one.job_id, Failure::ProcessingFailed, 2));
        assert!(!sessions.ready(&one.job_id, 2));
        for viewer in [one.clone(), two] {
            let state = sessions.get(&p, &viewer.id, 2).unwrap();
            assert_eq!(state.status, Status::Failed);
            assert_eq!(state.error_code.as_deref(), Some("source_connection_limit"));
            assert!(sessions.issue_media(&p, &viewer.id, 2).is_err());
            assert!(sessions.renew(&p, &viewer.id, 2).is_err());
        }
        assert_eq!(
            sessions
                .reserve(&p, &request("family"), &plan(), "three", 2)
                .unwrap_err(),
            "input_cleanup_pending"
        );
        assert!(sessions.finish_stop(&one.job_id));
        assert!(
            sessions
                .reserve(&p, &request("family"), &plan(), "three", 3)
                .unwrap()
                .start_job
        );
    }
    #[test]
    fn prepared_viewer_holds_a_renewable_lease_without_input_or_output() {
        let p = principal("one", "family");
        let mut sessions = Sessions::default();
        let prepared = sessions.prepare(&p, &request("family"), "pre", 0).unwrap();
        assert_eq!(prepared.status, Status::Prepared);
        assert_eq!(prepared.job_id, "");
        let available = sessions.available(&p, 0);
        assert_eq!(available.inputs, 2);
        assert_eq!(available.outputs, 3);
        assert_eq!(available.viewers, 9);
        let renewed = sessions.renew(&p, &prepared.id, 20).unwrap();
        assert_eq!(renewed.status, Status::Prepared);
        assert!(renewed.expires_at >= 80);
        let reservation = sessions
            .activate(&p, &prepared.id, &plan(), None, 21)
            .unwrap();
        assert!(reservation.start_job);
        assert_eq!(reservation.viewer.id, prepared.id);
        assert_eq!(reservation.viewer.status, Status::Starting);
        let available = sessions.available(&p, 21);
        assert_eq!(available.inputs, 1);
        assert_eq!(available.outputs, 2);
    }
    #[test]
    fn expired_or_released_prepared_viewers_cannot_activate() {
        let p = principal("one", "family");
        let mut sessions = Sessions::default();
        let expired = sessions.prepare(&p, &request("family"), "e", 0).unwrap();
        sessions.reap(61, &BTreeSet::new());
        assert_eq!(
            sessions.get(&p, &expired.id, 61).unwrap().status,
            Status::Expired
        );
        assert!(sessions
            .activate(&p, &expired.id, &plan(), None, 62)
            .is_err());
        let released = sessions.prepare(&p, &request("family"), "r", 62).unwrap();
        sessions.release(&p, &released.id, 62).unwrap();
        assert!(sessions
            .activate(&p, &released.id, &plan(), None, 63)
            .is_err());
    }
    #[test]
    fn prepare_reuses_idempotency_and_activate_replays_the_same_viewer() {
        let p = principal("one", "family");
        let mut sessions = Sessions::default();
        let first = sessions.prepare(&p, &request("family"), "same", 0).unwrap();
        let replay = sessions.prepare(&p, &request("family"), "same", 1).unwrap();
        assert_eq!(first.id, replay.id);
        assert_eq!(replay.status, Status::Prepared);
        let reservation = sessions
            .activate(&p, &first.id, &plan(), None, 2)
            .unwrap();
        assert_eq!(reservation.viewer.id, first.id);
        assert_eq!(sessions.available(&p, 2).viewers, 9);
    }

    #[test]
    fn new_vod_encode_reclaims_only_same_owners_other_idle_vod_encodes() {
        let mut owner = principal("owner", "family");
        owner.key.spec.quotas.inputs = 6;
        owner.key.spec.quotas.outputs = 6;
        let other = principal("other", "family");
        let mut sessions = Sessions::default();

        let encode_plan = |position_micros: u64| ExecutionPlan {
            mode: "transcode".into(),
            video_mode: "encode".into(),
            audio_mode: "encode".into(),
            position_micros,
            shared_ingest: false,
            ..plan()
        };
        let copy_plan = |position_micros: u64| ExecutionPlan {
            position_micros,
            shared_ingest: false,
            ..plan()
        };
        let vod_req = |suffix: &str, position_seconds: f64| {
            let mut req = request("family");
            req.input.live = false;
            req.input.url.push_str(suffix);
            req.position_seconds = position_seconds;
            req
        };

        let owner_encode = sessions
            .reserve(&owner, &vod_req("/movie-a", 0.0), &encode_plan(0), "a-0", 0)
            .unwrap();
        let owner_copy = sessions
            .reserve(&owner, &vod_req("/copy", 0.0), &copy_plan(0), "copy-0", 0)
            .unwrap();
        let owner_active = sessions
            .reserve(&owner, &vod_req("/active", 0.0), &encode_plan(0), "active-0", 0)
            .unwrap();
        let other_encode = sessions
            .reserve(&other, &vod_req("/other", 0.0), &encode_plan(0), "other-0", 0)
            .unwrap();
        for job in [
            &owner_encode.viewer.job_id,
            &owner_copy.viewer.job_id,
            &owner_active.viewer.job_id,
            &other_encode.viewer.job_id,
        ] {
            assert!(sessions.ready(job, 1));
        }

        sessions.release(&owner, &owner_copy.viewer.id, 2).unwrap();
        sessions.release(&other, &other_encode.viewer.id, 2).unwrap();

        sessions.release(&owner, &owner_encode.viewer.id, 2).unwrap();
        assert_eq!(sessions.stopping_jobs(), vec![owner_encode.viewer.job_id.clone()]);
        assert!(sessions.finish_stop(&owner_encode.viewer.job_id));

        sessions.release(&owner, &owner_active.viewer.id, 3).unwrap();
        assert!(sessions.stopping_jobs().is_empty());

        assert!(!sessions.stop_idle_vod_encodes_except(
            &owner,
            &vod_req("/active", 0.0),
            &encode_plan(0),
        ));
        let rejoined = sessions
            .reserve(&owner, &vod_req("/active", 0.0), &encode_plan(0), "active-rejoin", 4)
            .unwrap();
        assert!(!rejoined.start_job);
        assert_eq!(rejoined.viewer.job_id, owner_active.viewer.job_id);

        sessions.release(&owner, &rejoined.viewer.id, 5).unwrap();
        assert!(!sessions.stop_idle_vod_encodes_except(
            &owner,
            &vod_req("/copy-2", 0.0),
            &copy_plan(0),
        ));
        let copy_next = sessions
            .reserve(&owner, &vod_req("/copy-2", 0.0), &copy_plan(0), "copy-2", 6)
            .unwrap();
        assert!(sessions.stopping_jobs().is_empty());
        assert!(sessions.ready(&copy_next.viewer.job_id, 6));

        let sought = sessions
            .reserve(
                &owner,
                &vod_req("/active", 60.0),
                &encode_plan(60_000_000),
                "active-seek",
                7,
            )
            .unwrap();
        assert!(sought.start_job);
        assert!(sought.stopped_idle);
        assert_eq!(sessions.stopping_jobs(), vec![owner_active.viewer.job_id.clone()]);
        assert!(sessions.finish_stop(&owner_active.viewer.job_id));

        let rejoin_copy = sessions
            .reserve(&owner, &vod_req("/copy", 0.0), &copy_plan(0), "copy-rejoin", 8)
            .unwrap();
        assert!(!rejoin_copy.start_job);
        assert_eq!(rejoin_copy.viewer.job_id, owner_copy.viewer.job_id);
        let rejoin_other = sessions
            .reserve(&other, &vod_req("/other", 0.0), &encode_plan(0), "other-rejoin", 8)
            .unwrap();
        assert!(!rejoin_other.start_job);
        assert_eq!(rejoin_other.viewer.job_id, other_encode.viewer.job_id);
    }

    #[test]
    fn global_output_pressure_does_not_evict_on_a_viewer_refusal() {
        let mut owner = principal("owner", "family");
        owner.key.spec.quotas.viewers = 1;
        let other = principal("other", "family");
        let mut sessions = Sessions::with_output_limit(2);
        let mut vod = request("family");
        vod.input.live = false;
        let current = sessions
            .reserve(&owner, &vod, &plan(), "watching", 0)
            .unwrap();
        assert!(sessions.ready(&current.viewer.job_id, 0));
        vod.input.url.push_str("/other");
        let idle = sessions.reserve(&other, &vod, &plan(), "idle", 0).unwrap();
        assert!(sessions.ready(&idle.viewer.job_id, 0));
        sessions.release(&other, &idle.viewer.id, 1).unwrap();
        vod.input.url.push_str("/unavailable");
        assert_eq!(
            sessions.reclaim_for_output(&owner, &vod, &plan(), 2, None, false),
            Err("viewer_capacity")
        );
        assert_eq!(
            sessions
                .reserve(&owner, &vod, &plan(), "another", 2)
                .unwrap_err(),
            "viewer_capacity"
        );
        assert!(sessions.stopping_jobs().is_empty());
    }

    #[test]
    fn global_output_pressure_reclaims_an_encoder_only_when_it_can_make_room() {
        let owner = principal("owner", "family");
        let other = principal("other", "family");
        let mut sessions = Sessions::with_output_limit(2);
        sessions.limit_video_encodes(Some(1));
        let mut vod = request("family");
        vod.input.live = false;
        let encoding = ExecutionPlan {
            video_mode: "encode".into(),
            ..plan()
        };
        let copy = sessions.reserve(&owner, &vod, &plan(), "copy", 0).unwrap();
        assert!(sessions.ready(&copy.viewer.job_id, 0));
        sessions.release(&owner, &copy.viewer.id, 1).unwrap();
        vod.input.url.push_str("/other");
        let encoder = sessions
            .reserve(&other, &vod, &encoding, "encoder", 1)
            .unwrap();
        assert!(sessions.ready(&encoder.viewer.job_id, 1));
        vod.input.url.push_str("/new");
        assert!(sessions
            .reclaim_for_output(&owner, &vod, &encoding, 2, None, false)
            .unwrap()
            .is_empty());
        assert!(sessions.stopping_jobs().is_empty());
        sessions.release(&other, &encoder.viewer.id, 3).unwrap();
        assert!(!sessions
            .reclaim_for_output(&owner, &vod, &encoding, 4, None, false)
            .unwrap()
            .is_empty());
        assert_eq!(
            sessions.stopping_jobs(),
            vec![encoder.viewer.job_id.clone()]
        );
        assert!(sessions.finish_stop(&encoder.viewer.job_id));
        assert!(
            sessions
                .reserve(&owner, &vod, &encoding, "new", 5)
                .unwrap()
                .start_job
        );
    }

    #[test]
    fn global_output_pressure_reclaims_one_idle_vod_and_waits_for_teardown() {
        let owner = principal("owner", "family");
        let other = principal("other", "family");
        let mut sessions = Sessions::with_output_limit(2);
        let mut req = request("family");
        req.input.live = false;
        let first = sessions.reserve(&other, &req, &plan(), "first", 0).unwrap();
        req.input.url.push_str("/second");
        let second = sessions
            .reserve(&owner, &req, &plan(), "second", 0)
            .unwrap();
        req.input.url.push_str("/different");
        assert_eq!(
            sessions
                .reserve(&owner, &req, &plan(), "different", 0)
                .unwrap_err(),
            "output_capacity"
        );
        assert!(sessions
            .reclaim_for_output(&owner, &req, &plan(), 0, None, false)
            .unwrap()
            .is_empty());
        assert!(sessions.ready(&first.viewer.job_id, 0));
        assert!(sessions.ready(&second.viewer.job_id, 0));
        sessions.release(&other, &first.viewer.id, 1).unwrap();
        sessions.release(&owner, &second.viewer.id, 2).unwrap();
        assert!(!sessions
            .reclaim_for_output(&owner, &req, &plan(), 3, None, false)
            .unwrap()
            .is_empty());
        assert_eq!(sessions.stopping_jobs(), vec![second.viewer.job_id.clone()]);
        assert_eq!(
            sessions
                .reserve(&owner, &req, &plan(), "different", 3)
                .unwrap_err(),
            "output_capacity"
        );
        assert!(sessions.finish_stop(&second.viewer.job_id));
        let replacement = sessions
            .reserve(&owner, &req, &plan(), "different", 4)
            .unwrap();
        assert!(replacement.start_job);
        assert_eq!(sessions.job_count(), 2);
        req.input.url.push_str("/another");
        assert!(!sessions
            .reclaim_for_output(&owner, &req, &plan(), 5, None, false)
            .unwrap()
            .is_empty());
        assert_eq!(sessions.stopping_jobs(), vec![first.viewer.job_id]);
    }

    #[test]
    fn global_output_pressure_never_reclaims_a_live_output_for_vod() {
        let owner = principal("owner", "family");
        let mut sessions = Sessions::with_output_limit(1);
        let mut req = request("family");
        let live = sessions.reserve(&owner, &req, &plan(), "live", 0).unwrap();
        assert!(sessions.ready(&live.viewer.job_id, 0));
        sessions.release(&owner, &live.viewer.id, 1).unwrap();
        req.input.live = false;
        assert!(sessions
            .reclaim_for_output(&owner, &req, &plan(), 2, None, false)
            .unwrap()
            .is_empty());
        assert!(sessions.stopping_jobs().is_empty());
    }

    #[test]
    fn a_keys_input_quota_cannot_evict_another_keys_idle_output() {
        let mut sessions = Sessions::default();
        let mut viewer = principal("viewer", "family");
        viewer.key.spec.quotas.inputs = 1;
        let other = principal("other", "family");
        let mut vod = request("family");
        vod.input.live = false;
        let playing = sessions
            .reserve(&viewer, &vod, &plan(), "playing", 0)
            .unwrap();
        assert!(sessions.ready(&playing.viewer.job_id, 1));
        vod.input.url.push_str("/other");
        let idle = sessions.reserve(&other, &vod, &plan(), "idle", 1).unwrap();
        assert!(sessions.ready(&idle.viewer.job_id, 2));
        sessions.release(&other, &idle.viewer.id, 3).unwrap();
        vod.input.url.push_str("/new");
        assert!(!sessions.reclaim_idle_vod_for_capacity(&viewer, &vod, 4));
        assert_eq!(
            sessions.check_source_admission(&viewer, &vod, 4),
            Err("input_capacity")
        );
        assert!(sessions.stopping_jobs().is_empty());
    }

    #[test]
    fn reclaim_idle_vod_for_capacity_evicts_oldest_idle_copy_when_full_and_preserves_rejoin_when_available() {
        let mut sessions = Sessions::default();
        let owner = Principal {
            key: crate::credentials::KeyRecord {
                id: "k_owner".into(),
                spec: crate::credentials::KeySpec {
                    label: "owner".into(),
                    namespaces: vec!["family".into()],
                    scopes: vec![Scope::Create, Scope::Read, Scope::Renew, Scope::Release],
                    quotas: crate::credentials::Quotas {
                        inputs: 2,
                        outputs: 2,
                        viewers: 4,
                    },
                    expires_at: None,
                },
                created_at: 0,
                revoked: false,
            },
        };
        let vod_req = |suffix: &str| {
            let mut req = request("family");
            req.input.live = false;
            req.input.url.push_str(suffix);
            req
        };
        let copy_plan = ExecutionPlan {
            mode: "remux".into(),
            format: "hls".into(),
            video_mode: "copy".into(),
            audio_mode: "copy".into(),
            video_codec: "h264".into(),
            audio_codec: Some("aac".into()),
            width: 1920,
            height: 1080,
            audio_track: Some(1),
            subtitle_track: None,
            position_micros: 0,
            segmentation: "hls".into(),
            shareable: true,
            shared_ingest: false,
        };

        // 1 of 2 inputs used and idle: capacity is NOT full, so nothing is reclaimed
        // and normal idle-grace rejoin stays intact.
        let first = sessions
            .reserve(&owner, &vod_req("/movie-1"), &copy_plan, "m1", 0)
            .unwrap();
        assert!(sessions.ready(&first.viewer.job_id, 1));
        sessions.release(&owner, &first.viewer.id, 2).unwrap();
        assert!(
            !sessions.reclaim_idle_vod_for_capacity(&owner, &vod_req("/movie-2"), 3),
            "must not evict idle VOD jobs when capacity is still available"
        );
        let rejoined = sessions
            .reserve(&owner, &vod_req("/movie-1"), &copy_plan, "m1-rejoin", 3)
            .unwrap();
        assert!(!rejoined.start_job);
        assert_eq!(rejoined.viewer.job_id, first.viewer.job_id);
        sessions.release(&owner, &rejoined.viewer.id, 4).unwrap();

        // Fill the 2nd input with another idle VOD copy job (newer idle_since=6 vs 4).
        let second = sessions
            .reserve(&owner, &vod_req("/movie-2"), &copy_plan, "m2", 5)
            .unwrap();
        assert!(sessions.ready(&second.viewer.job_id, 5));
        sessions.release(&owner, &second.viewer.id, 6).unwrap();

        // Without reclamation, a 3rd VOD source hits input_capacity.
        assert_eq!(
            sessions
                .reserve(&owner, &vod_req("/movie-3"), &copy_plan, "m3-before", 7)
                .unwrap_err(),
            "input_capacity"
        );

        // Reclaiming for capacity evicts ONLY the oldest idle VOD copy job (movie-1).
        assert!(sessions.reclaim_idle_vod_for_capacity(&owner, &vod_req("/movie-3"), 7));
        assert_eq!(sessions.stopping_jobs(), vec![first.viewer.job_id.clone()]);
        assert!(sessions.finish_stop(&first.viewer.job_id));

        // Now movie-3 admits cleanly AND movie-2 still rejoins within its idle grace!
        let third = sessions
            .reserve(&owner, &vod_req("/movie-3"), &copy_plan, "m3-after", 7)
            .unwrap();
        assert!(third.start_job);
        let rejoin_second = sessions
            .reserve(&owner, &vod_req("/movie-2"), &copy_plan, "m2-rejoin", 7)
            .unwrap();
        assert!(!rejoin_second.start_job);
        assert_eq!(rejoin_second.viewer.job_id, second.viewer.job_id);
    }
}
