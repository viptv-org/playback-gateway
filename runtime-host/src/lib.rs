//! Private supervised stdio for the shared runtime. No source or reply is log data.
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

const MAX_FRAME: usize = 6 * 1024 * 1024;
// Caller budgets are not child faults: only this many consecutive budgets that
// complete no reply at all condemn the shared child.
const STALLED_TIMEOUTS: u32 = 2;
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WorkerError {
    Unavailable,
    DiskFull,
    Refused,
    Protocol,
    Timeout,
    Unsettled,
}
impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "torrent_worker_unavailable",
            Self::DiskFull => "torrent_cache_disk_full",
            Self::Refused => "torrent_worker_refused",
            Self::Protocol => "torrent_worker_protocol_invalid",
            Self::Timeout => "torrent_worker_timeout",
            Self::Unsettled => "torrent_worker_unsettled",
        })
    }
}
impl std::error::Error for WorkerError {}
type Result<T> = std::result::Result<T, WorkerError>;
struct Request {
    bytes: Vec<u8>,
    response: mpsc::SyncSender<Result<Value>>,
}

pub struct Worker {
    requests: mpsc::SyncSender<Request>,
    child: Arc<Mutex<Child>>,
    completions: Arc<AtomicU64>,
    stalled_at: AtomicU64,
    stalls: AtomicU32,
}
impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TorrentWorker(<redacted>)")
    }
}
impl Worker {
    pub fn start(executable: &Path, cache: &Path, capacity: u64) -> Result<Self> {
        let mut command = Command::new(executable);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_remove("API_KEY")
            .env("GOMAXPROCS", "2")
            .spawn()
            .map_err(|_| WorkerError::Unavailable)?;
        let mut input = child.stdin.take().ok_or(WorkerError::Unavailable)?;
        let output = child.stdout.take().ok_or(WorkerError::Unavailable)?;
        let child = Arc::new(Mutex::new(child));
        let (requests, pending) = mpsc::sync_channel::<Request>(8);
        let completions = Arc::new(AtomicU64::new(0));
        let served = completions.clone();
        std::thread::spawn(move || {
            let mut output = BufReader::new(output);
            let mut initialized = false;
            for request in pending {
                let response = (|| {
                    if !initialized {
                        let startup: Value = serde_json::from_slice(&read_frame(&mut output)?)
                            .map_err(|_| WorkerError::Protocol)?;
                        if startup["version"].as_u64() != Some(2)
                            || startup["ready"] != true
                            || startup.get("ok").is_some()
                        {
                            return Err(WorkerError::Protocol);
                        }
                        initialized = true;
                    }
                    input
                        .write_all(&request.bytes)
                        .map_err(|_| WorkerError::Unavailable)?;
                    input
                        .write_all(b"\n")
                        .map_err(|_| WorkerError::Unavailable)?;
                    input.flush().map_err(|_| WorkerError::Unavailable)?;
                    let bytes = read_frame(&mut output)?;
                    let value: Value =
                        serde_json::from_slice(&bytes).map_err(|_| WorkerError::Protocol)?;
                    if value["version"].as_u64() != Some(2) || !value["ok"].is_boolean() {
                        return Err(WorkerError::Protocol);
                    }
                    Ok(value)
                })();
                let broken = response.is_err();
                if !broken {
                    served.fetch_add(1, Ordering::AcqRel);
                }
                let _ = request.response.send(response);
                if broken {
                    break;
                }
            }
        });
        let owner = Self {
            requests,
            child,
            completions,
            stalled_at: AtomicU64::new(u64::MAX),
            stalls: AtomicU32::new(0),
        };
        let response = owner.call(json!({"op":"open","config":{"cache_dir":cache,"cache_bytes":capacity,"readahead_bytes":32<<20,"max_inputs":8,"max_handles":64,"peer_attempts":50}}), Duration::from_secs(8))?;
        if response["ok"] != true {
            return Err(if response["error"] == "disk_full" {
                WorkerError::DiskFull
            } else {
                WorkerError::Refused
            });
        }
        Ok(owner)
    }
    /// A caller timeout fails only this call; the shared child survives unless it
    /// completes nothing across consecutive budgets or its pipe breaks.
    pub fn call(&self, mut command: Value, budget: Duration) -> Result<Value> {
        if !command.is_object() || !self.is_alive() {
            return Err(WorkerError::Unavailable);
        }
        command["version"] = json!(2);
        let bytes = serde_json::to_vec(&command).map_err(|_| WorkerError::Protocol)?;
        if bytes.len() > MAX_FRAME {
            return Err(WorkerError::Protocol);
        }
        let (response, receive) = mpsc::sync_channel(1);
        self.requests
            .try_send(Request { bytes, response })
            .map_err(|_| WorkerError::Unavailable)?;
        let result = match receive.recv_timeout(budget) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let completed = self.completions.load(Ordering::Acquire);
                let progressed = self.stalled_at.swap(completed, Ordering::AcqRel) != completed;
                let stalls = if progressed {
                    self.stalls.store(0, Ordering::Release);
                    0
                } else {
                    self.stalls.fetch_add(1, Ordering::AcqRel).saturating_add(1)
                };
                if stalls >= STALLED_TIMEOUTS {
                    self.stalls.store(0, Ordering::Release);
                    self.terminate()?;
                }
                return Err(WorkerError::Timeout);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(WorkerError::Unavailable),
        };
        if result.as_ref().is_err()
            || result
                .as_ref()
                .is_ok_and(|value| value["terminate"] == true)
        {
            self.terminate()?;
        }
        result
    }
    pub fn is_alive(&self) -> bool {
        self.child
            .lock()
            .ok()
            .is_some_and(|mut child| matches!(child.try_wait(), Ok(None)))
    }
    pub fn terminate(&self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        {
            let mut child = self.child.lock().map_err(|_| WorkerError::Unsettled)?;
            if child
                .try_wait()
                .map_err(|_| WorkerError::Unsettled)?
                .is_some()
            {
                return Ok(());
            }
            child.kill().map_err(|_| WorkerError::Unsettled)?;
        }
        loop {
            if self
                .child
                .lock()
                .map_err(|_| WorkerError::Unsettled)?
                .try_wait()
                .map_err(|_| WorkerError::Unsettled)?
                .is_some()
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(WorkerError::Unsettled);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    pub fn shutdown(&self) -> Result<()> {
        let _ = self.call(json!({"op":"shutdown"}), Duration::from_millis(1750));
        self.terminate()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}
fn read_frame(input: &mut impl BufRead) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        let chunk = input.fill_buf().map_err(|_| WorkerError::Unavailable)?;
        if chunk.is_empty() {
            return Err(WorkerError::Unavailable);
        }
        let end = chunk.iter().position(|byte| *byte == b'\n');
        let size = end.unwrap_or(chunk.len());
        if size > MAX_FRAME - bytes.len() {
            return Err(WorkerError::Protocol);
        }
        bytes.extend_from_slice(&chunk[..size]);
        input.consume(size + usize::from(end.is_some()));
        if end.is_some() {
            return Ok(bytes);
        }
    }
}

#[cfg(all(test, unix))]
#[path = "../../test-support/scripts.rs"]
mod scripts;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frame_limit_is_enforced_before_an_unbounded_line_allocation() {
        assert_eq!(
            read_frame(&mut &b"{\"ok\":true}\nrest"[..]).unwrap(),
            b"{\"ok\":true}"
        );
        assert_eq!(
            read_frame(&mut vec![b'a'; MAX_FRAME + 1].as_slice()).unwrap_err(),
            WorkerError::Protocol
        );
    }
    // A plain file is written and executed as the worker; another thread's fork
    // holds the write descriptor and makes that exec fail while it is open.
    #[cfg(unix)]
    static FIXTURE: Mutex<()> = Mutex::new(());
    #[cfg(unix)]
    fn fixture_lock() -> std::sync::MutexGuard<'static, ()> {
        FIXTURE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    #[cfg(unix)]
    #[test]
    fn readiness_banner_precedes_the_first_control_reply() {
        let _fixture = fixture_lock();
        let root = std::env::temp_dir().join(format!("viptv-banner-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let script = root.join("worker");
        crate::scripts::install_script(&script, b"#!/bin/sh\nprintf '%s\\n' '{\"version\":2,\"ready\":true,\"qualification\":\"candidate\"}'\nwhile IFS= read -r request; do printf '%s\\n' '{\"version\":2,\"ok\":true}'; done\n");
        let mut worker = None;
        for _ in 0..60 {
            match Worker::start(&script, &root, 64 << 20) {
                Ok(started) => {
                    worker = Some(started);
                    break;
                }
                Err(WorkerError::Unavailable) => std::thread::sleep(Duration::from_millis(100)),
                Err(error) => panic!("worker start failed: {error}"),
            }
        }
        let worker = worker.expect("worker did not become available");
        assert_eq!(
            worker
                .call(
                    json!({"op":"observe","handle":"1"}),
                    Duration::from_secs(10)
                )
                .unwrap()["ok"],
            true
        );
        worker.shutdown().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
    #[cfg(unix)]
    fn fixture_worker(name: &str, script: &[u8]) -> (std::path::PathBuf, Worker) {
        let root = std::env::temp_dir().join(format!("viptv-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let executable = root.join("worker");
        crate::scripts::install_script(&executable, script);
        for _ in 0..60 {
            match Worker::start(&executable, &root, 64 << 20) {
                Ok(worker) => return (root, worker),
                Err(WorkerError::Unavailable) => std::thread::sleep(Duration::from_millis(100)),
                Err(error) => panic!("worker start failed: {error}"),
            }
        }
        panic!("worker did not become available");
    }
    #[cfg(unix)]
    #[test]
    fn a_refused_open_names_a_full_disk_and_leaves_no_child() {
        let _fixture = fixture_lock();
        let root = std::env::temp_dir().join(format!("viptv-refused-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        for (reply, expected) in [
            ("disk_full", WorkerError::DiskFull),
            ("runtime_unavailable", WorkerError::Refused),
        ] {
            let (executable, pid) = (root.join(reply), root.join("pid"));
            crate::scripts::install_script(
                &executable,
                format!(
                    r#"#!/bin/sh
echo $$ > '{}'
printf '%s\n' '{{"version":2,"ready":true}}'
while IFS= read -r request; do
  printf '%s\n' '{{"version":2,"ok":false,"error":"{reply}"}}'
done
"#,
                    pid.display()
                ),
            );
            assert_eq!(
                Worker::start(&executable, &root, 64 << 20).unwrap_err(),
                expected
            );
            let pid = std::fs::read_to_string(&pid).unwrap();
            assert!(
                !Path::new("/proc").join(pid.trim()).exists(),
                "a refused child must be reaped"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn a_slow_reply_fails_one_call_and_leaves_the_shared_child_serving() {
        let _fixture = fixture_lock();
        let (root, worker) = fixture_worker(
            "slow-reply",
            br#"#!/bin/sh
printf '%s\n' '{"version":2,"ready":true}'
count=0
while IFS= read -r request; do
  count=$((count+1))
  if [ "$count" -eq 2 ]; then sleep 1; fi
  printf '%s\n' '{"version":2,"ok":true}'
done
"#,
        );
        assert_eq!(
            worker
                .call(
                    json!({"op":"observe","handle":"1"}),
                    Duration::from_millis(200)
                )
                .unwrap_err(),
            WorkerError::Timeout
        );
        assert!(
            worker.is_alive(),
            "a caller budget must not kill the shared child"
        );
        assert_eq!(
            worker
                .call(
                    json!({"op":"observe","handle":"2"}),
                    Duration::from_secs(10)
                )
                .unwrap()["ok"],
            true,
            "another source must keep using the same child"
        );
        worker.shutdown().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn a_child_that_completes_nothing_across_its_budgets_is_replaced() {
        let _fixture = fixture_lock();
        let (root, worker) = fixture_worker(
            "stalled",
            br#"#!/bin/sh
printf '%s\n' '{"version":2,"ready":true}'
count=0
while IFS= read -r request; do
  count=$((count+1))
  if [ "$count" -ge 2 ]; then exec sleep 60; fi
  printf '%s\n' '{"version":2,"ok":true}'
done
"#,
        );
        let budget = Duration::from_millis(150);
        let observe = || json!({"op":"observe","handle":"1"});
        assert_eq!(
            worker.call(observe(), budget).unwrap_err(),
            WorkerError::Timeout
        );
        assert!(worker.is_alive(), "one caller timeout is not a child fault");
        assert_eq!(
            worker.call(observe(), budget).unwrap_err(),
            WorkerError::Timeout
        );
        assert!(
            worker.is_alive(),
            "the child may still be finishing its first reply"
        );
        assert_eq!(
            worker.call(observe(), budget).unwrap_err(),
            WorkerError::Timeout
        );
        assert!(
            !worker.is_alive(),
            "a child that completes nothing across budgets must be terminated"
        );
        assert_eq!(
            worker.call(observe(), budget).unwrap_err(),
            WorkerError::Unavailable
        );
        std::fs::remove_dir_all(root).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn hung_owned_child_is_killed_and_reaped() {
        let _fixture = fixture_lock();
        let root = std::env::temp_dir().join(format!("viptv-worker-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let script = root.join("worker");
        crate::scripts::install_script(&script, b"#!/bin/sh\nexec sleep 60\n");
        let started = Instant::now();
        assert_eq!(
            Worker::start(&script, &root, 64 << 20).unwrap_err(),
            WorkerError::Timeout
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        std::fs::remove_dir_all(root).unwrap();
    }
}
