use std::{
    future::Future,
    io::Write,
    sync::{Arc, LazyLock, Mutex},
};
use tracing::{instrument::WithSubscriber, subscriber::NoSubscriber, Dispatch};

/// While only one subscriber exists, tracing lets the first thread to reach an event switch it off for every thread.
static SECOND_SUBSCRIBER: LazyLock<Dispatch> =
    LazyLock::new(|| Dispatch::new(NoSubscriber::default()));

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub async fn with_logs<F: Future>(work: F) -> (F::Output, String) {
    LazyLock::force(&SECOND_SUBSCRIBER);
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let output = work.with_subscriber(subscriber).await;
    let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    (output, logs)
}

#[tokio::test]
async fn an_event_another_thread_reaches_first_is_still_captured() {
    let event = || tracing::warn!("reached without a subscriber first");
    let ((), logs) = with_logs(async {
        std::thread::spawn(event).join().unwrap();
        event();
    })
    .await;
    assert_eq!(
        logs.matches("reached without a subscriber first").count(),
        1,
        "{logs}"
    );
}
