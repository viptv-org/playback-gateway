use super::*;

const PROBE_SETTLE: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct Upstreams {
    open: std::sync::Mutex<HashMap<String, usize>>,
    probe_closed: std::sync::Mutex<HashMap<String, Instant>>,
}

pub(super) struct Upstream {
    registry: Arc<Upstreams>,
    source: String,
    role: &'static str,
}

pub(super) fn source_tag(source: &str) -> String {
    let digest = Sha256::digest(source.as_bytes());
    digest[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl Upstreams {
    pub(super) fn open(self: &Arc<Self>, source: &str, role: &'static str) -> Upstream {
        let source = source_tag(source);
        let (source_open, total_open) = {
            let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
            *open.entry(source.clone()).or_default() += 1;
            (open[&source], open.values().sum::<usize>())
        };
        tracing::info!(source_tag = %source, role, source_open, total_open, "Upstream connection opened");
        Upstream {
            registry: self.clone(),
            source,
            role,
        }
    }
    pub(super) fn total(&self) -> usize {
        self.open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .sum()
    }
    pub(super) fn source_open(&self, source: &str) -> usize {
        let tag = source_tag(source);
        self.open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&tag)
            .copied()
            .unwrap_or(0)
    }
    pub(super) async fn settle_probe(&self, source: &str) {
        let tag = source_tag(source);
        let remaining = {
            let mut closed = self.probe_closed.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            closed.retain(|_, at| now.duration_since(*at) < PROBE_SETTLE);
            closed
                .get(&tag)
                .and_then(|at| PROBE_SETTLE.checked_sub(now.duration_since(*at)))
        };
        if let Some(delay) = remaining {
            sleep(delay).await;
        }
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        let (source_open, total_open) = {
            let mut open = self.registry.open.lock().unwrap_or_else(|e| e.into_inner());
            let remaining = match open.get_mut(&self.source) {
                Some(count) => {
                    *count = count.saturating_sub(1);
                    *count
                }
                None => 0,
            };
            if remaining == 0 {
                open.remove(&self.source);
            }
            (remaining, open.values().sum::<usize>())
        };
        if self.role == "probe" {
            let mut closed = self
                .registry
                .probe_closed
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            closed.retain(|_, at| now.duration_since(*at) < PROBE_SETTLE);
            closed.insert(self.source.clone(), now);
        }
        tracing::info!(source_tag = %self.source, role = self.role, source_open, total_open, "Upstream connection closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_per_source_and_never_logs_the_source_itself() {
        let upstreams = Arc::new(Upstreams::default());
        let tag = source_tag("http://fixture.invalid/user/secret/1.ts");
        assert_eq!(tag.len(), 12);
        assert!(!tag.contains("secret"));
        let probe = upstreams.open("http://fixture.invalid/user/secret/1.ts", "probe");
        let ingest = upstreams.open("http://fixture.invalid/user/secret/1.ts", "ingest");
        let other = upstreams.open("http://fixture.invalid/user/secret/2.ts", "ingest");
        assert_eq!(upstreams.total(), 3);
        drop(probe);
        assert_eq!(upstreams.open.lock().unwrap()[&tag], 1);
        drop((ingest, other));
        assert_eq!(upstreams.total(), 0);
        assert!(upstreams.open.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn probe_settle_waits_only_after_probe_close_on_same_source() {
        let upstreams = Arc::new(Upstreams::default());
        let source = "http://fixture.invalid/live/1.ts";
        let other = "http://fixture.invalid/live/2.ts";
        let started = Instant::now();
        upstreams.settle_probe(source).await;
        assert!(started.elapsed() < Duration::from_millis(50));

        let probe = upstreams.open(source, "probe");
        assert_eq!(upstreams.source_open(source), 1);
        drop(probe);
        assert_eq!(upstreams.source_open(source), 0);

        let started_other = Instant::now();
        upstreams.settle_probe(other).await;
        assert!(started_other.elapsed() < Duration::from_millis(50));

        let started_same = Instant::now();
        upstreams.settle_probe(source).await;
        assert!(started_same.elapsed() >= Duration::from_millis(150));
    }
}
