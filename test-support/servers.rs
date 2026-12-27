#![allow(dead_code)]

use std::{net::SocketAddr, process::Stdio, str::FromStr, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::{Child, Command},
    task::JoinHandle,
};

pub struct Gateway {
    pub child: Child,
    pub address: SocketAddr,
    pub log: JoinHandle<String>,
}

pub async fn gateway(command: &mut Command) -> Gateway {
    let mut child = command
        .env("BIND_ADDRESS", "127.0.0.1:0")
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (address, log) = opened(child.stderr.take().unwrap(), "Playback gateway started on ").await;
    Gateway {
        child,
        address,
        log,
    }
}

pub async fn opened<T: FromStr>(
    output: impl AsyncRead + Unpin + Send + 'static,
    prefix: &str,
) -> (T, JoinHandle<String>) {
    let mut lines = BufReader::new(output).lines();
    let mut log = String::new();
    let reported = tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            log.push_str(&line);
            log.push('\n');
            if let Some(reported) = line.strip_prefix(prefix).and_then(|rest| rest.parse().ok()) {
                return Some(reported);
            }
        }
        None
    })
    .await;
    let Ok(Some(reported)) = reported else {
        panic!("the server did not report what it opened:\n{log}");
    };
    // A pipe nobody reads fills up and stops the server.
    let log = tokio::spawn(async move {
        let mut rest = Vec::new();
        let _ = lines.into_inner().read_to_end(&mut rest).await;
        log + &String::from_utf8_lossy(&rest)
    });
    (reported, log)
}
