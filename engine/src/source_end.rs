//! Whether an on-demand job read its source to the end. FFmpeg exits
//! successfully for a source that broke off as well as for a finished one, so a
//! job that stops short of the listed length is only finished once reading the
//! source again shows nothing beyond the place it reached.
use super::*;
use std::sync::OnceLock;
use tokio::io::AsyncBufReadExt;

const SHORT_SECONDS: f64 = 10.0;
const REREAD_LIMIT: Duration = Duration::from_secs(20);
/// Outlasts what a player holds after its last fetch.
const PLAYER_BUFFER: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    Reached,
    Cut,
}

#[derive(Clone)]
pub(super) struct Source {
    pub(super) url: String,
    pub(super) headers: String,
    pub(super) sanitizer: Option<Arc<sanitize::HlsSanitizer>>,
    pub(super) playlist: bool,
    pub(super) sound_only: bool,
    pub(super) origin: f64,
    pub(super) position: f64,
    pub(super) duration: Option<f64>,
}

pub(super) struct Reader {
    pub(super) ffprobe: PathBuf,
    pub(super) permits: Arc<InputPermits>,
    pub(super) cleanup_tasks: CleanupTasks,
    pub(super) upstreams: Arc<upstream::Upstreams>,
}

pub(super) struct SourceEnd {
    source: Source,
    verdict: Arc<OnceLock<End>>,
    reread: Option<tokio::task::JoinHandle<()>>,
    fetched: Option<Instant>,
}
impl SourceEnd {
    pub(super) fn new(source: Source) -> Self {
        Self {
            source,
            verdict: Arc::default(),
            reread: None,
            fetched: None,
        }
    }
    pub(super) fn verdict(&self) -> Option<End> {
        self.verdict.get().copied()
    }
    pub(super) fn cut(&self) -> bool {
        self.verdict() == Some(End::Cut)
    }
    pub(super) fn settling(&self) -> bool {
        self.reread.is_some() || self.verdict().is_some()
    }
    pub(super) fn break_off(&mut self) {
        let _ = self.verdict.set(End::Cut);
    }
    /// The viewer has everything made before the cut and had the time to play it.
    pub(super) fn spent(&mut self, all_fetched: bool) -> bool {
        if !self.cut() || !all_fetched {
            self.fetched = None;
            return false;
        }
        self.fetched.get_or_insert_with(Instant::now).elapsed() >= PLAYER_BUFFER
    }
    #[cfg(test)]
    pub(super) fn play_out(&mut self) {
        self.fetched = Instant::now().checked_sub(PLAYER_BUFFER);
    }
    /// The job has ended by itself after `seconds` of output.
    pub(super) fn settle(
        &mut self,
        seconds: f64,
        network_trouble: bool,
        reader: impl FnOnce() -> Reader,
        settled: impl FnOnce(End) + Send + 'static,
    ) {
        let reached = self.source.position + seconds;
        // Output that ran past the listed length proves that length wrong.
        let listed = self
            .source
            .duration
            .filter(|duration| reached <= duration + SHORT_SECONDS);
        let whole = match listed {
            Some(duration) => reached >= duration - SHORT_SECONDS,
            None => !network_trouble,
        };
        if whole {
            let _ = self.verdict.set(End::Reached);
            settled(End::Reached);
            return;
        }
        let (mut source, verdict, reader) = (self.source.clone(), self.verdict.clone(), reader());
        source.duration = listed;
        self.reread = Some(tokio::spawn(async move {
            let end = reread(&source, reached, reader).await;
            tracing::info!(
                reached,
                listed = source.duration,
                end = ?end,
                "On-demand job stopped short of its listed length"
            );
            let _ = verdict.set(end);
            settled(end);
        }));
    }
}
impl Drop for SourceEnd {
    fn drop(&mut self) {
        if let Some(reread) = self.reread.take() {
            reread.abort();
        }
    }
}

async fn reread(source: &Source, reached: f64, reader: Reader) -> End {
    let ahead = source
        .duration
        .map_or(SHORT_SECONDS, |duration| (duration - reached) / 2.0);
    let mut cmd = Command::new(&reader.ffprobe);
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // A refused HLS segment is only a warning, and the read ends cleanly.
        .args(["-v", "warning"]);
    let input = source_input(
        &mut cmd,
        &source.url,
        &source.headers,
        source.sanitizer.as_deref(),
        Reconnect::OnDemandBrief,
    );
    let stream = if source.sound_only { "a:0" } else { "V:0" };
    cmd.args(["-select_streams", stream, "-read_intervals"])
        .arg(format!("{:.3}%", source.origin + reached + ahead))
        .args([
            "-show_entries",
            "packet=pts_time,dts_time:format=size",
            "-of",
            "compact",
            "-i",
            &input,
        ]);
    let Ok(child) = cmd.spawn() else {
        return End::Cut;
    };
    let mut owned = ProbeChild {
        child: Some(child),
        permits: Some(reader.permits),
        cleanup_tasks: reader.cleanup_tasks,
        upstream: Some(reader.upstreams.open(&source.url, "end_probe")),
    };
    let end = timeout(REREAD_LIMIT, read_on(source, reached, &mut owned))
        .await
        .ok()
        .flatten();
    owned.reap().await;
    end.unwrap_or(End::Cut)
}

/// `Some(Reached)` only after an undisturbed read with nothing beyond `reached`.
async fn read_on(source: &Source, reached: f64, owned: &mut ProbeChild) -> Option<End> {
    let child = owned.child.as_mut()?;
    let mut lines = tokio::io::BufReader::new(child.stdout.take()?).lines();
    let stderr = child.stderr.take()?;
    let packets = async {
        let (mut sized, mut timed, mut untimed) = (false, false, false);
        while let Some(line) = lines.next_line().await.ok()? {
            let number = |name: &str| {
                line.split('|')
                    .find_map(|field| field.strip_prefix(name)?.parse::<f64>().ok())
            };
            let time = number("pts_time=").or_else(|| number("dts_time="));
            if time.is_some_and(|time| time - source.origin > reached + SHORT_SECONDS / 2.0) {
                return None;
            }
            timed |= time.is_some();
            untimed |= line.starts_with("packet|") && time.is_none();
            sized |= number("size=").is_some();
        }
        (timed || !untimed).then_some(sized)
    };
    let (sized, errors) = tokio::try_join!(
        async { packets.await.ok_or(()) },
        async { probe_output(stderr, 64 * 1024).await.map_err(|_| ()) },
    )
    .ok()?;
    (child.wait().await.ok()?.success()
        && (sized || source.playlist)
        && !failure::network_trouble(&errors))
    .then_some(End::Reached)
}
