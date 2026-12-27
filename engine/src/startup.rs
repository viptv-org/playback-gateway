use super::*;

const STARTUP_VERSION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaOptionFailure {
    pub program: PathBuf,
    pub version: String,
    pub option: String,
    pub detail: String,
}
impl MediaOptionFailure {
    pub fn message(&self) -> String {
        format!(
            "media binary {} ({}) rejected option {}: {}",
            self.program.display(),
            self.version,
            self.option,
            self.detail
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaOptionWarning {
    pub program: PathBuf,
    pub version: String,
    pub detail: String,
}
impl MediaOptionWarning {
    pub fn message(&self) -> String {
        format!(
            "media binary {} ({}) option check inconclusive: {}",
            self.program.display(),
            self.version,
            self.detail
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaOptionCheck {
    Accepted,
    Rejected(MediaOptionFailure),
    Inconclusive(MediaOptionWarning),
}

fn rejection_line(line: &str) -> Option<String> {
    for marker in ["for option '", "Unrecognized option '"] {
        if let Some(rest) = line.split(marker).nth(1) {
            if let Some(option) = rest.split('\'').next().filter(|option| !option.is_empty()) {
                return Some(option.to_owned());
            }
        }
    }
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("Option ") {
        if let Some(option) = rest
            .split(" not found")
            .next()
            .map(str::trim)
            .filter(|option| !option.is_empty() && !option.contains(' '))
        {
            if rest.contains("not found") {
                return Some(option.to_owned());
            }
        }
    }
    None
}

fn rejected_option(stderr: &str) -> Option<String> {
    stderr.lines().find_map(rejection_line)
}

fn trivial_media() -> Vec<u8> {
    let sample_rate = 8000u32;
    let samples = 800u32;
    let data_len = samples * 2;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.resize(out.len() + data_len as usize, 0);
    out
}

fn parse_range(value: &str, len: usize) -> Option<(usize, usize)> {
    let spec = value.strip_prefix("bytes=")?;
    if len == 0 || spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let start: usize = if start.is_empty() {
        0
    } else {
        start.parse().ok()?
    };
    let end: usize = if end.is_empty() {
        len - 1
    } else {
        end.parse::<usize>().ok()?.min(len - 1)
    };
    (start <= end && start < len).then_some((start, end))
}

async fn serve(listener: tokio::net::TcpListener, media: Arc<Vec<u8>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((mut socket, _)) = accepted else { break };
                let media = media.clone();
                tasks.spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => {
                                request.extend_from_slice(&buf[..read]);
                                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                                    break;
                                }
                                if request.len() > 16384 {
                                    return;
                                }
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&request);
                    let mut lines = text.lines();
                    let head = lines.next().is_some_and(|line| line.starts_with("HEAD "));
                    let range = lines
                        .filter_map(|line| line.split_once(':'))
                        .find(|(name, _)| name.eq_ignore_ascii_case("range"))
                        .and_then(|(_, value)| parse_range(value.trim(), media.len()));
                    let (status, extra, body) = match range {
                        Some((start, end)) => (
                            "206 Partial Content",
                            format!("Content-Range: bytes {start}-{end}/{}\r\n", media.len()),
                            &media[start..=end],
                        ),
                        None => ("200 OK", String::new(), media.as_slice()),
                    };
                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n{extra}Connection: close\r\n\r\n",
                        body.len()
                    );
                    if socket.write_all(header.as_bytes()).await.is_err() || head {
                        return;
                    }
                    let _ = socket.write_all(body).await;
                });
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }
}

fn probe_command(program: &PathBuf, url: &str) -> Command {
    let mut command = Command::new(program);
    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.args(["-v", "error"]);
    lease::input_args(&mut command, "", Reconnect::OnDemand);
    let entries = format!(
        "{}:frame=stream_index,interlaced_frame,top_field_first:frame_tags=:frame_side_data=",
        probe::FULL_PROBE_ENTRIES
    );
    command.args([
        "-threads",
        "1",
        "-skip_frame",
        "nokey",
        "-read_intervals",
        "%+#8",
        "-show_frames",
        "-analyzeduration",
        "1500000",
        "-probesize",
        "1500000",
        "-show_entries",
        &entries,
        "-of",
        "json",
        "-i",
        url,
    ]);
    command
}

fn ffmpeg_command(program: &PathBuf, url: &str) -> Command {
    let mut command = Command::new(program);
    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
    lease::input_args(&mut command, "", Reconnect::OnDemand);
    command.args([
        "-i",
        url,
        "-map",
        "0:a:0?",
        "-c",
        "copy",
        "-f",
        "null",
        "-",
    ]);
    command
}

async fn binary_version(program: &PathBuf, limit: Duration) -> String {
    let mut command = Command::new(program);
    contain_media_process(&mut command);
    let output = timeout(
        limit.min(STARTUP_VERSION_TIMEOUT),
        command
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .arg("-version")
            .output(),
    )
    .await;
    match output {
        Ok(Ok(output)) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| line.chars().filter(|c| !c.is_control()).take(200).collect())
            .unwrap_or_else(|| "unknown version".to_owned()),
        _ => "unknown version".to_owned(),
    }
}

async fn run_check(mut command: Command, program: &PathBuf, limit: Duration) -> MediaOptionCheck {
    let checked = timeout(limit, command.output()).await;
    match checked {
        Ok(Ok(output)) if output.status.success() => MediaOptionCheck::Accepted,
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(|line| {
                    line.chars()
                        .filter(|c| !c.is_control())
                        .take(400)
                        .collect()
                })
                .unwrap_or_else(|| format!("exit {}", output.status.code().unwrap_or(-1)));
            let version = binary_version(program, limit).await;
            match rejected_option(&stderr) {
                Some(option) => MediaOptionCheck::Rejected(MediaOptionFailure {
                    program: program.clone(),
                    version,
                    option,
                    detail,
                }),
                None => MediaOptionCheck::Inconclusive(MediaOptionWarning {
                    program: program.clone(),
                    version,
                    detail,
                }),
            }
        }
        Ok(Err(_)) => MediaOptionCheck::Inconclusive(MediaOptionWarning {
            program: program.clone(),
            version: binary_version(program, limit).await,
            detail: "binary did not start".to_owned(),
        }),
        Err(_) => MediaOptionCheck::Inconclusive(MediaOptionWarning {
            program: program.clone(),
            version: binary_version(program, limit).await,
            detail: format!("timed out after {} ms", limit.as_millis()),
        }),
    }
}

async fn loopback_unavailable(program: &PathBuf, limit: Duration) -> MediaOptionCheck {
    MediaOptionCheck::Inconclusive(MediaOptionWarning {
        program: program.clone(),
        version: binary_version(program, limit).await,
        detail: "loopback listener unavailable".to_owned(),
    })
}

pub async fn verify_media_options(
    ffmpeg: &PathBuf,
    ffprobe: &PathBuf,
    limit: Duration,
) -> MediaOptionCheck {
    let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
        Ok(listener) => listener,
        Err(_) => return loopback_unavailable(ffprobe, limit).await,
    };
    let address = match listener.local_addr() {
        Ok(address) => address,
        Err(_) => return loopback_unavailable(ffprobe, limit).await,
    };
    let url = format!("http://{address}/startup.wav");
    let server = tokio::spawn(serve(listener, Arc::new(trivial_media())));
    let result = match run_check(probe_command(ffprobe, &url), ffprobe, limit).await {
        MediaOptionCheck::Accepted => run_check(ffmpeg_command(ffmpeg, &url), ffmpeg, limit).await,
        other => other,
    };
    server.abort();
    result
}
