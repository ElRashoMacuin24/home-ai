//! Offline diagnostics from a user-exported HAR. Summaries contain only
//! aggregate HTTP metadata and never connect to an address in the archive.

use anyhow::{ensure, Context, Result};
use reqwest::Url;
use serde::{
    de::{self, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::{collections::BTreeMap, fmt, fs::File, io::Read, net::IpAddr, path::Path};

const MAX_HAR_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;
const MAX_TIMING_MS: f64 = 24.0 * 60.0 * 60.0 * 1_000.0;

#[derive(Debug, Serialize)]
pub struct HarSummary {
    pub total_entries: usize,
    pub http_entries: usize,
    pub skipped_non_http_or_invalid_urls: usize,
    pub groups: Vec<HarGroup>,
}

#[derive(Debug, Serialize)]
pub struct HarGroup {
    pub scheme: Scheme,
    pub destination: Destination,
    pub method: Method,
    /// HAR uses zero for requests that did not receive an HTTP response.
    pub status: Option<u16>,
    pub requests: usize,
    pub timed_requests: usize,
    pub p95_ms: Option<f64>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scheme {
    Http,
    Https,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Destination {
    Loopback,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Method {
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
    Options,
    Connect,
    Trace,
    Other,
}

impl Method {
    fn classify(method: &str) -> Self {
        match method {
            "GET" => Self::Get,
            "HEAD" => Self::Head,
            "POST" => Self::Post,
            "PUT" => Self::Put,
            "PATCH" => Self::Patch,
            "DELETE" => Self::Delete,
            "OPTIONS" => Self::Options,
            "CONNECT" => Self::Connect,
            "TRACE" => Self::Trace,
            _ => Self::Other,
        }
    }
}

#[derive(Deserialize)]
struct Archive {
    log: Log,
}

#[derive(Deserialize)]
struct Log {
    #[serde(deserialize_with = "bounded_entries")]
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    request: Request,
    response: Response,
    time: Option<f64>,
}

#[derive(Deserialize)]
struct Request {
    url: String,
    method: String,
}

#[derive(Deserialize)]
struct Response {
    status: Option<u16>,
}

fn bounded_entries<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Entry>, D::Error> {
    struct Entries;

    impl<'de> Visitor<'de> for Entries {
        type Value = Vec<Entry>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "a HAR entry array with at most {MAX_ENTRIES} entries"
            )
        }

        fn visit_seq<S: SeqAccess<'de>>(self, mut sequence: S) -> Result<Self::Value, S::Error> {
            let mut entries = Vec::new();
            while let Some(entry) = sequence.next_element()? {
                if entries.len() == MAX_ENTRIES {
                    return Err(de::Error::custom("too many HAR entries"));
                }
                entries.push(entry);
            }
            Ok(entries)
        }
    }

    deserializer.deserialize_seq(Entries)
}

pub fn summarize_har(path: &Path) -> Result<HarSummary> {
    let file = File::open(path).context("open HAR archive")?;
    ensure!(
        file.metadata()?.is_file(),
        "HAR input must be a regular file"
    );
    let mut bytes = Vec::new();
    file.take((MAX_HAR_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .context("read HAR archive")?;
    ensure!(bytes.len() <= MAX_HAR_BYTES, "HAR archive exceeds 16 MiB");
    summarize(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
}

type GroupKey = (Scheme, Destination, Method, Option<u16>);

#[derive(Default)]
struct Samples {
    requests: usize,
    timings: Vec<f64>,
}

fn summarize(bytes: &[u8]) -> Result<HarSummary> {
    let archive: Archive = serde_json::from_slice(bytes).map_err(|error| {
        // Some deserialization errors echo their input. Keep archive strings out
        // of diagnostics too, so malformed fields cannot leak captured content.
        anyhow::anyhow!(
            "invalid HAR data at line {}, column {} (up to {MAX_ENTRIES} entries supported)",
            error.line(),
            error.column()
        )
    })?;
    let total_entries = archive.log.entries.len();
    let mut groups: BTreeMap<GroupKey, Samples> = BTreeMap::new();
    let mut http_entries = 0;
    for entry in archive.log.entries {
        let Some((scheme, destination)) = classify_url(&entry.request.url) else {
            continue;
        };
        let method = Method::classify(&entry.request.method);
        let status = entry
            .response
            .status
            .filter(|code| (100..=599).contains(code));
        let group = groups
            .entry((scheme, destination, method, status))
            .or_default();
        http_entries += 1;
        group.requests += 1;
        if let Some(time_ms) = entry
            .time
            .filter(|time| (0.0..=MAX_TIMING_MS).contains(time))
        {
            group.timings.push(time_ms);
        }
    }
    let groups = groups
        .into_iter()
        .map(|((scheme, destination, method, status), mut samples)| {
            samples.timings.sort_unstable_by(f64::total_cmp);
            let timed_requests = samples.timings.len();
            let p95_ms = if timed_requests == 0 {
                None
            } else {
                Some(samples.timings[(timed_requests * 95).div_ceil(100) - 1])
            };
            HarGroup {
                scheme,
                destination,
                method,
                status,
                requests: samples.requests,
                timed_requests,
                p95_ms,
            }
        })
        .collect();
    Ok(HarSummary {
        total_entries,
        http_entries,
        skipped_non_http_or_invalid_urls: total_entries - http_entries,
        groups,
    })
}

fn classify_url(url: &str) -> Option<(Scheme, Destination)> {
    let url = Url::parse(url).ok()?;
    let scheme = match url.scheme() {
        "http" => Scheme::Http,
        "https" => Scheme::Https,
        _ => return None,
    };
    let host = url.host_str()?;
    let loopback = host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let destination = if loopback {
        Destination::Loopback
    } else {
        Destination::Other
    };
    Some((scheme, destination))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::io::Write;

    fn entry(url: &str, method: &str, status: u16, time: f64) -> Value {
        json!({"request": {"url": url, "method": method}, "response": {"status": status}, "time": time})
    }

    fn archive(entries: &[Value]) -> Vec<u8> {
        serde_json::to_vec(&json!({"log": {"entries": entries}})).unwrap()
    }

    #[test]
    fn summaries_contain_only_fixed_labels_counts_and_timings() {
        let mut sensitive = entry("https://secret-user:secret-pass@secret-host.test/secret-path?token=secret-query#secret-fragment", "secret-custom-method", 201, 1.0);
        sensitive["request"]["headers"] = json!([{"name":"Authorization","value":"secret-header"}]);
        sensitive["request"]["cookies"] = json!([{"name":"session","value":"secret-cookie"}]);
        sensitive["response"]["content"] = json!({"text":"secret-body"});
        let fixture = archive(&[
            sensitive,
            entry("http://127.0.0.2:3001/", "GET", 200, 2.0),
            entry("http://[::1]:3001/", "GET", 200, 4.0),
            entry("http://localhost:3001/", "GET", 200, -1.0),
            entry("http://localhost:3001/", "GET", 0, 2.0),
            entry("data:text/plain,secret-content", "GET", 200, 1.0),
        ]);
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"\xef\xbb\xbf").unwrap();
        file.write_all(&fixture).unwrap();
        let report = summarize_har(file.path()).unwrap();
        assert_eq!(report.total_entries, 6);
        assert_eq!(report.http_entries, 5);
        assert_eq!(report.skipped_non_http_or_invalid_urls, 1);
        let loopback = report
            .groups
            .iter()
            .find(|group| group.status == Some(200))
            .unwrap();
        assert_eq!(loopback.destination, Destination::Loopback);
        assert_eq!(loopback.requests, 3);
        assert_eq!(loopback.timed_requests, 2);
        assert_eq!(loopback.p95_ms, Some(4.0));
        let serialized = serde_json::to_string(&report).unwrap();
        assert!(!serialized.contains("secret"));
        assert!(serialized.contains("\"status\":null"));
    }

    #[test]
    fn malformed_archive_errors_do_not_echo_field_values() {
        let error = summarize(br#"{"log":{"entries":[{"request":{"url":"https://example.test/","method":"GET"},"response":{"status":"secret-data"}}]}}"#).unwrap_err();
        assert!(!error.to_string().contains("secret-data"));
        assert!(error.to_string().contains("invalid HAR data"));
    }

    #[test]
    fn rejects_oversized_files_and_archive_entry_counts() {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len((MAX_HAR_BYTES + 1) as u64).unwrap();
        assert!(summarize_har(file.path())
            .unwrap_err()
            .to_string()
            .contains("16 MiB"));
        let entries = vec![entry("http://localhost/", "GET", 200, 1.0); MAX_ENTRIES + 1];
        assert!(summarize(&archive(&entries))
            .unwrap_err()
            .to_string()
            .contains("20000 entries"));
    }
}
