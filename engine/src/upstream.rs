use super::*;

#[derive(Default)]
pub(super) struct Upstreams {
    open: std::sync::Mutex<HashMap<String, usize>>,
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
}
