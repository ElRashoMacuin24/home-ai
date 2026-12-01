//! A local development health-check proxy with metadata-only recording.
//!
//! The operator chooses two ports on IPv4 loopback. Every accepted request is a
//! fresh GET or HEAD to the single fixed `/health` route. The proxy does not
//! transfer client headers, upstream headers, or upstream response bodies.

use anyhow::{ensure, Context, Result};
use futures_util::StreamExt;
use reqwest::{Client, Method, StatusCode};
use serde::Serialize;
use std::{
    fs::OpenOptions,
    io::{BufWriter, Write},
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::{sleep_until, timeout},
};

const HEADER_LIMIT: usize = 8 * 1024;
const BODY_LIMIT: usize = 64 * 1024;
const CONNECTION_LIMIT: usize = 8;
const RECEIPT_LIMIT: usize = 512;
const HEADER_TIMEOUT: Duration = Duration::from_secs(2);
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Serialize)]
pub struct ProxySummary {
    pub address: SocketAddrV4,
    pub upstream: SocketAddrV4,
    pub report: PathBuf,
    pub recorded: usize,
    pub forwarded: usize,
    pub rejected: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
enum HealthMethod {
    Get,
    Head,
}

impl HealthMethod {
    fn upstream(self) -> Method {
        match self {
            Self::Get => Method::GET,
            Self::Head => Method::HEAD,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Recorded,
    InvalidRequest,
    RequestTooLarge,
    CredentialHeader,
    RequestTimeout,
    UpstreamUnavailable,
    UpstreamResponseTooLarge,
}

#[derive(Debug, Serialize)]
struct Receipt {
    outcome: Outcome,
    method: Option<HealthMethod>,
    status: u16,
    upstream_status: Option<u16>,
    upstream_body_bytes: Option<usize>,
    elapsed_ms: f64,
}

/// Run a time- and request-bounded HTTP health proxy. Report files are created
/// exclusively so an existing receipt or other file cannot be replaced.
pub async fn record_health(
    bind_port: u16,
    upstream_port: u16,
    seconds: u64,
    report: &Path,
) -> Result<ProxySummary> {
    ensure!(upstream_port != 0, "choose a nonzero upstream port");
    ensure!(
        (1..=1800).contains(&seconds),
        "duration must be 1 to 1800 seconds"
    );
    let listener = TcpListener::bind(loopback(bind_port))
        .await
        .context("bind the local health-check listener")?;
    let address = loopback(listener.local_addr()?.port());
    ensure!(
        address.port() != upstream_port,
        "listener and upstream ports must differ"
    );
    let upstream = loopback(upstream_port);
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(UPSTREAM_TIMEOUT)
        .build()?;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(report)
        .with_context(|| format!("create report {}", report.display()))?;
    let mut writer = BufWriter::new(file);
    let mut summary = ProxySummary {
        address,
        upstream,
        report: report.to_owned(),
        recorded: 0,
        forwarded: 0,
        rejected: 0,
    };
    let endpoint = format!("http://{upstream}/health");
    let host = address.to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    let mut handlers = JoinSet::new();
    let mut accepted = 0;
    eprintln!("Health-check recorder listening at http://{address}/health");
    loop {
        if accepted >= RECEIPT_LIMIT && handlers.is_empty() {
            break;
        }
        tokio::select! {
            _ = sleep_until(deadline) => break,
            Some(result) = handlers.join_next() => {
                let receipt: Receipt = result.context("health-check connection task failed")?;
                summary.recorded += 1;
                if receipt.method.is_some() {
                    summary.forwarded += 1;
                } else {
                    summary.rejected += 1;
                }
                serde_json::to_writer(&mut writer, &receipt)?;
                writer.write_all(b"\n")?;
                writer.flush()?;
            }
            accepted_connection = listener.accept(), if accepted < RECEIPT_LIMIT && handlers.len() < CONNECTION_LIMIT => {
                let (stream, _) = accepted_connection.context("accept local health-check connection")?;
                accepted += 1;
                handlers.spawn(handle(stream, client.clone(), endpoint.clone(), host.clone()));
            }
        }
    }
    handlers.shutdown().await;
    writer.flush()?;
    Ok(summary)
}

fn loopback(port: u16) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)
}

async fn handle(mut stream: TcpStream, client: Client, endpoint: String, host: String) -> Receipt {
    let start = Instant::now();
    let method = timeout(HEADER_TIMEOUT, read_request(&mut stream, &host))
        .await
        .unwrap_or(Err(Outcome::RequestTimeout));
    let (outcome, status, upstream_status, upstream_body_bytes) = match method {
        Ok(method) => match check_upstream(&client, &endpoint, method).await {
            Ok((status, count)) => (
                Outcome::Recorded,
                status,
                Some(status.as_u16()),
                Some(count),
            ),
            Err(outcome) => (outcome, StatusCode::BAD_GATEWAY, None, None),
        },
        Err(outcome) => (outcome, rejection_status(outcome), None, None),
    };
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    let _ = timeout(
        HEADER_TIMEOUT,
        send_response(&mut stream, status, method == Ok(HealthMethod::Head)),
    )
    .await;
    Receipt {
        outcome,
        method: method.ok(),
        status: status.as_u16(),
        upstream_status,
        upstream_body_bytes,
        elapsed_ms,
    }
}

fn rejection_status(outcome: Outcome) -> StatusCode {
    match outcome {
        Outcome::RequestTimeout => StatusCode::REQUEST_TIMEOUT,
        Outcome::RequestTooLarge => StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
        Outcome::CredentialHeader => StatusCode::FORBIDDEN,
        _ => StatusCode::BAD_REQUEST,
    }
}

async fn read_request(stream: &mut TcpStream, host: &str) -> Result<HealthMethod, Outcome> {
    let mut headers = Vec::with_capacity(1024);
    let mut buffer = [0; 1024];
    loop {
        let read = stream
            .read(&mut buffer)
            .await
            .map_err(|_| Outcome::InvalidRequest)?;
        if read == 0 {
            return Err(Outcome::InvalidRequest);
        }
        if headers.len() + read > HEADER_LIMIT {
            return Err(Outcome::RequestTooLarge);
        }
        headers.extend_from_slice(&buffer[..read]);
        if let Some(end) = headers.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            if end + 4 != headers.len() {
                return Err(Outcome::InvalidRequest);
            }
            return parse_request(&headers[..end], host);
        }
    }
}

fn parse_request(bytes: &[u8], host: &str) -> Result<HealthMethod, Outcome> {
    if !bytes.is_ascii() {
        return Err(Outcome::InvalidRequest);
    }
    let headers = std::str::from_utf8(bytes).map_err(|_| Outcome::InvalidRequest)?;
    let mut lines = headers.split("\r\n");
    let method = match lines.next() {
        Some("GET /health HTTP/1.1") => HealthMethod::Get,
        Some("HEAD /health HTTP/1.1") => HealthMethod::Head,
        _ => return Err(Outcome::InvalidRequest),
    };
    let mut host_seen = false;
    let mut length_seen = false;
    for line in lines {
        let (key, value) = line.split_once(':').ok_or(Outcome::InvalidRequest)?;
        if key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || value.bytes().any(|b| b.is_ascii_control() && b != b'\t')
        {
            return Err(Outcome::InvalidRequest);
        }
        let value = value.trim_matches([' ', '\t']);
        match key.to_ascii_lowercase().as_str() {
            "host" if !host_seen && value == host => host_seen = true,
            "content-length" if !length_seen && value == "0" => length_seen = true,
            "authorization" | "proxy-authorization" | "cookie" | "cookie2" => {
                return Err(Outcome::CredentialHeader);
            }
            "host" | "content-length" | "transfer-encoding" | "expect" | "upgrade" | "origin" => {
                return Err(Outcome::InvalidRequest);
            }
            _ => {}
        }
    }
    if !host_seen {
        return Err(Outcome::InvalidRequest);
    }
    Ok(method)
}

async fn check_upstream(
    client: &Client,
    endpoint: &str,
    method: HealthMethod,
) -> Result<(StatusCode, usize), Outcome> {
    let response = client
        .request(method.upstream(), endpoint)
        .send()
        .await
        .map_err(|_| Outcome::UpstreamUnavailable)?;
    let status = response.status();
    if method == HealthMethod::Head {
        return Ok((status, 0));
    }
    if response
        .content_length()
        .is_some_and(|len| len > BODY_LIMIT as u64)
    {
        return Err(Outcome::UpstreamResponseTooLarge);
    }
    let mut body = response.bytes_stream();
    let mut count = 0;
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|_| Outcome::UpstreamUnavailable)?;
        count += chunk.len();
        if count > BODY_LIMIT {
            return Err(Outcome::UpstreamResponseTooLarge);
        }
    }
    Ok((status, count))
}

async fn send_response(
    stream: &mut TcpStream,
    status: StatusCode,
    head: bool,
) -> std::io::Result<()> {
    let body = if status.is_informational() || matches!(status.as_u16(), 204 | 205 | 304) {
        String::new()
    } else {
        format!("Health-check status {}\n", status.as_u16())
    };
    let reason = status.canonical_reason().unwrap_or("Health Check");
    let header = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        status.as_u16(), body.len(),
    );
    stream.write_all(header.as_bytes()).await?;
    if !head {
        stream.write_all(body.as_bytes()).await?;
    }
    stream.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_fixed_health_requests_without_credentials_or_bodies() {
        let host = "127.0.0.1:8765";
        let parse = |line: &str, extra: &str| {
            parse_request(format!("{line}\r\nHost: {host}{extra}").as_bytes(), host)
        };
        assert_eq!(parse("GET /health HTTP/1.1", ""), Ok(HealthMethod::Get));
        assert_eq!(parse("HEAD /health HTTP/1.1", ""), Ok(HealthMethod::Head));
        for line in [
            "GET http://127.0.0.1:8765/health HTTP/1.1",
            "GET /health?secret=example HTTP/1.1",
            "GET /another-route HTTP/1.1",
            "CONNECT 127.0.0.1:8765 HTTP/1.1",
            "POST /health HTTP/1.1",
        ] {
            assert_eq!(parse(line, ""), Err(Outcome::InvalidRequest));
        }
        for extra in [
            "\r\nAuthorization: test-secret",
            "\r\nCookie: test-secret",
            "\r\nProxy-Authorization: test-secret",
        ] {
            assert_eq!(
                parse("GET /health HTTP/1.1", extra),
                Err(Outcome::CredentialHeader)
            );
        }
        for extra in [
            "\r\nContent-Length: 2",
            "\r\nContent-Length: 0\r\nContent-Length: 0",
            "\r\nTransfer-Encoding: chunked",
            "\r\nHost: other.example",
            "\r\nOrigin: http://other.example",
        ] {
            assert_eq!(
                parse("GET /health HTTP/1.1", extra),
                Err(Outcome::InvalidRequest)
            );
        }
    }

    #[tokio::test]
    async fn loopback_proxy_records_only_metadata_and_never_follows_redirects() -> Result<()> {
        let proxy = TcpListener::bind(loopback(0)).await?;
        let proxy_address = proxy.local_addr()?;
        let upstream = TcpListener::bind(loopback(0)).await?;
        let endpoint = format!("http://{}/health", upstream.local_addr()?);
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let expected_host = proxy_address.to_string();
        let proxy_task = tokio::spawn(async move {
            let (stream, _) = proxy.accept().await?;
            let receipt = handle(stream, client, endpoint, expected_host).await;
            Ok::<_, std::io::Error>(receipt)
        });
        let upstream_task = tokio::spawn(async move {
            let (mut stream, _) = upstream.accept().await?;
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await?);
            }
            assert!(request.starts_with(b"GET /health HTTP/1.1\r\n"));
            assert!(!String::from_utf8_lossy(&request).contains("request-secret"));
            stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /redirect-target\r\nSet-Cookie: session=response-secret\r\nContent-Length: 11\r\nConnection: close\r\n\r\nsecret body").await?;
            assert!(timeout(Duration::from_millis(100), upstream.accept())
                .await
                .is_err());
            Ok::<_, std::io::Error>(())
        });
        let mut browser = TcpStream::connect(proxy_address).await?;
        browser.write_all(format!("GET /health HTTP/1.1\r\nHost: {proxy_address}\r\nX-Local-Debug: request-secret\r\n\r\n").as_bytes()).await?;
        let mut response = String::new();
        browser.read_to_string(&mut response).await?;
        let receipt = proxy_task.await??;
        upstream_task.await??;
        assert!(response.starts_with("HTTP/1.1 302 Found\r\n"));
        assert!(!response.contains("Location"));
        assert!(!response.contains("secret"));
        assert_eq!(receipt.outcome, Outcome::Recorded);
        assert_eq!(receipt.upstream_status, Some(302));
        assert_eq!(receipt.upstream_body_bytes, Some(11));
        let report = serde_json::to_string(&receipt)?;
        for forbidden in [
            "request-secret",
            "response-secret",
            "secret body",
            "redirect-target",
        ] {
            assert!(!report.contains(forbidden));
        }
        Ok(())
    }
}
