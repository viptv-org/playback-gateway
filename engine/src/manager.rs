use super::*;

async fn log_engine_exit(id: &str, status: std::process::ExitStatus, session: &mut Session) {
    let reason = match session.diagnostics.as_mut() {
        Some(tail) => tail.reason().await,
        None => failure::classify(b""),
    };
    log_reason(id, status, &reason);
}

fn log_reason(id: &str, status: std::process::ExitStatus, reason: &failure::Reason) {
    if status.success() {
        tracing::warn!(engine_id = %id, exit_code = ?status.code(), reason = reason.category, detail = %reason.detail, "Live playback engine ended");
    } else {
        tracing::warn!(engine_id = %id, exit_code = ?status.code(), exit_meaning = failure::exit_meaning(status.code()), reason = reason.category, detail = %reason.detail, "Playback engine failed");
    }
}

pub struct PlaybackManager {
    pub(super) config: Config,
    pub(super) slots: Arc<Semaphore>,
    pub(super) subtitle_analysis: Arc<Semaphore>,
    pub(super) subtitle_activity_cache: Mutex<Option<(String, Vec<(i64, bool)>)>>,
    pub(super) preparation_slots: Arc<Semaphore>,
    pub(super) sessions: Mutex<HashMap<String, Session>>,
    pub(super) watchdog_cleanup: Mutex<()>,
    rejected_segments: std::sync::Mutex<std::collections::VecDeque<String>>,
    pub(super) probe_cache: Mutex<HashMap<[u8; 32], ProbeCacheEntry>>,
    pub(super) probe_flights: Mutex<HashMap<[u8; 32], std::sync::Weak<Mutex<()>>>>,
    pub(super) ingests: ingest::IngestRegistry,
    pub(super) ingest_flights: ingest::IngestFlights,
    pub(super) ingest_slots: Arc<Semaphore>,
    pub(super) replay_max_bytes: u64,
    pub(super) lifecycle: RwLock<()>,
    pub(super) initialized: OnceCell<()>,
    pub(super) filters: OnceCell<HashSet<String>>,
    pub(super) qsv_device: Option<PathBuf>,
    pub(super) qsv_ready: OnceCell<hardware::Qsv>,
    pub(super) bgra_cache_ready: OnceCell<bool>,
    pub(super) vaapi_device: Option<PathBuf>,
    pub(super) vaapi_ready: OnceCell<hardware::Vaapi>,
    /// A VAAPI pipeline that failed on a real stream downgrades VAAPI for the
    /// process lifetime: later sessions plan straight onto the remaining GPU
    /// path instead of paying the same failing pipeline first every time.
    pub(super) vaapi_failed: AtomicBool,
    pub(super) cleanup_tasks: CleanupTasks,
    pub(super) upstreams: Arc<upstream::Upstreams>,
}
pub struct SampleLimits {
    pub seconds: u64,
    pub startup_seconds: u64,
    pub budget_seconds: u64,
    pub max_bytes: usize,
}

impl PlaybackManager {
    pub fn new(config: Config) -> Arc<Self> {
        Self::new_with_qsv(config, None)
    }
    pub fn upstream_connections(&self) -> usize {
        self.upstreams.total()
    }
    pub fn source_upstream_connections(&self, source: &str) -> usize {
        self.upstreams.source_open(source)
    }
    pub fn available_output_slots(&self) -> usize {
        self.slots.available_permits()
    }
    pub fn output_limit(&self) -> usize {
        self.config.max_sessions
    }
    pub fn segment_limit_exceeded(&self, id: &str) -> bool {
        self.rejected_segments
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .any(|rejected| rejected == id)
    }
    pub async fn copied_hls_incompatible(&self, id: &str) -> bool {
        let output = self.sessions.lock().await.get(id).and_then(|session| {
            Some((session.dir.clone(), session.throttle.copied.as_ref()?.demuxed))
        });
        if let Some((dir, demuxed)) = output {
            if hls::check_copied_hls(&dir, demuxed, None).await == Err(hls::CacheFailure::SegmentLimit) {
                return true;
            }
        }
        self.segment_limit_exceeded(id)
    }
    /// Existing capacity/readiness projection, not a reservation or hard bound.
    pub fn media_storage_available(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let mut path = self.config.root.as_path();
            while !path.exists() {
                let Some(parent) = path.parent() else {
                    return false;
                };
                path = parent;
            }
            let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
                return false;
            };
            let mut status = std::mem::MaybeUninit::<libc::statvfs>::uninit();
            if unsafe { libc::statvfs(path.as_ptr(), status.as_mut_ptr()) } != 0 {
                return false;
            }
            let status = unsafe { status.assume_init() };
            status.f_flag & libc::ST_RDONLY == 0
                && status.f_bavail.saturating_mul(status.f_frsize) >= 4096
        }
        #[cfg(not(unix))]
        {
            true
        }
    }

    pub fn new_with_qsv(config: Config, qsv_device: Option<PathBuf>) -> Arc<Self> {
        Self::new_with_hardware(config, qsv_device, None)
    }

    /// `vaapi_device` enables VAAPI transcoding (any vendor). A Quick Sync
    /// device alone is also checked for VAAPI HDR tone mapping, since it is
    /// the same render node.
    pub fn new_with_hardware(
        config: Config,
        qsv_device: Option<PathBuf>,
        vaapi_device: Option<PathBuf>,
    ) -> Arc<Self> {
        Self::new_with_hardware_and_replay_budget(
            config,
            qsv_device,
            vaapi_device,
            256 * 1024 * 1024,
        )
    }
    /// Operator resource budget, never a client quality constraint. The Docker
    /// filesystem limit remains independent and covers all output writers too.
    pub fn new_with_hardware_and_replay_budget(
        config: Config,
        qsv_device: Option<PathBuf>,
        vaapi_device: Option<PathBuf>,
        replay_max_bytes: u64,
    ) -> Arc<Self> {
        let interval = config
            .ttl
            .min(Duration::from_secs(1))
            .max(Duration::from_millis(100));
        let manager = Arc::new(Self {
            slots: Arc::new(Semaphore::new(config.max_sessions)),
            subtitle_analysis: Arc::new(Semaphore::new(1)),
            subtitle_activity_cache: Mutex::new(None),
            preparation_slots: Arc::new(Semaphore::new(config.max_sessions.max(1))),
            sessions: Mutex::new(HashMap::new()),
            watchdog_cleanup: Mutex::new(()),
            rejected_segments: Default::default(),
            probe_cache: Mutex::new(HashMap::new()),
            probe_flights: Mutex::new(HashMap::new()),
            ingests: Mutex::new(HashMap::new()),
            ingest_flights: Mutex::new(HashMap::new()),
            ingest_slots: Arc::new(Semaphore::new(config.max_sessions)),
            replay_max_bytes,
            config,
            lifecycle: RwLock::new(()),
            initialized: OnceCell::new(),
            filters: OnceCell::new(),
            qsv_device,
            qsv_ready: OnceCell::new(),
            bgra_cache_ready: OnceCell::new(),
            vaapi_device,
            vaapi_ready: OnceCell::new(),
            vaapi_failed: AtomicBool::new(false),
            cleanup_tasks: Arc::new(std::sync::Mutex::new(Vec::new())),
            upstreams: Arc::default(),
        });
        let weak = Arc::downgrade(&manager);
        tokio::spawn(async move {
            if let Some(manager) = weak.upgrade() {
                let _lifecycle = manager.lifecycle.read().await;
                let _ = manager.accel().await;
                if manager.initialize().await.is_err() {
                    tracing::warn!("Playback startup cleanup could not finish");
                }
            }
            loop {
                sleep(interval).await;
                let Some(manager) = weak.upgrade() else { break };
                manager.reap().await;
            }
        });
        // Separate from the reaper: how far an encoder overshoots its pause
        // point is bounded by how often it is checked, not by the session TTL.
        let weak = Arc::downgrade(&manager);
        tokio::spawn(async move {
            loop {
                sleep(HLS_THROTTLE_TICK).await;
                let Some(manager) = weak.upgrade() else { break };
                manager.throttle().await;
            }
        });
        manager
    }

    /// Suspend on-demand encoders that ran too far ahead of their viewers and
    /// resume them as the viewers catch up.
    pub(super) async fn throttle(&self) {
        let _lifecycle = self.lifecycle.read().await;
        let mut sessions = self.sessions.lock().await;
        for session in sessions.values_mut() {
            if !session.throttle.enabled {
                continue;
            }
            if let Some(stream) = &session.stream {
                let Some(child) = session.child.as_mut() else {
                    continue;
                };
                if !matches!(child.try_wait(), Ok(None)) {
                    continue;
                }
                let (produced, consumed) = stream.times();
                session.throttle.apply_ahead(child, produced - consumed);
                continue;
            }
            // Prefix cleanup tracks the viewer, not the producer: it must
            // keep running after a fast producer has already exited.
            hls::reclaim_vod_prefix(&session.dir, &mut session.throttle).await;
            let Some(child) = session.child.as_mut() else {
                continue;
            };
            if !matches!(child.try_wait(), Ok(None)) {
                continue;
            }
            let ahead = session.throttle.ahead();
            session.throttle.apply_ahead(child, ahead);
        }
    }

    pub async fn initialize(&self) -> Result<(), String> {
        self.initialized
            .get_or_try_init(|| cleanup_orphans(&self.config.root))
            .await
            .map(|_| ())
    }

    pub(super) async fn bgra_cache_available(&self) -> bool {
        if let Some(qsv) = self.qsv_ready.get().filter(|qsv| qsv.encode) {
            return qsv.bgra_cache;
        }
        *self
            .bgra_cache_ready
            .get_or_init(|| hardware::bgra_cache_usable(&self.config.ffmpeg))
            .await
    }

    pub(super) async fn qsv_available(&self) -> hardware::Qsv {
        *self
            .qsv_ready
            .get_or_init(|| async {
                let Some(device) = &self.qsv_device else {
                    return hardware::Qsv::default();
                };
                let ready = hardware::qsv(&self.config.ffmpeg, device).await;
                tracing::info!(
                    ready = ready.encode,
                    decoders = %ready.decode.summary(),
                    opencl = ready.opencl,
                    placebo = ready.placebo,
                    bgra_cache = ready.bgra_cache,
                    deinterlace = ready.deinterlace,
                    "Intel Quick Sync startup check"
                );
                ready
            })
            .await
    }
    /// The device the VAAPI pipelines open: the explicit VAAPI device, else the
    /// Quick Sync render node (checked for VPP tone mapping only).
    pub(super) fn vaapi_path(&self) -> Option<&PathBuf> {
        self.vaapi_device.as_ref().or(self.qsv_device.as_ref())
    }

    pub(super) async fn vaapi_available(&self) -> hardware::Vaapi {
        *self
            .vaapi_ready
            .get_or_init(|| async {
                let Some(device) = self.vaapi_path() else {
                    return hardware::Vaapi::default();
                };
                let ready =
                    hardware::vaapi(&self.config.ffmpeg, device, self.vaapi_device.is_some()).await;
                tracing::info!(
                    encode = ready.encode,
                    decoders = %ready.decode.summary(),
                    tonemap = ready.tonemap,
                    placebo = ready.placebo,
                    vulkan_hevc = ready.vulkan_hevc,
                    vulkan_av1 = ready.vulkan_av1,
                    deinterlace = ready.deinterlace,
                    "VAAPI startup check"
                );
                ready
            })
            .await
    }

    pub(super) async fn accel(&self) -> hardware::Accel {
        let qsv = self.qsv_available().await;
        let vaapi = if qsv.encode {
            hardware::Vaapi::default()
        } else {
            self.vaapi_available().await
        };
        let vaapi_profile = std::env::var("VAAPI_PROFILE");
        let profile = if qsv.encode {
            match std::env::var("QSV_PROFILE").as_deref() {
                Ok("b50") if qsv.opencl => hardware::Profile::B50OpenCl,
                Ok("b50") => hardware::Profile::B50,
                Ok("uhd630") if qsv.bgra_cache => hardware::Profile::Uhd630Cache,
                Ok("uhd630") => hardware::Profile::Uhd630,
                _ => hardware::Profile::Generic,
            }
        } else if vaapi.encode {
            match vaapi_profile.as_deref() {
                Ok("vaapi") => hardware::Profile::VaapiOnly,
                Ok("throughput" | "rx7900xt-throughput")
                    if vaapi.vulkan_hevc || vaapi.vulkan_av1 =>
                {
                    hardware::Profile::RadeonThroughput
                }
                Ok("rx7900xt") if vaapi.vulkan_hevc || vaapi.vulkan_av1 => hardware::Profile::Radeon,
                _ => hardware::Profile::Generic,
            }
        } else {
            hardware::Profile::Generic
        };
        let mut accel = hardware::Accel {
            qsv,
            profile,
            vaapi,
        };
        // A VAAPI pipeline that failed on a real stream is not retried for the
        // process lifetime: the startup probe's claim is overridden by the
        // observed failure, so later sessions plan straight onto Quick Sync.
        if self.vaapi_failed.load(Ordering::Acquire) && accel.qsv.encode {
            accel.vaapi = hardware::Vaapi::default();
        }
        accel
    }
    /// Record that a VAAPI pipeline failed on a real stream. Called when the
    /// same session exhausts its VAAPI run; never un-sets for this process.
    pub(super) fn note_vaapi_failure(&self) {
        self.vaapi_failed.store(true, Ordering::Release);
    }

    pub fn acceleration_status(&self) -> &'static str {
        if self.qsv_device.is_none() && self.vaapi_device.is_none() {
            return "software";
        }
        match (self.qsv_ready.get(), self.vaapi_ready.get()) {
            (Some(qsv), _) if qsv.encode => "qsv",
            (_, Some(vaapi)) if vaapi.encode => "vaapi",
            (None, _) if self.qsv_device.is_some() => "checking",
            (_, None) if self.vaapi_device.is_some() => "checking",
            _ => "software_fallback",
        }
    }

    /// Device capability only. The playback trace records the final mapper after retries.
    pub fn tone_mapping_status(&self) -> &'static str {
        if let Some(qsv) = self.qsv_ready.get().filter(|qsv| qsv.encode) {
            let legacy = matches!(std::env::var("QSV_PROFILE").as_deref(), Ok("uhd630"));
            if !legacy && qsv.opencl {
                return "opencl";
            }
            if !legacy
                && qsv.placebo
                && self
                    .filters
                    .get()
                    .is_some_and(|filters| filters.contains("libplacebo"))
            {
                return "libplacebo";
            }
            if qsv.bgra_cache
                && self
                    .filters
                    .get()
                    .is_some_and(|filters| filters.contains("lut3d"))
            {
                return "lut3d_cached";
            }
            return "software";
        }
        if self.vaapi_path().is_none() {
            return "software";
        }
        match self.vaapi_ready.get() {
            None => "checking",
            Some(vaapi)
                if (vaapi.vulkan_hevc || vaapi.vulkan_av1)
                    && std::env::var("VAAPI_PROFILE").as_deref() != Ok("vaapi") =>
            {
                "vulkan_placebo"
            }
            Some(vaapi) if vaapi.tonemap => "vaapi",
            Some(vaapi) if vaapi.placebo => "libplacebo",
            Some(_) => "software",
        }
    }

    pub async fn start(
        &self,
        url: String,
        headers: HashMap<String, String>,
        position: f64,
        capabilities: Option<Capabilities>,
        force: bool,
    ) -> Result<PlaybackResponse, String> {
        self.start_with_kind(url, headers, position, capabilities, force, false)
            .await
    }

    pub async fn start_with_kind(
        &self,
        url: String,
        headers: HashMap<String, String>,
        position: f64,
        capabilities: Option<Capabilities>,
        force: bool,
        live: bool,
    ) -> Result<PlaybackResponse, String> {
        self.start_with_permit(url, headers, position, capabilities, force, live, None)
            .await
    }

    /// The caller acquires provider capacity before entry. Keep it across probing,
    /// startup and the complete session lifetime; all error paths release it.
    #[allow(clippy::too_many_arguments)] // Preserve the public playback shim and explicit permit ownership.
    pub async fn start_with_permit(
        &self,
        url: String,
        headers: HashMap<String, String>,
        position: f64,
        capabilities: Option<Capabilities>,
        force: bool,
        live: bool,
        provider_permit: Option<OwnedSemaphorePermit>,
    ) -> Result<PlaybackResponse, String> {
        self.start_with_selection(
            url,
            headers,
            position,
            capabilities,
            force,
            live,
            provider_permit,
            TrackSelection {
                ..Default::default()
            },
        )
        .await
    }

    pub(super) async fn reap(&self) {
        let _lifecycle = self.lifecycle.read().await;
        let _retiring = self.watchdog_cleanup.lock().await;
        let mut exits = HashMap::new();
        let expired = {
            let mut sessions = self.sessions.lock().await;
            let mut ids = Vec::new();
            for (id, session) in sessions.iter_mut() {
                let broken_off = session
                    .source_end
                    .as_ref()
                    .is_some_and(source_end::SourceEnd::cut);
                let (running, failed) = match session.child.as_mut().map(Child::try_wait) {
                    Some(Ok(Some(_))) if broken_off => (false, false),
                    Some(Ok(Some(status))) => {
                        if status.success() && session.source_end.is_some() {
                            self.settle_source_end(session).await;
                        } else if let Some(stream) = &session.stream {
                            stream.complete(status.success());
                        }
                        if !status.success() || session.source_end.is_none() {
                            exits.insert(id.clone(), status);
                        }
                        (false, !status.success())
                    }
                    Some(Ok(None)) => (true, false),
                    Some(Err(_)) => (false, true),
                    None => (false, false),
                };
                // A suspended encoder is idle by design, not stalled.
                let mut require_progress =
                    running && !session.supervised_live && !session.throttle.holding();
                if require_progress && session.stream.is_none() {
                    if let Some(end) = session.source_end.as_mut() {
                        require_progress = false;
                        if !hls::progressing(&session.dir, hls::ON_DEMAND_STALL_LIMIT).await {
                            tracing::warn!(engine_id = %id, "On-demand source stopped answering");
                            end.break_off();
                            if let Some(child) = session.child.as_mut() {
                                let _ = child.start_kill();
                            }
                            session.upstream.take();
                        }
                    }
                }
                let stall_limit = require_progress.then_some(if session.throttle.enabled {
                    hls::ON_DEMAND_STALL_LIMIT
                } else {
                    hls::LIVE_STALL_LIMIT
                });
                let expired = session.touched.elapsed() >= self.config.ttl;
                let cache = if expired || session.direct.is_some() || session.dir.as_os_str().is_empty() {
                    Ok(())
                } else if let Some(copied) = &session.throttle.copied {
                    hls::check_copied_hls(&session.dir, copied.demuxed, stall_limit).await
                } else {
                    hls::check_cache(&session.dir, stall_limit).await
                };
                if session.throttle.copied.is_some() && cache == Err(hls::CacheFailure::SegmentLimit) {
                    // The coordinator checks this after the watchdog has removed the session.
                    let mut rejected = self.rejected_segments.lock().unwrap_or_else(|e| e.into_inner());
                    if rejected.len() >= self.output_limit() {
                        rejected.pop_front();
                    }
                    rejected.push_back(id.clone());
                }
                if expired || failed || cache.is_err() {
                    tracing::warn!(engine_id = %id, ttl_expired = session.touched.elapsed() >= self.config.ttl, process_failed = failed, require_progress, idle_ms = session.touched.elapsed().as_millis() as u64, "Playback engine reaped");
                    ids.push(id.clone());
                }
            }
            ids.into_iter()
                .filter_map(|id| sessions.remove(&id).map(|session| (id, session)))
                .collect::<Vec<_>>()
        };
        for (id, mut session) in expired {
            if let Some(status) = exits.remove(&id) {
                log_engine_exit(&id, status, &mut session).await;
            }
            session.cleanup().await;
        }
        for (id, status) in exits {
            let tail = self
                .sessions
                .lock()
                .await
                .get_mut(&id)
                .and_then(|session| session.diagnostics.take());
            if let Some(mut tail) = tail {
                let reason = tail.reason().await;
                log_reason(&id, status, &reason);
            }
        }
    }

    async fn settle_source_end(&self, session: &mut Session) {
        let Some(end) = session.source_end.as_mut().filter(|end| !end.settling()) else {
            return;
        };
        let (seconds, trouble) = match (&session.stream, session.diagnostics.as_mut()) {
            (Some(stream), _) => (stream.times().0, stream.network_trouble()),
            (None, tail) => (
                hls::listed_seconds(&session.dir).await,
                match tail {
                    Some(tail) => tail.network_trouble().await,
                    None => false,
                },
            ),
        };
        session.upstream.take();
        let stream = session.stream.clone();
        end.settle(
            seconds,
            trouble,
            || self.source_reader(&session.permits),
            move |end| {
                if let Some(stream) = stream {
                    stream.complete(end == source_end::End::Reached);
                }
            },
        );
    }

    pub(super) async fn available_filters(&self) -> Result<&HashSet<String>, String> {
        self.filters
            .get_or_try_init(|| async {
                let mut command = Command::new(&self.config.ffmpeg);
                contain_media_process(&mut command);
                let mut child = command
                    .args(["-hide_banner", "-filters"])
                    .kill_on_drop(true)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|_| "Playback filter inspection unavailable".to_owned())?;
                let stdout = child.stdout.take().unwrap();
                let mut bytes = Vec::new();
                let result = timeout(Duration::from_secs(3), async {
                    stdout
                        .take(1024 * 1024 + 1)
                        .read_to_end(&mut bytes)
                        .await
                        .ok()?;
                    if bytes.len() > 1024 * 1024 {
                        return None;
                    }
                    child.wait().await.ok().filter(|s| s.success())
                })
                .await;
                if !matches!(result, Ok(Some(_))) {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err("Playback filter inspection unavailable".to_owned());
                }
                Ok(String::from_utf8_lossy(&bytes)
                    .lines()
                    .filter_map(|line| {
                        let parts: Vec<_> = line.split_whitespace().collect();
                        (parts.len() >= 3 && parts[2].contains("->")).then(|| parts[1].to_owned())
                    })
                    .collect())
            })
            .await
    }
}
