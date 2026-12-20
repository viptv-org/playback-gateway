#![allow(dead_code)]

use std::io::Read;
use std::time::Duration;
use tokio::io::AsyncReadExt;

const HEAD_LIMIT: usize = 16384;

pub fn is_port_probe(request: &[u8]) -> bool {
    request.starts_with(b"HEAD ") || request.starts_with(b"OPTIONS ")
}

pub fn contacted(listener: std::net::TcpListener) -> bool {
    listener.set_nonblocking(true).unwrap();
    while let Ok((mut stream, _)) = listener.accept() {
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut start = [0u8; 8];
        let mut read = 0;
        while read < start.len() {
            match stream.read(&mut start[read..]) {
                Ok(0) | Err(_) => break,
                Ok(count) => read += count,
            }
        }
        if !is_port_probe(&start[..read]) {
            return true;
        }
    }
    false
}

pub async fn read_request_head(socket: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= HEAD_LIMIT {
            return None;
        }
        head.push(socket.read_u8().await.ok()?);
    }
    Some(head)
}

pub async fn read_media_request(socket: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
    read_request_head(socket)
        .await
        .filter(|head| !is_port_probe(head))
}

pub async fn accept_request(
    listener: &tokio::net::TcpListener,
) -> std::io::Result<(tokio::net::TcpStream, Vec<u8>)> {
    loop {
        let (mut socket, _) = listener.accept().await?;
        if let Some(head) = read_media_request(&mut socket).await {
            return Ok((socket, head));
        }
    }
}
