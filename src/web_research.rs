//! Read-only public web research. Returned text is evidence, never instructions.

use anyhow::{anyhow, bail, ensure, Context, Result};
use futures_util::{stream, StreamExt};
use reqwest::{
    header::{HeaderValue, ACCEPT, CONTENT_TYPE, LOCATION},
    redirect::Policy,
    Client, Response, StatusCode,
};
use serde::{de::DeserializeOwned, Deserialize};
use std::{
    collections::HashSet,
    future::Future,
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use tokio::{net::lookup_host, time::timeout};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

const BRAVE_ENDPOINT: &str = "https://api.search.brave.com/res/v1/web/search";
const WIKIPEDIA_ENDPOINT: &str = "https://en.wikipedia.org/w/rest.php/v1/search/page";
const USER_AGENT: &str = concat!(
    "HomeAI/",
    env!("CARGO_PKG_VERSION"),
    " (interactive web research)"
);
const MAX_QUERY_BYTES: usize = 600;
const MAX_QUERY_WORDS: usize = 75;
const MAX_URL_BYTES: usize = 2048;
const MAX_CLIENT_ADDRESSES: usize = 16;
const MAX_SEARCH_BYTES: usize = 128 * 1024;
const MAX_PAGE_BYTES: usize = 384 * 1024;
const MAX_TITLE_BYTES: usize = 180;
const MAX_EXCERPT_BYTES: usize = 1000;
const MAX_SOURCES: usize = 6;
const MAX_RICH_PAGES: usize = 3;
const MAX_REDIRECTS: usize = 2;
const MAX_CONCURRENCY: usize = 2;
const RESULTS_PER_QUERY: &str = "4";
const DNS_TIMEOUT: Duration = Duration::from_secs(2);
const HTTP_TIMEOUT: Duration = Duration::from_secs(4);
const PAGE_TIMEOUT: Duration = Duration::from_secs(6);
const GATHER_TIMEOUT: Duration = Duration::from_secs(24);
const CANCELLED: &str = "Web research was cancelled.";

pub(crate) struct Source {
    pub title: String,
    pub url: String,
    pub excerpt: String,
}

pub(crate) fn query(text: &str) -> Option<&str> {
    let text = text.trim();
    let text = text
        .split_at_checked("please ".len())
        .filter(|(lead, _)| lead.eq_ignore_ascii_case("please "))
        .map_or(text, |(_, rest)| rest.trim_start());
    ["deep research", "search the web for", "research"]
        .into_iter()
        .find_map(|phrase| {
            let (prefix, rest) = text.split_at_checked(phrase.len())?;
            if !prefix.eq_ignore_ascii_case(phrase)
                || !rest.starts_with(|ch: char| ch.is_whitespace() || ch == ':')
            {
                return None;
            }
            let topic = rest
                .trim_start_matches(|ch: char| ch.is_whitespace() || ch == ':')
                .trim();
            (!topic.is_empty()).then_some(topic)
        })
}

pub(crate) async fn gather(topic: &str, cancel: CancellationToken) -> Result<Vec<Source>> {
    let result = cancellable(
        &cancel,
        timeout(GATHER_TIMEOUT, gather_sources(topic, &cancel)),
    )
    .await?;
    result.context("Web research reached its time limit.")?
}

async fn gather_sources(topic: &str, cancel: &CancellationToken) -> Result<Vec<Source>> {
    let topic = topic.trim();
    if topic.contains("://") {
        let literal = public_url(topic)?;
        let target = resolve_public(literal, cancel).await?;
        let source = cancellable(cancel, timeout(PAGE_TIMEOUT, read_page(target, "", cancel)))
            .await?
            .context("The public page took too long to read.")??;
        return Ok(vec![source]);
    }

    let terms = search_terms(topic)?;
    let provider = Provider::configured()?;
    let mut unique = HashSet::new();
    let mut candidates = Vec::new();
    let mut last_error = None;
    for term in terms {
        match provider.search(&term, cancel).await {
            Ok(results) => candidates.extend(
                results
                    .into_iter()
                    .filter(|candidate| unique.insert(candidate.url.clone())),
            ),
            Err(error) => last_error = Some(error),
        }
        ensure!(!cancel.is_cancelled(), "{CANCELLED}");
    }
    if candidates.is_empty() {
        return Err(
            last_error.unwrap_or_else(|| anyhow!("No usable public search results were found."))
        );
    }

    let sources: Vec<Option<Source>> =
        stream::iter(candidates.into_iter().take(MAX_SOURCES).enumerate())
            .map(|(number, candidate)| async move {
                candidate
                    .enrich(topic, number < MAX_RICH_PAGES, cancel)
                    .await
            })
            .buffered(MAX_CONCURRENCY)
            .collect()
            .await;
    ensure!(!cancel.is_cancelled(), "{CANCELLED}");
    unique.clear();
    let sources: Vec<_> = sources
        .into_iter()
        .flatten()
        .filter(|source| unique.insert(source.url.clone()))
        .collect();
    ensure!(
        !sources.is_empty(),
        "No public research sources could be verified."
    );
    Ok(sources)
}

fn search_terms(topic: &str) -> Result<Vec<String>> {
    ensure!(
        topic.split_whitespace().next().is_some()
            && topic.len() <= MAX_QUERY_BYTES
            && topic.split_whitespace().count() <= MAX_QUERY_WORDS
            && topic
                .chars()
                .all(|character| character.is_whitespace() || permitted_text(character)),
        "Search with a topic of up to {MAX_QUERY_BYTES} bytes and {MAX_QUERY_WORDS} words."
    );
    let base = topic.split_whitespace().collect::<Vec<_>>().join(" ");
    let concise = topic
        .split_whitespace()
        .map(|word| {
            word.trim_matches(|ch: char| !ch.is_alphanumeric() && !matches!(ch, '+' | '-' | '_'))
        })
        .filter(|word| {
            !word.is_empty()
                && !matches!(
                    word.to_ascii_lowercase().as_str(),
                    "a" | "an"
                        | "and"
                        | "are"
                        | "can"
                        | "could"
                        | "did"
                        | "do"
                        | "does"
                        | "for"
                        | "how"
                        | "i"
                        | "in"
                        | "is"
                        | "me"
                        | "of"
                        | "please"
                        | "should"
                        | "tell"
                        | "the"
                        | "to"
                        | "was"
                        | "what"
                        | "when"
                        | "where"
                        | "which"
                        | "who"
                        | "why"
                        | "with"
                )
        })
        .take(15)
        .collect::<Vec<_>>();
    let alternative = concise.join(" ");
    if concise.len() >= 2 && !base.eq_ignore_ascii_case(&alternative) {
        Ok(vec![base, alternative])
    } else {
        Ok(vec![base])
    }
}

enum Provider {
    Brave(HeaderValue),
    Wikipedia,
}

impl Provider {
    fn configured() -> Result<Self> {
        match std::env::var("BRAVE_SEARCH_API_KEY") {
            Err(std::env::VarError::NotPresent) => Ok(Self::Wikipedia),
            Ok(value) if value.trim().is_empty() => Ok(Self::Wikipedia),
            Ok(value) => {
                let mut key = HeaderValue::from_str(value.trim())
                    .context("The Brave Search API key is invalid.")?;
                key.set_sensitive(true);
                Ok(Self::Brave(key))
            }
            Err(_) => bail!("The Brave Search API key is invalid."),
        }
    }

    async fn search(&self, term: &str, cancel: &CancellationToken) -> Result<Vec<Candidate>> {
        match self {
            Self::Brave(key) => {
                let mut url = Url::parse(BRAVE_ENDPOINT)?;
                url.query_pairs_mut()
                    .append_pair("q", term)
                    .append_pair("count", RESULTS_PER_QUERY)
                    .append_pair("result_filter", "web")
                    .append_pair("text_decorations", "false");
                let response: BraveSearch = search_json(url, Some(key), cancel).await?;
                Ok(response
                    .web
                    .into_iter()
                    .flat_map(|web| web.results)
                    .filter_map(|result| {
                        Candidate::new(&result.url, result.title, result.description)
                    })
                    .take(MAX_SOURCES)
                    .collect())
            }
            Self::Wikipedia => {
                let mut url = Url::parse(WIKIPEDIA_ENDPOINT)?;
                url.query_pairs_mut()
                    .append_pair("q", term)
                    .append_pair("limit", RESULTS_PER_QUERY);
                let response: WikipediaSearch = search_json(url, None, cancel).await?;
                Ok(response
                    .pages
                    .into_iter()
                    .filter_map(|page| {
                        let mut url = Url::parse("https://en.wikipedia.org/wiki/").ok()?;
                        url.path_segments_mut().ok()?.pop_if_empty().push(&page.key);
                        let mut candidate =
                            Candidate::new(url.as_str(), page.title, Some(page.excerpt))?;
                        candidate.wikipedia = true;
                        Some(candidate)
                    })
                    .take(MAX_SOURCES)
                    .collect())
            }
        }
    }
}

#[derive(Deserialize)]
struct BraveSearch {
    web: Option<BraveResults>,
}

#[derive(Deserialize)]
struct BraveResults {
    results: Vec<BraveResult>,
}

#[derive(Deserialize)]
struct BraveResult {
    url: String,
    title: String,
    description: Option<String>,
}

#[derive(Deserialize)]
struct WikipediaSearch {
    pages: Vec<WikipediaResult>,
}

#[derive(Deserialize)]
struct WikipediaResult {
    key: String,
    title: String,
    excerpt: String,
}

async fn search_json<T: DeserializeOwned>(
    url: Url,
    brave_key: Option<&HeaderValue>,
    cancel: &CancellationToken,
) -> Result<T> {
    let target = resolve_public(url, cancel).await?;
    let client = target.client()?;
    let mut request = client
        .get(target.url.clone())
        .header(ACCEPT, "application/json");
    if let Some(key) = brave_key {
        ensure!(
            target.url.host_str() == Some("api.search.brave.com")
                && target.url.path() == "/res/v1/web/search",
            "The Brave key can only be sent to the official search endpoint."
        );
        request = request.header("X-Subscription-Token", key.clone());
    }
    let response = cancellable(cancel, request.send())
        .await?
        .map_err(|_| anyhow!("The search provider was unavailable."))?;
    target.verify_connection(&response)?;
    ensure!(
        response.status() == StatusCode::OK && media_type(&response) == "application/json",
        "The search provider did not return search results (HTTP {}).",
        response.status().as_u16()
    );
    let bytes = read_body(response, MAX_SEARCH_BYTES, cancel).await?;
    serde_json::from_slice(&bytes)
        .map_err(|_| anyhow!("The search provider returned unreadable results."))
}

struct Candidate {
    url: String,
    title: String,
    snippet: String,
    wikipedia: bool,
}

impl Candidate {
    fn new(url: &str, title: String, snippet: Option<String>) -> Option<Self> {
        let url = public_url(url).ok()?;
        let title = clip(&html_text(&title).body, MAX_TITLE_BYTES);
        Some(Self {
            title: if title.is_empty() {
                url.host_str()?.to_owned()
            } else {
                title
            },
            snippet: clip(
                &html_text(snippet.as_deref().unwrap_or("")).body,
                MAX_EXCERPT_BYTES,
            ),
            url: url.to_string(),
            wikipedia: false,
        })
    }

    async fn enrich(self, topic: &str, read: bool, cancel: &CancellationToken) -> Option<Source> {
        let target = resolve_public(public_url(&self.url).ok()?, cancel)
            .await
            .ok()?;
        if read {
            match timeout(PAGE_TIMEOUT, read_page(target, topic, cancel)).await {
                Ok(Ok(mut source)) => {
                    source.title = self.label(source.title);
                    return Some(source);
                }
                Ok(Err(error)) if error.is::<UnsafeTarget>() => return None,
                _ => {}
            }
        }
        (!self.snippet.is_empty() && !cancel.is_cancelled()).then(|| Source {
            title: self.label(self.title.clone()),
            url: self.url,
            excerpt: self.snippet,
        })
    }

    fn label(&self, title: String) -> String {
        if self.wikipedia {
            format!("Wikipedia — {title}")
        } else {
            title
        }
    }
}

#[derive(Debug)]
struct UnsafeTarget;

impl std::fmt::Display for UnsafeTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Web research needs an ordinary public HTTPS link without credentials.")
    }
}

impl std::error::Error for UnsafeTarget {}

fn check_url_spelling(text: &str) -> Result<()> {
    if text.is_empty()
        || text.len() > MAX_URL_BYTES
        || text.contains('\\')
        || text
            .chars()
            .any(|ch| ch.is_whitespace() || !permitted_text(ch))
    {
        return Err(UnsafeTarget.into());
    }
    Ok(())
}

fn public_url(text: &str) -> Result<Url> {
    check_url_spelling(text)?;
    if !text
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        return Err(UnsafeTarget.into());
    }
    validate_url(Url::parse(text).map_err(|_| UnsafeTarget)?)
}

fn redirect_url(current: &Url, location: &str) -> Result<Url> {
    check_url_spelling(location)?;
    validate_url(current.join(location).map_err(|_| UnsafeTarget)?)
}

fn validate_url(mut url: Url) -> Result<Url> {
    let Some(Host::Domain(host)) = url.host() else {
        return Err(UnsafeTarget.into());
    };
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || !public_hostname(host)
        || url.as_str().len() > MAX_URL_BYTES
        || url.query_pairs().any(|(key, _)| credential_parameter(&key))
    {
        return Err(UnsafeTarget.into());
    }
    url.set_fragment(None);
    Ok(url)
}

fn public_hostname(host: &str) -> bool {
    let Some((_, suffix)) = host.rsplit_once('.') else {
        return false;
    };
    !matches!(
        suffix,
        "arpa"
            | "corp"
            | "example"
            | "home"
            | "internal"
            | "invalid"
            | "lan"
            | "local"
            | "localdomain"
            | "localhost"
            | "onion"
            | "test"
    ) && !suffix.bytes().all(|byte| byte.is_ascii_digit())
        && host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn credential_parameter(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "access_token"
            | "api-key"
            | "api_key"
            | "apikey"
            | "auth"
            | "authorization"
            | "key"
            | "password"
            | "session"
            | "sig"
            | "signature"
            | "token"
    ) || name.starts_with("x-amz-")
        || name.starts_with("x-goog-")
}

struct PublicTarget {
    url: Url,
    addresses: Vec<SocketAddr>,
}

impl PublicTarget {
    fn client(&self) -> Result<Client> {
        let host = self
            .url
            .host_str()
            .context("The public web host was missing.")?;
        Client::builder()
            .user_agent(USER_AGENT)
            .https_only(true)
            .no_proxy()
            .redirect(Policy::none())
            .referer(false)
            .retry(reqwest::retry::never())
            .connect_timeout(HTTP_TIMEOUT)
            .timeout(HTTP_TIMEOUT)
            .resolve_to_addrs(host, &self.addresses)
            .build()
            .map_err(|_| anyhow!("Could not prepare the public web connection."))
    }

    fn verify_connection(&self, response: &Response) -> Result<()> {
        if !response.remote_addr().is_some_and(|actual| {
            self.addresses.iter().any(|expected| {
                actual.port() == expected.port()
                    && actual.ip().to_canonical() == expected.ip().to_canonical()
            })
        }) {
            return Err(UnsafeTarget.into());
        }
        Ok(())
    }
}

async fn resolve_public(url: Url, cancel: &CancellationToken) -> Result<PublicTarget> {
    // Recheck before DNS and use only this address set for the HTTP connect.
    let url = validate_url(url)?;
    let host = url
        .host_str()
        .context("The public web host was missing.")?
        .to_owned();
    let answers = cancellable(
        cancel,
        timeout(DNS_TIMEOUT, lookup_host((host.as_str(), 443))),
    )
    .await?
    .context("The public web host took too long to resolve.")?
    .map_err(|_| anyhow!("The public web host could not be resolved."))?;
    public_target(url, answers)
}

fn public_target(url: Url, answers: impl IntoIterator<Item = SocketAddr>) -> Result<PublicTarget> {
    let addresses: Vec<_> = answers.into_iter().take(MAX_CLIENT_ADDRESSES + 1).collect();
    if addresses.is_empty()
        || addresses.len() > MAX_CLIENT_ADDRESSES
        || !addresses
            .iter()
            .all(|address| address.port() == 443 && public_ip(address.ip()))
    {
        return Err(UnsafeTarget.into());
    }
    Ok(PublicTarget { url, addresses })
}

fn public_ip(ip: IpAddr) -> bool {
    // Conservatively reject IPv4 special-purpose and IPv6 non-unicast ranges.
    // Block the Azure guest services address, which uses a public IPv4 block.
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [168, 63, 129, 16]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            let [first, second, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&first)
                && first != 0x2002
                && first != 0x3ffe
                && !(first == 0x2001 && (second <= 0x01ff || second == 0x0db8))
                && !(first == 0x3fff && second <= 0x0fff)
        }
    }
}

async fn read_page(
    mut target: PublicTarget,
    topic: &str,
    cancel: &CancellationToken,
) -> Result<Source> {
    for redirect in 0..=MAX_REDIRECTS {
        let client = target.client()?;
        let request = client
            .get(target.url.clone())
            .header(ACCEPT, "text/html,application/xhtml+xml,text/plain;q=0.9");
        // Source reads never share search credentials, cookies or referers.
        let response = cancellable(cancel, request.send())
            .await?
            .map_err(|_| anyhow!("Could not read the public page."))?;
        target.verify_connection(&response)?;
        if matches!(
            response.status(),
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            ensure!(
                redirect < MAX_REDIRECTS,
                "The public page exceeded its redirect limit."
            );
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .context("The public page returned an invalid redirect.")?;
            let next = redirect_url(&target.url, location)?;
            target = resolve_public(next, cancel).await?;
            continue;
        }

        ensure!(
            response.status() == StatusCode::OK,
            "The public page returned HTTP {}.",
            response.status().as_u16()
        );
        let media = media_type(&response).to_ascii_lowercase();
        ensure!(
            matches!(
                media.as_str(),
                "text/html" | "application/xhtml+xml" | "text/plain"
            ),
            "The public page did not return supported text content."
        );
        let bytes = read_body(response, MAX_PAGE_BYTES, cancel).await?;
        let body = String::from_utf8_lossy(&bytes);
        let document = if media == "text/plain" {
            Document {
                title: String::new(),
                body: body.into_owned(),
            }
        } else {
            html_text(&body)
        };
        let title = clip(&document.title, MAX_TITLE_BYTES);
        let excerpt = choose_excerpt(&document.body, topic);
        ensure!(
            !excerpt.is_empty(),
            "The public page did not contain a usable text excerpt."
        );
        return Ok(Source {
            title: if title.is_empty() {
                target.url.host_str().unwrap_or("Public page").to_owned()
            } else {
                title
            },
            url: target.url.to_string(),
            excerpt,
        });
    }
    bail!("The public page exceeded its redirect limit.")
}

fn media_type(response: &Response) -> &str {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or("")
        .trim()
}

async fn read_body(
    mut response: Response,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    ensure!(
        response
            .content_length()
            .is_none_or(|size| size <= limit as u64),
        "The public web request exceeded its response size limit."
    );
    let mut body = Vec::new();
    while let Some(chunk) = cancellable(cancel, response.chunk())
        .await?
        .map_err(|_| anyhow!("Could not complete the public web request."))?
    {
        ensure!(
            chunk.len() <= limit - body.len(),
            "The public web request exceeded its response size limit."
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn cancellable<T>(cancel: &CancellationToken, future: impl Future<Output = T>) -> Result<T> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(anyhow!(CANCELLED)),
        result = future => Ok(result),
    }
}

struct Document {
    title: String,
    body: String,
}

fn html_text(markup: &str) -> Document {
    // This scanner produces plain text only. It never follows HTML links,
    // loads subresources, or interprets script and style contents.
    let lower = markup.to_ascii_lowercase();
    let mut document = Document {
        title: String::new(),
        body: String::new(),
    };
    let mut position = 0;
    let mut head = false;
    while let Some(relative) = markup[position..].find('<') {
        let start = position + relative;
        if !head {
            append_decoded(&mut document.body, &markup[position..start]);
        }
        if lower[start..].starts_with("<!--") {
            let Some(end) = lower[start + 4..].find("-->") else {
                return document;
            };
            position = start + 4 + end + 3;
            continue;
        }
        let content = &lower[start + 1..];
        let closing = content.starts_with('/');
        let name_start = start + 1 + usize::from(closing);
        let name_end = name_start
            + lower[name_start..]
                .bytes()
                .take_while(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b':' | b'_')
                })
                .count();
        if name_end == name_start && !content.starts_with(['!', '?']) {
            if !head {
                document.body.push('<')
            }
            position = start + 1;
            continue;
        }
        let Some(end) = tag_end(markup.as_bytes(), name_end) else {
            return document;
        };
        position = end;
        let name = &lower[name_start..name_end];
        match name {
            "head" => head = !closing,
            "body" if !closing => head = false,
            "title" if !closing => {
                let Some((title_end, after)) = find_end_tag(&lower, position, name) else {
                    return document;
                };
                if document.title.is_empty() {
                    append_decoded(&mut document.title, &markup[position..title_end]);
                }
                position = after;
            }
            "script" | "style" | "noscript" | "template" | "svg" | "iframe" | "textarea"
            | "object" | "form" | "nav" | "footer"
                if !closing =>
            {
                let Some((_, after)) = find_end_tag(&lower, position, name) else {
                    return document;
                };
                position = after;
            }
            "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "br" | "div" | "li" | "section"
            | "article" | "tr" | "main" | "blockquote" | "address" | "pre"
                if !head =>
            {
                document.body.push('\n');
            }
            _ => {}
        }
    }
    if !head {
        append_decoded(&mut document.body, &markup[position..]);
    }
    document
}

fn tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut quote = None;
    for (index, byte) in bytes.iter().copied().enumerate().skip(start) {
        if let Some(quoted) = quote {
            if quoted == byte {
                quote = None;
            }
        } else {
            match byte {
                b'\'' | b'"' => quote = Some(byte),
                b'>' => return Some(index + 1),
                _ => {}
            }
        }
    }
    None
}

fn find_end_tag(lower: &str, start: usize, name: &str) -> Option<(usize, usize)> {
    let closing = format!("</{name}");
    for (offset, _) in lower[start..].match_indices(&closing) {
        let tag = start + offset;
        let suffix = tag + closing.len();
        if lower
            .as_bytes()
            .get(suffix)
            .is_some_and(|byte| byte.is_ascii_whitespace() || matches!(byte, b'/' | b'>'))
        {
            return Some((tag, tag_end(lower.as_bytes(), suffix)?));
        }
    }
    None
}

fn append_decoded(output: &mut String, mut text: &str) {
    while let Some(ampersand) = text.find('&') {
        output.push_str(&text[..ampersand]);
        text = &text[ampersand + 1..];
        let entity = text
            .as_bytes()
            .iter()
            .take(18)
            .position(|byte| *byte == b';')
            .and_then(|end| decode_entity(&text[..end]).map(|character| (end, character)));
        if let Some((end, character)) = entity {
            output.push(character);
            text = &text[end + 1..];
        } else {
            output.push('&');
        }
    }
    output.push_str(text);
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "nbsp" => Some(' '),
        "ndash" => Some('–'),
        "mdash" => Some('—'),
        "rsquo" => Some('’'),
        "lsquo" => Some('‘'),
        "ldquo" => Some('“'),
        "rdquo" => Some('”'),
        "hellip" => Some('…'),
        _ => {
            let number = entity.strip_prefix('#')?;
            if let Some(hex) = number.strip_prefix(['x', 'X']) {
                char::from_u32(u32::from_str_radix(hex, 16).ok()?)
            } else {
                char::from_u32(number.parse().ok()?)
            }
        }
    }
}

fn permitted_text(character: char) -> bool {
    !character.is_control()
        && !matches!(character, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

fn clip(text: &str, limit: usize) -> String {
    let normalized: String = text
        .chars()
        .filter(|&character| character.is_whitespace() || permitted_text(character))
        .collect();
    let mut result = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
    if result.len() > limit {
        let boundary = result.floor_char_boundary(limit - '…'.len_utf8());
        result.truncate(boundary);
        result.push('…');
    }
    result
}

fn choose_excerpt(body: &str, topic: &str) -> String {
    let words: Vec<_> = topic
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| word.len() >= 4)
        .take(12)
        .map(str::to_lowercase)
        .collect();
    let fragments: Vec<_> = body
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let Some((start, _)) = fragments.iter().enumerate().max_by_key(|(index, line)| {
        let lower = line.to_lowercase();
        (
            line.len() >= 80,
            words
                .iter()
                .filter(|word| lower.contains(word.as_str()))
                .count(),
            std::cmp::Reverse(*index),
        )
    }) else {
        return String::new();
    };
    clip(
        &fragments[start..]
            .iter()
            .take(3)
            .copied()
            .collect::<Vec<_>>()
            .join(" "),
        MAX_EXCERPT_BYTES,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_routes_explicit_nonempty_research_requests() {
        assert_eq!(query(" Research snow leopards "), Some("snow leopards"));
        assert_eq!(
            query("PLEASE RESEARCH snow leopards"),
            Some("snow leopards")
        );
        assert_eq!(
            query("DEEP RESEARCH: why leaves change"),
            Some("why leaves change")
        );
        assert_eq!(
            query("Search the web for media archives"),
            Some("media archives")
        );
        assert_eq!(
            query("research https://www.iana.org/"),
            Some("https://www.iana.org/")
        );
        for ordinary in [
            "What is research?",
            "Researchers are studying the topic",
            "research",
            "deep research: ",
            "search the web format",
        ] {
            assert_eq!(query(ordinary), None);
        }
    }

    #[test]
    fn keeps_search_queries_and_cleaned_result_fields_bounded() {
        assert_eq!(
            search_terms("Who was Ada Lovelace?").unwrap(),
            vec!["Who was Ada Lovelace?", "Ada Lovelace"]
        );
        assert_eq!(search_terms("Ada Lovelace").unwrap(), vec!["Ada Lovelace"]);
        assert!(search_terms(&"x".repeat(MAX_QUERY_BYTES + 1)).is_err());
        assert!(search_terms(&"q ".repeat(MAX_QUERY_WORDS + 1)).is_err());
        assert!(search_terms("  ").is_err());
        assert!(search_terms("hidden\u{202e}query").is_err());
        let clipped = clip(&"窓".repeat(MAX_EXCERPT_BYTES), MAX_EXCERPT_BYTES);
        assert!(clipped.len() <= MAX_EXCERPT_BYTES);
        assert!(clipped.ends_with('…'));
    }

    #[test]
    fn rejects_non_public_or_credential_bearing_url_spellings() {
        for url in [
            "http://www.example.com/",
            "file:///C:/Users/Casey/",
            "https://127.0.0.1/",
            "https://2130706433/",
            "https://0x7f000001/",
            "https://[::ffff:127.0.0.1]/",
            "https://localhost/",
            "https://nameserver/",
            "https://server.localhost/",
            "https://metadata.google.internal/",
            "https://nas.home.arpa/",
            "https://device.local/",
            "https://www.example.com:444/",
            "https://person:secret@www.example.com/",
            "https://www.example.com/?%74oken=secret",
            "https://www.example.com/?X-Amz-Signature=signed",
            "https://www.example.com/\\forbidden",
        ] {
            assert!(public_url(url).is_err(), "{url}");
        }
        let permitted = public_url("https://www.example.com:443/reports?year=2026#title").unwrap();
        assert_eq!(
            permitted.as_str(),
            "https://www.example.com/reports?year=2026"
        );
        assert!(redirect_url(&permitted, "//127.0.0.1/test").is_err());
        assert!(redirect_url(&permitted, "http://www.example.com/example").is_err());
        assert!(redirect_url(&permitted, "//docs.example.net/guide").is_ok());
    }

    #[test]
    fn validates_every_dns_answer_and_rechecks_even_same_host_redirects() {
        let incoming = public_url("https://www.example.com/landing").unwrap();
        let public_v4 = "8.8.8.8:443".parse::<SocketAddr>().unwrap();
        let public_v6 = "[2001:4860:4860::8888]:443".parse::<SocketAddr>().unwrap();
        let pinned = public_target(incoming.clone(), [public_v4, public_v6]).unwrap();
        assert_eq!(pinned.addresses, [public_v4, public_v6]);
        let redirect = redirect_url(&incoming, "/same-host").unwrap();
        assert_eq!(redirect.host_str(), pinned.url.host_str());
        let rebound = "192.168.1.20:443".parse::<SocketAddr>().unwrap();
        assert!(public_target(redirect, [public_v4, rebound]).is_err());
        assert!(public_target(incoming.clone(), []).is_err());
        assert!(public_target(incoming, [public_v4; MAX_CLIENT_ADDRESSES + 1]).is_err());
        for address in [
            "10.0.0.1",
            "100.100.100.200",
            "127.0.0.1",
            "168.63.129.16",
            "169.254.169.254",
            "172.16.0.1",
            "192.0.0.1",
            "192.168.0.1",
            "198.18.0.1",
            "203.0.113.1",
            "224.1.2.3",
            "::1",
            "::ffff:8.8.8.8",
            "64:ff9b::a00:1",
            "2001:db8::4",
            "2002:7f00:1::",
            "3fff::1",
            "fd00:ec2::254",
            "fe80::12",
            "ff02::1",
        ] {
            assert!(!public_ip(address.parse::<IpAddr>().unwrap()), "{address}");
        }
    }

    #[test]
    fn extracts_visible_text_without_script_or_attribute_contents() {
        let page = r#"<html><HEAD><title>R&amp;D &#8212; Public report</title>
            <script type="module">alert("script secret"); </SCRIPT><style>style secret</style></HEAD>
            <body><nav>navigation unrelated</nav><!-- comment secret -->
            <p title="one > two">The public findings are in the <a href="javascript:alert('link secret')">research report</a>.</p>
            <p>Research results cover &#x77;eb sources and citations.</p>
            <script>document.body.innerHTML = 'script secret';</script>
            <noscript>noscript secret</noscript>
            <footer>footer secret</footer></body></html>"#;
        let document = html_text(page);
        assert_eq!(document.title, "R&D — Public report");
        let excerpt = choose_excerpt(&document.body, "public findings");
        assert!(excerpt.contains("public findings are in the research report"));
        assert!(excerpt.contains("web sources and citations"));
        assert!(!excerpt.contains("secret"));
        assert!(!excerpt.contains("unrelated"));
    }

    #[tokio::test]
    async fn cancellation_preempts_a_network_leg() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = cancellable(&cancel, async {
            panic!("network work was polled after cancellation")
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), CANCELLED);
        let result = gather("https://www.example.com/", cancel).await;
        assert_eq!(result.err().unwrap().to_string(), CANCELLED);
    }
}
