//! Origin-bound, GET-only GitHub pull request handle for `review-kernel`.
//!
//! Only `review-kernel` owns live HTTP transport (`ureq` with `rustls`) and holds the GitHub
//! token. Plugins receive [`plugin_api::GitHubPrReader`] and never see the token value, never
//! choose a URL or HTTP method, and cannot write to GitHub.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use plugin_api::{
    CheckRuns, GitHubPrReader, MAX_GITHUB_PAGES, PagedList, PluginError, PrCheckRun,
    PrIssueComment, PrReviewComment, PullRequestInfo,
};
use serde::Deserialize;

use crate::config::Origin;
use crate::secrets::{GitHubCredential, Secrets};

/// Default GitHub REST API origin.
pub const DEFAULT_GITHUB_API_ORIGIN: &str = "https://api.github.com";

/// Maximum number of same-origin redirects followed for one GET request.
const MAX_SAME_ORIGIN_REDIRECTS: u8 = 3;

/// Maximum size of one GitHub REST JSON response body (4 MiB).
const MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;

/// Global request timeout for one GitHub API GET call.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Validated GitHub repository identifier (`owner/name`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitHubRepo {
    owner: String,
    name: String,
}

impl GitHubRepo {
    /// Parses `owner/name`, rejecting empty segments, `.` / `..`, extra slashes, and any
    /// character outside `[A-Za-z0-9._-]`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let Some((owner, name)) = raw.split_once('/') else {
            return Err("expected `<owner>/<name>`".into());
        };
        if name.contains('/') {
            return Err("expected `<owner>/<name>` with a single `/`".into());
        }
        let valid_part = |part: &str| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        };
        if !valid_part(owner) || !valid_part(name) {
            return Err(
                "owner and repository name must be non-empty and use only letters, digits, `.`, `_` or `-`"
                    .into(),
            );
        }
        Ok(GitHubRepo {
            owner: owner.to_string(),
            name: name.to_string(),
        })
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl fmt::Display for GitHubRepo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

/// Validated target configuration for the kernel's live GitHub pull request handle.
///
/// Holds only the API origin, repository, pull request number, and optional pinned head commit
/// SHA. It holds no secret store or token: [`crate::Host`] builds [`GitHubPrHandle`] from this
/// configuration and its own [`Secrets`] store when a review starts, so passing a second secret
/// store does not compile:
///
/// ```compile_fail,E0061
/// use review_kernel::config::Origin;
/// use review_kernel::{DEFAULT_GITHUB_API_ORIGIN, GitHubPrConfig, GitHubRepo, Secrets};
///
/// let origin = Origin::try_from(DEFAULT_GITHUB_API_ORIGIN.to_string()).unwrap();
/// let repo = GitHubRepo::parse("octocat/hello-world").unwrap();
/// let second_store = Secrets::default().with_github_tokens([Some("ghp_second".to_string())]);
/// let _config = GitHubPrConfig::new(origin, repo, 42, &second_store);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitHubPrConfig {
    origin: Origin,
    base_url: String,
    origin_key: OriginKey,
    repo: GitHubRepo,
    pr_number: u64,
    reviewed_head: Option<String>,
    #[cfg(any(test, feature = "test-support"))]
    loopback_tcp: bool,
}

impl GitHubPrConfig {
    /// Validates the `https://` API origin, repository, and pull request number (`>= 1`).
    pub fn new(origin: Origin, repo: GitHubRepo, pr_number: u64) -> Result<Self, String> {
        if pr_number == 0 {
            return Err("pull request number must be at least 1".into());
        }
        let origin_key = OriginKey::parse(origin.as_str())
            .ok_or_else(|| "GitHub API origin must be a valid https:// origin".to_string())?;
        let base_url = origin.as_str().trim_end_matches('/').to_string();
        Ok(GitHubPrConfig {
            origin,
            base_url,
            origin_key,
            repo,
            pr_number,
            reviewed_head: None,
            #[cfg(any(test, feature = "test-support"))]
            loopback_tcp: false,
        })
    }

    /// Pins check-run lookups to the kernel's resolved head commit SHA instead of the PR head
    /// reported by the GitHub API, preventing a moving PR branch from returning checks for a
    /// different commit than the one under review.
    pub fn with_reviewed_head(mut self, head_sha: impl Into<String>) -> Self {
        self.reviewed_head = Some(head_sha.into());
        self
    }

    /// Routes the live `ureq` transport over plain loopback TCP (`127.0.0.1` only) so host-level
    /// tests can inspect the real HTTP `Authorization` header against a local mock server.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_loopback_tcp(mut self) -> Self {
        assert_eq!(
            self.origin_key.host, "127.0.0.1",
            "with_loopback_tcp only allows 127.0.0.1 origins"
        );
        self.loopback_tcp = true;
        self
    }

    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    pub fn repo(&self) -> &GitHubRepo {
        &self.repo
    }

    pub fn pr_number(&self) -> u64 {
        self.pr_number
    }

    pub fn reviewed_head(&self) -> Option<&str> {
        self.reviewed_head.as_deref()
    }
}

/// One HTTP response from [`GitHubTransport`].
#[derive(Clone, Debug)]
struct HttpResponse {
    status: u16,
    location: Option<String>,
    link: Option<String>,
    rate_limit_remaining: Option<String>,
    retry_after: Option<String>,
    body: String,
}

/// Internal GET-only HTTP transport abstraction so unit tests exercise origin binding, redirects,
/// pagination, error mapping, and token isolation without live network I/O.
trait GitHubTransport: Send + Sync {
    fn get(&self, url: &str, token: Option<&str>) -> Result<HttpResponse, PluginError>;
}

#[cfg(any(test, feature = "test-support"))]
mod loopback_transport {
    use std::fmt;

    use ureq::unversioned::transport::{
        Buffers, ConnectionDetails, Connector, NextTimeout, TcpConnector, Transport,
    };

    /// Wraps a loopback TCP transport so `ureq`'s `https_only(true)` check accepts local mock
    /// servers bound on `127.0.0.1` in tests without disabling production TLS or `https://` origin
    /// validation.
    pub(super) struct LoopbackTcpTransport<T>(T);

    impl<T: fmt::Debug> fmt::Debug for LoopbackTcpTransport<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_tuple("LoopbackTcpTransport")
                .field(&self.0)
                .finish()
        }
    }

    impl<T: Transport> Transport for LoopbackTcpTransport<T> {
        fn buffers(&mut self) -> &mut dyn Buffers {
            self.0.buffers()
        }

        fn transmit_output(
            &mut self,
            amount: usize,
            timeout: NextTimeout,
        ) -> Result<(), ureq::Error> {
            self.0.transmit_output(amount, timeout)
        }

        fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
            self.0.await_input(timeout)
        }

        fn is_open(&mut self) -> bool {
            self.0.is_open()
        }

        fn is_tls(&self) -> bool {
            true
        }
    }

    #[derive(Debug, Default)]
    pub(super) struct LoopbackTcpConnector;

    impl Connector<()> for LoopbackTcpConnector {
        type Out = LoopbackTcpTransport<Box<dyn Transport>>;

        fn connect(
            &self,
            details: &ConnectionDetails,
            chained: Option<()>,
        ) -> Result<Option<Self::Out>, ureq::Error> {
            let is_loopback = details.uri.host().is_some_and(|h| h == "127.0.0.1")
                && !details.addrs.is_empty()
                && details.addrs.iter().all(|addr| addr.ip().is_loopback());
            if !is_loopback {
                return Err(ureq::Error::HostNotFound);
            }
            let Some(inner) = TcpConnector::default().connect(details, chained)? else {
                return Ok(None);
            };
            Ok(Some(LoopbackTcpTransport(Box::new(inner))))
        }
    }
}

/// Live `ureq` HTTPS transport with redirects disabled so [`GitHubPrHandle`] enforces same-origin
/// redirect checks itself.
struct UreqTransport {
    agent: ureq::Agent,
}

impl UreqTransport {
    fn config() -> ureq::config::Config {
        ureq::Agent::config_builder()
            .https_only(true)
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .user_agent("bytemark-review")
            .build()
    }

    fn new() -> Self {
        UreqTransport {
            agent: ureq::Agent::new_with_config(Self::config()),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn loopback_tcp() -> Self {
        UreqTransport {
            agent: ureq::Agent::with_parts(
                Self::config(),
                loopback_transport::LoopbackTcpConnector,
                ureq::unversioned::resolver::DefaultResolver::default(),
            ),
        }
    }
}

impl GitHubTransport for UreqTransport {
    fn get(&self, url: &str, token: Option<&str>) -> Result<HttpResponse, PluginError> {
        let mut req = self
            .agent
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(token) = token.filter(|t| !t.is_empty()) {
            req = req.header("Authorization", &format!("Bearer {token}"));
        }
        let mut response = req
            .call()
            .map_err(|_| PluginError::Transient("GitHub API GET request failed".into()))?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let location = header("location");
        let link = header("link");
        let rate_limit_remaining = header("x-ratelimit-remaining");
        let retry_after = header("retry-after");
        let body = if (200..300).contains(&status) {
            response
                .body_mut()
                .with_config()
                .limit(MAX_RESPONSE_BYTES)
                .read_to_string()
                .map_err(|_| {
                    PluginError::BadResult(
                        "GitHub API response body exceeded limit or was not valid UTF-8".into(),
                    )
                })?
        } else {
            // Never copy error response bodies into diagnostics.
            String::new()
        };
        Ok(HttpResponse {
            status,
            location,
            link,
            rate_limit_remaining,
            retry_after,
            body,
        })
    }
}

/// Origin-bound GET-only GitHub PR reader owned by the kernel.
///
/// Only [`crate::Host`] constructs a live handle, using its own [`Secrets`] store when a review
/// starts. Callers outside `review-kernel` cannot invoke `GitHubPrHandle::new` or bind a handle
/// to a second secret store:
///
/// ```compile_fail,E0624
/// use review_kernel::config::Origin;
/// use review_kernel::{
///     DEFAULT_GITHUB_API_ORIGIN, GitHubPrConfig, GitHubPrHandle, GitHubRepo, Secrets,
/// };
///
/// let origin = Origin::try_from(DEFAULT_GITHUB_API_ORIGIN.to_string()).unwrap();
/// let repo = GitHubRepo::parse("octocat/hello-world").unwrap();
/// let config = GitHubPrConfig::new(origin, repo, 42).unwrap();
/// let second_store = Secrets::default().with_github_tokens([Some("ghp_second".to_string())]);
/// let _handle = GitHubPrHandle::new(&config, &second_store);
/// ```
///
/// ```compile_fail,E0624
/// use review_kernel::config::Origin;
/// use review_kernel::{DEFAULT_GITHUB_API_ORIGIN, GitHubPrHandle, GitHubRepo, Secrets};
///
/// let origin = Origin::try_from(DEFAULT_GITHUB_API_ORIGIN.to_string()).unwrap();
/// let repo = GitHubRepo::parse("octocat/hello-world").unwrap();
/// let second_store = Secrets::default().with_github_tokens([Some("ghp_second".to_string())]);
/// let _handle = GitHubPrHandle::new(origin, repo, 42, &second_store);
/// ```
pub struct GitHubPrHandle {
    origin: Origin,
    base_url: String,
    origin_key: OriginKey,
    repo: GitHubRepo,
    pr_number: u64,
    reviewed_head: Option<String>,
    credential: Option<GitHubCredential>,
    transport: Box<dyn GitHubTransport>,
    cached_pr: Mutex<Option<PullRequestInfo>>,
}

impl fmt::Debug for GitHubPrHandle {
    // Never prints the token value.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubPrHandle")
            .field("origin", &self.origin.as_str())
            .field("repo", &self.repo.to_string())
            .field("pr_number", &self.pr_number)
            .field("has_token", &self.credential.is_some())
            .finish()
    }
}

impl GitHubPrHandle {
    /// Creates a live HTTPS origin-bound handle from a validated [`GitHubPrConfig`] and the
    /// host's own [`Secrets`] store. Crate-private so no external caller can build a handle from
    /// a separate secret store.
    pub(crate) fn new(config: &GitHubPrConfig, secrets: &Secrets) -> Self {
        #[cfg(any(test, feature = "test-support"))]
        let transport: Box<dyn GitHubTransport> = if config.loopback_tcp {
            Box::new(UreqTransport::loopback_tcp())
        } else {
            Box::new(UreqTransport::new())
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let transport: Box<dyn GitHubTransport> = Box::new(UreqTransport::new());

        Self::with_transport(config, secrets, transport)
    }

    fn with_transport(
        config: &GitHubPrConfig,
        secrets: &Secrets,
        transport: Box<dyn GitHubTransport>,
    ) -> Self {
        GitHubPrHandle {
            origin: config.origin.clone(),
            base_url: config.base_url.clone(),
            origin_key: config.origin_key.clone(),
            repo: config.repo.clone(),
            pr_number: config.pr_number,
            reviewed_head: config.reviewed_head.clone(),
            credential: secrets.github_credential().cloned(),
            transport,
            cached_pr: Mutex::new(None),
        }
    }

    fn endpoint(&self, suffix: &str) -> String {
        format!(
            "{}/repos/{}/{}{suffix}",
            self.base_url,
            self.repo.owner(),
            self.repo.name()
        )
    }

    fn get_json(&self, initial_url: &str) -> Result<(String, Option<String>), PluginError> {
        let mut current = initial_url.to_string();
        for hop in 0..=MAX_SAME_ORIGIN_REDIRECTS {
            if !self.is_same_origin(&current) {
                return Err(PluginError::Request(
                    "refused cross-origin GitHub API request".into(),
                ));
            }
            let token = self.credential.as_ref().map(GitHubCredential::value);
            let response = self.transport.get(&current, token)?;
            if (200..300).contains(&response.status) {
                return Ok((response.body, response.link));
            }
            if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_SAME_ORIGIN_REDIRECTS {
                    return Err(PluginError::Request(
                        "GitHub API exceeded redirect limit".into(),
                    ));
                }
                let Some(location) = response.location.as_deref() else {
                    return Err(PluginError::Request(
                        "GitHub API redirect lacked a Location header".into(),
                    ));
                };
                let next = self.resolve_same_origin_url(location).ok_or_else(|| {
                    PluginError::Request("refused cross-origin redirect from GitHub API".into())
                })?;
                current = next;
                continue;
            }
            return Err(map_http_error(&response));
        }
        Err(PluginError::Request(
            "GitHub API exceeded redirect limit".into(),
        ))
    }

    fn is_same_origin(&self, url: &str) -> bool {
        let Some(key) = OriginKey::parse(url) else {
            return false;
        };
        key == self.origin_key
    }

    /// Resolves a redirect `Location` or pagination `Link` URL, returning `None` if it leaves the
    /// configured `https://` origin.
    fn resolve_same_origin_url(&self, target: &str) -> Option<String> {
        let target = target.trim();
        if target.is_empty() {
            return None;
        }
        if target.starts_with("//") {
            return None;
        }
        if target.starts_with('/') {
            let full = format!("{}{target}", self.origin_key.authority_prefix());
            return self.is_same_origin(&full).then_some(full);
        }
        self.is_same_origin(target).then(|| target.to_string())
    }

    fn fetch_pages<T, F>(
        &self,
        initial_url: String,
        max_pages: u32,
        mut parse_page: F,
    ) -> Result<PagedList<T>, PluginError>
    where
        F: FnMut(&str) -> Result<Vec<T>, PluginError>,
    {
        let limit = max_pages.clamp(1, MAX_GITHUB_PAGES);
        let mut items = Vec::new();
        let mut next_url = Some(initial_url);
        let mut pages = 0u32;
        let mut truncated = false;

        while let Some(url) = next_url.take() {
            if pages >= limit {
                truncated = true;
                break;
            }
            let (body, link) = self.get_json(&url)?;
            items.extend(parse_page(&body)?);
            pages += 1;
            if let Some(raw_next) = link.as_deref().and_then(parse_next_link) {
                let resolved = self.resolve_same_origin_url(raw_next).ok_or_else(|| {
                    PluginError::Request(
                        "refused cross-origin pagination link from GitHub API".into(),
                    )
                })?;
                if pages >= limit {
                    truncated = true;
                    break;
                }
                next_url = Some(resolved);
            }
        }
        Ok(PagedList::new(items, truncated))
    }
}

impl GitHubPrReader for GitHubPrHandle {
    fn pull_request(&self) -> Result<PullRequestInfo, PluginError> {
        if let Ok(guard) = self.cached_pr.lock()
            && let Some(cached) = guard.as_ref()
        {
            return Ok(cached.clone());
        }
        let url = self.endpoint(&format!("/pulls/{}", self.pr_number));
        let (body, _) = self.get_json(&url)?;
        let info = parse_pull_request_json(&body)?;
        if let Ok(mut guard) = self.cached_pr.lock() {
            *guard = Some(info.clone());
        }
        Ok(info)
    }

    fn issue_comments(&self, max_pages: u32) -> Result<PagedList<PrIssueComment>, PluginError> {
        let url = self.endpoint(&format!("/issues/{}/comments?per_page=100", self.pr_number));
        self.fetch_pages(url, max_pages, parse_issue_comments_json)
    }

    fn review_comments(&self, max_pages: u32) -> Result<PagedList<PrReviewComment>, PluginError> {
        let url = self.endpoint(&format!("/pulls/{}/comments?per_page=100", self.pr_number));
        self.fetch_pages(url, max_pages, parse_review_comments_json)
    }

    fn check_runs(&self, max_pages: u32) -> Result<CheckRuns, PluginError> {
        let owned_sha;
        let sha = match &self.reviewed_head {
            Some(pinned) => pinned.as_str(),
            None => {
                owned_sha = self.pull_request()?.head_sha;
                owned_sha.as_str()
            }
        };
        let valid_sha = (sha.len() == 40 || sha.len() == 64)
            && sha
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
        if !valid_sha {
            return Err(PluginError::BadResult(
                "GitHub pull request metadata returned an invalid head commit SHA".into(),
            ));
        }
        let url = self.endpoint(&format!("/commits/{sha}/check-runs?per_page=100"));
        let runs = self.fetch_pages(url, max_pages, parse_check_runs_json)?;
        Ok(CheckRuns::new(sha, runs))
    }
}

/// Wraps `inner` so that the text of its pull request, comments and check runs holds no secret in
/// `secrets`. A context pack or a tool can cut that text before the kernel sees its output, and a
/// cut through a secret would leave a part that no later redaction finds.
pub(crate) fn redact_pull_request(
    inner: Arc<dyn GitHubPrReader>,
    secrets: Secrets,
) -> Arc<dyn GitHubPrReader> {
    Arc::new(RedactedPullRequest { inner, secrets })
}

struct RedactedPullRequest {
    inner: Arc<dyn GitHubPrReader>,
    secrets: Secrets,
}

impl RedactedPullRequest {
    fn redact<'a>(&self, texts: impl IntoIterator<Item = &'a mut String>) {
        for text in texts {
            *text = self.secrets.redact(text).into_owned();
        }
    }
}

impl GitHubPrReader for RedactedPullRequest {
    fn pull_request(&self) -> Result<PullRequestInfo, PluginError> {
        let mut info = self.inner.pull_request()?;
        self.redact([
            &mut info.title,
            &mut info.body,
            &mut info.author,
            &mut info.base_ref,
            &mut info.head_ref,
        ]);
        self.redact(&mut info.labels);
        Ok(info)
    }

    fn issue_comments(&self, max_pages: u32) -> Result<PagedList<PrIssueComment>, PluginError> {
        let mut list = self.inner.issue_comments(max_pages)?;
        for comment in &mut list.items {
            self.redact([&mut comment.author, &mut comment.body]);
        }
        Ok(list)
    }

    fn review_comments(&self, max_pages: u32) -> Result<PagedList<PrReviewComment>, PluginError> {
        let mut list = self.inner.review_comments(max_pages)?;
        for comment in &mut list.items {
            self.redact([&mut comment.author, &mut comment.path, &mut comment.body]);
        }
        Ok(list)
    }

    fn check_runs(&self, max_pages: u32) -> Result<CheckRuns, PluginError> {
        let mut checks = self.inner.check_runs(max_pages)?;
        for run in &mut checks.runs.items {
            self.redact([&mut run.name]);
            self.redact(&mut run.title);
            self.redact(&mut run.summary);
        }
        Ok(checks)
    }
}

/// Maps a non-2xx HTTP status to the kernel's [`PluginError`] classes without quoting the body.
fn map_http_error(response: &HttpResponse) -> PluginError {
    let status = response.status;
    let rate_limited = response
        .rate_limit_remaining
        .as_deref()
        .is_some_and(|v| v.trim() == "0")
        || response.retry_after.is_some();
    match status {
        429 => PluginError::Quota("GitHub API rate limit exceeded (HTTP 429)".into()),
        403 if rate_limited => {
            PluginError::Quota("GitHub API rate limit exceeded (HTTP 403)".into())
        }
        401 | 403 => PluginError::Auth(format!(
            "GitHub API denied access to the pull request (HTTP {status})"
        )),
        500..=599 => PluginError::Transient(format!("GitHub API server error (HTTP {status})")),
        _ => PluginError::Request(format!("GitHub API request failed (HTTP {status})")),
    }
}

/// Parsed `https://` origin key: lowercase host and effective port (443 when omitted).
#[derive(Clone, Debug, PartialEq, Eq)]
struct OriginKey {
    host: String,
    port: u16,
}

impl OriginKey {
    fn parse(url: &str) -> Option<Self> {
        let rest = url.strip_prefix("https://")?;
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if authority.is_empty() || authority.contains('@') {
            return None;
        }
        let (host, explicit_port) = match authority.split_once(':') {
            Some((host, port_str)) => {
                if port_str.is_empty() || !port_str.chars().all(|c| c.is_ascii_digit()) {
                    return None;
                }
                let port: u16 = port_str.parse().ok()?;
                (host, Some(port))
            }
            None => (authority, None),
        };
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        {
            return None;
        }
        Some(OriginKey {
            host: host.to_ascii_lowercase(),
            port: explicit_port.unwrap_or(443),
        })
    }

    fn authority_prefix(&self) -> String {
        if self.port == 443 {
            format!("https://{}", self.host)
        } else {
            format!("https://{}:{}", self.host, self.port)
        }
    }
}

/// Extracts the `rel="next"` URL from an RFC 5988 `Link` header.
fn parse_next_link(header: &str) -> Option<&str> {
    for part in header.split(',') {
        let mut segments = part.split(';');
        let url_part = segments.next()?.trim();
        let url = url_part.strip_prefix('<')?.strip_suffix('>')?;
        let is_next = segments.any(|param| {
            let param = param.trim();
            param == "rel=\"next\"" || param == "rel=next"
        });
        if is_next {
            return Some(url);
        }
    }
    None
}

// --- Pure GitHub REST JSON parsers (shared by live transport and test fixtures) ---

#[derive(Deserialize)]
struct RawUser {
    login: Option<String>,
}

#[derive(Deserialize)]
struct RawLabel {
    name: String,
}

#[derive(Deserialize)]
struct RawRef {
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    sha: Option<String>,
}

#[derive(Deserialize)]
struct RawPullRequest {
    number: u64,
    title: Option<String>,
    body: Option<String>,
    state: Option<String>,
    draft: Option<bool>,
    user: Option<RawUser>,
    base: Option<RawRef>,
    head: Option<RawRef>,
    #[serde(default)]
    labels: Vec<RawLabel>,
}

#[derive(Deserialize)]
struct RawIssueComment {
    id: u64,
    user: Option<RawUser>,
    created_at: Option<String>,
    body: Option<String>,
}

#[derive(Deserialize)]
struct RawReviewComment {
    id: u64,
    user: Option<RawUser>,
    path: Option<String>,
    line: Option<u64>,
    original_line: Option<u64>,
    created_at: Option<String>,
    body: Option<String>,
}

#[derive(Deserialize)]
struct RawCheckOutput {
    title: Option<String>,
    summary: Option<String>,
}

#[derive(Deserialize)]
struct RawCheckRun {
    id: u64,
    name: String,
    status: String,
    conclusion: Option<String>,
    output: Option<RawCheckOutput>,
}

#[derive(Deserialize)]
struct RawCheckRunsEnvelope {
    #[serde(default)]
    check_runs: Vec<RawCheckRun>,
}

/// Parses a GitHub REST pull request JSON document into [`PullRequestInfo`].
pub fn parse_pull_request_json(json: &str) -> Result<PullRequestInfo, PluginError> {
    let raw: RawPullRequest = serde_json::from_str(json).map_err(|_| {
        PluginError::BadResult("GitHub pull request payload is not valid JSON".into())
    })?;
    let base_ref = raw
        .base
        .as_ref()
        .and_then(|r| r.git_ref.clone())
        .unwrap_or_default();
    let head_ref = raw
        .head
        .as_ref()
        .and_then(|r| r.git_ref.clone())
        .unwrap_or_default();
    let head_sha = raw
        .head
        .as_ref()
        .and_then(|r| r.sha.clone())
        .unwrap_or_default();
    Ok(PullRequestInfo::new(
        raw.number,
        raw.title.unwrap_or_default(),
        raw.body.unwrap_or_default(),
        raw.state.unwrap_or_default(),
        raw.draft.unwrap_or(false),
        raw.user
            .and_then(|u| u.login)
            .unwrap_or_else(|| "unknown".into()),
        base_ref,
        head_ref,
        head_sha,
        raw.labels.into_iter().map(|l| l.name).collect(),
    ))
}

/// Parses a GitHub REST issue comments JSON array into [`PrIssueComment`] items.
pub fn parse_issue_comments_json(json: &str) -> Result<Vec<PrIssueComment>, PluginError> {
    let raw: Vec<RawIssueComment> = serde_json::from_str(json).map_err(|_| {
        PluginError::BadResult("GitHub issue comments payload is not valid JSON".into())
    })?;
    Ok(raw
        .into_iter()
        .map(|c| {
            PrIssueComment::new(
                c.id,
                c.user
                    .and_then(|u| u.login)
                    .unwrap_or_else(|| "unknown".into()),
                c.created_at.unwrap_or_default(),
                c.body.unwrap_or_default(),
            )
        })
        .collect())
}

/// Parses a GitHub REST pull request review comments JSON array into [`PrReviewComment`] items.
pub fn parse_review_comments_json(json: &str) -> Result<Vec<PrReviewComment>, PluginError> {
    let raw: Vec<RawReviewComment> = serde_json::from_str(json).map_err(|_| {
        PluginError::BadResult("GitHub review comments payload is not valid JSON".into())
    })?;
    Ok(raw
        .into_iter()
        .map(|c| {
            PrReviewComment::new(
                c.id,
                c.user
                    .and_then(|u| u.login)
                    .unwrap_or_else(|| "unknown".into()),
                c.path.unwrap_or_default(),
                c.line.or(c.original_line),
                c.created_at.unwrap_or_default(),
                c.body.unwrap_or_default(),
            )
        })
        .collect())
}

/// Parses a GitHub REST check-runs JSON envelope into [`PrCheckRun`] items.
pub fn parse_check_runs_json(json: &str) -> Result<Vec<PrCheckRun>, PluginError> {
    let raw: RawCheckRunsEnvelope = serde_json::from_str(json).map_err(|_| {
        PluginError::BadResult("GitHub check runs payload is not valid JSON".into())
    })?;
    Ok(raw
        .check_runs
        .into_iter()
        .map(|run| {
            let (title, summary) = match run.output {
                Some(out) => (out.title, out.summary),
                None => (None, None),
            };
            PrCheckRun::new(run.id, run.name, run.status, run.conclusion, title, summary)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::secrets::REDACTED;

    struct RecordedRequest {
        url: String,
        token: Option<String>,
    }

    struct MockTransport {
        responses: Mutex<VecDeque<HttpResponse>>,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
    }

    impl MockTransport {
        fn new(responses: Vec<HttpResponse>) -> (Self, Arc<Mutex<Vec<RecordedRequest>>>) {
            let requests = Arc::new(Mutex::new(Vec::new()));
            (
                MockTransport {
                    responses: Mutex::new(VecDeque::from(responses)),
                    requests: Arc::clone(&requests),
                },
                requests,
            )
        }
    }

    impl GitHubTransport for MockTransport {
        fn get(&self, url: &str, token: Option<&str>) -> Result<HttpResponse, PluginError> {
            self.requests.lock().unwrap().push(RecordedRequest {
                url: url.to_string(),
                token: token.map(str::to_string),
            });
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| PluginError::Transient("unexpected extra request".into()))
        }
    }

    fn ok_resp(body: &str, link: Option<&str>) -> HttpResponse {
        HttpResponse {
            status: 200,
            location: None,
            link: link.map(str::to_string),
            rate_limit_remaining: None,
            retry_after: None,
            body: body.to_string(),
        }
    }

    fn status_resp(status: u16, body: &str) -> HttpResponse {
        HttpResponse {
            status,
            location: None,
            link: None,
            rate_limit_remaining: None,
            retry_after: None,
            body: body.to_string(),
        }
    }

    fn make_handle(
        responses: Vec<HttpResponse>,
        token: Option<&str>,
    ) -> (GitHubPrHandle, Arc<Mutex<Vec<RecordedRequest>>>) {
        let secrets = Secrets::default().with_github_tokens([token.map(str::to_string)]);
        handle_from_store(responses, &secrets)
    }

    fn handle_from_store(
        responses: Vec<HttpResponse>,
        secrets: &Secrets,
    ) -> (GitHubPrHandle, Arc<Mutex<Vec<RecordedRequest>>>) {
        handle_from_config(responses, secrets, None)
    }

    fn handle_from_config(
        responses: Vec<HttpResponse>,
        secrets: &Secrets,
        reviewed_head: Option<&str>,
    ) -> (GitHubPrHandle, Arc<Mutex<Vec<RecordedRequest>>>) {
        let (transport, requests) = MockTransport::new(responses);
        let origin = Origin::try_from(DEFAULT_GITHUB_API_ORIGIN.to_string()).unwrap();
        let repo = GitHubRepo::parse("octocat/hello-world").unwrap();
        let mut config = GitHubPrConfig::new(origin, repo, 42).unwrap();
        if let Some(head) = reviewed_head {
            config = config.with_reviewed_head(head);
        }
        let handle = GitHubPrHandle::with_transport(&config, secrets, Box::new(transport));
        (handle, requests)
    }

    #[test]
    fn the_token_sent_for_authorization_is_redacted_from_returned_text() {
        let gh = "ghp_from_gh_token_variable";
        let github = "ghp_from_github_token_variable";
        for (tokens, sent) in [
            ([Some(gh), Some(github)], gh),
            ([None, Some(github)], github),
            ([Some(""), Some(github)], github),
            ([Some(gh), None], gh),
        ] {
            let secrets = Secrets::new(["provider-key".to_string()])
                .with_github_tokens(tokens.map(|t| t.map(str::to_string)));
            let body = format!("{gh} and {github}");
            let pr_json = serde_json::json!({
                "number": 42,
                "title": format!("title {body}"),
                "body": format!("body {body}"),
                "user": {"login": "alice"},
                "head": {"sha": "0123456789abcdef0123456789abcdef01234567"},
                "labels": [],
            })
            .to_string();
            let (handle, reqs) = handle_from_store(vec![ok_resp(&pr_json, None)], &secrets);
            let pr = handle.pull_request().unwrap();
            let recorded = reqs.lock().unwrap()[0].token.clone();
            assert_eq!(recorded.as_deref(), Some(sent), "{tokens:?}");

            // The kernel passes every tool result through this store before the model sees it.
            let returned = format!("{} {}", pr.title, pr.body);
            let redacted = secrets.redact(&returned);
            assert!(!redacted.contains(sent), "{tokens:?}: {redacted}");
            for set in tokens.iter().flatten().filter(|t| !t.is_empty()) {
                assert!(!redacted.contains(set), "{tokens:?}: {redacted}");
            }
            assert!(redacted.contains(REDACTED), "{redacted}");
        }
    }

    #[test]
    fn repo_parser_accepts_owner_name_and_rejects_traversal() {
        let ok = GitHubRepo::parse("Bytefloww1013/ByteMark").unwrap();
        assert_eq!(ok.owner(), "Bytefloww1013");
        assert_eq!(ok.name(), "ByteMark");
        for bad in [
            "", "noslash", "a/b/c", "../b", "a/..", "a/b?x=1", "a/b#frag", "a/", "/b",
        ] {
            assert!(GitHubRepo::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn refuses_cross_origin_redirect_and_never_sends_second_request() {
        for location in [
            "https://evil.example/steal",
            "http://api.github.com/repos/octocat/hello-world/pulls/42",
            "https://api.github.com:8443/repos/octocat/hello-world/pulls/42",
            "//evil.example/steal",
        ] {
            let (handle, reqs) = make_handle(
                vec![HttpResponse {
                    status: 302,
                    location: Some(location.into()),
                    link: None,
                    rate_limit_remaining: None,
                    retry_after: None,
                    body: "secret-body-text".into(),
                }],
                Some("ghp_super_secret_token_value"),
            );
            let err = handle.pull_request().unwrap_err();
            assert!(matches!(err, PluginError::Request(_)), "{location}: {err}");
            assert!(err.message().contains("cross-origin redirect"), "{err}");
            assert!(!err.message().contains("secret-body-text"), "{err}");
            assert!(
                !err.message().contains("ghp_super_secret_token_value"),
                "{err}"
            );
            assert_eq!(reqs.lock().unwrap().len(), 1, "{location}");
        }
    }

    #[test]
    fn follows_same_origin_redirect_and_debug_never_exposes_token() {
        let pr_json = r#"{"number":42,"title":"Fix bug","body":"Details","state":"open","draft":false,"user":{"login":"alice"},"base":{"ref":"main"},"head":{"ref":"fix","sha":"0123456789abcdef0123456789abcdef01234567"},"labels":[{"name":"bug"}]}"#;
        let (handle, reqs) = make_handle(
            vec![
                HttpResponse {
                    status: 301,
                    location: Some("https://api.github.com/repositories/1/pulls/42".into()),
                    link: None,
                    rate_limit_remaining: None,
                    retry_after: None,
                    body: String::new(),
                },
                ok_resp(pr_json, None),
            ],
            Some("ghp_never_show_this_token"),
        );
        let debug = format!("{handle:?}");
        assert!(!debug.contains("ghp_never_show_this_token"), "{debug}");

        let pr = handle.pull_request().unwrap();
        assert_eq!(pr.number, 42);
        assert_eq!(pr.title, "Fix bug");
        assert_eq!(pr.labels, vec!["bug"]);
        let reqs = reqs.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].token.as_deref(), Some("ghp_never_show_this_token"));
        assert_eq!(
            reqs[1].url,
            "https://api.github.com/repositories/1/pulls/42"
        );
    }

    #[test]
    fn caps_pagination_and_refuses_cross_origin_next_link() {
        let page1 =
            r#"[{"id":1,"user":{"login":"a"},"created_at":"2026-01-01T00:00:00Z","body":"first"}]"#;
        let page2 = r#"[{"id":2,"user":{"login":"b"},"created_at":"2026-01-02T00:00:00Z","body":"second"}]"#;
        let (handle, reqs) = make_handle(
            vec![
                ok_resp(
                    page1,
                    Some(
                        "<https://api.github.com/repos/octocat/hello-world/issues/42/comments?page=2>; rel=\"next\"",
                    ),
                ),
                ok_resp(
                    page2,
                    Some(
                        "<https://api.github.com/repos/octocat/hello-world/issues/42/comments?page=3>; rel=\"next\"",
                    ),
                ),
            ],
            None,
        );
        let list = handle.issue_comments(2).unwrap();
        assert_eq!(list.items.len(), 2);
        assert!(list.truncated);
        assert_eq!(reqs.lock().unwrap().len(), 2);

        let (handle_evil, _) = make_handle(
            vec![ok_resp(
                page1,
                Some("<https://evil.example/page2>; rel=\"next\""),
            )],
            Some("ghp_secret"),
        );
        let err = handle_evil.issue_comments(2).unwrap_err();
        assert!(matches!(err, PluginError::Request(_)), "{err}");
        assert!(
            err.message().contains("cross-origin pagination link"),
            "{err}"
        );
    }

    #[test]
    fn maps_http_error_classes_without_leaking_response_bodies() {
        let cases: &[(HttpResponse, &str)] = &[
            (status_resp(401, "leaked-401-body"), "auth"),
            (status_resp(403, "leaked-403-body"), "auth"),
            (
                HttpResponse {
                    status: 403,
                    location: None,
                    link: None,
                    rate_limit_remaining: Some("0".into()),
                    retry_after: None,
                    body: "leaked-rate-body".into(),
                },
                "quota",
            ),
            (status_resp(429, "leaked-429-body"), "quota"),
            (status_resp(502, "leaked-502-body"), "transient"),
            (status_resp(404, "leaked-404-body"), "request"),
        ];
        for (resp, want_class) in cases {
            let (handle, _) = make_handle(vec![resp.clone()], Some("ghp_token_secret"));
            let err = handle.pull_request().unwrap_err();
            assert_eq!(err.class(), *want_class, "{err}");
            assert!(!err.message().contains("leaked-"), "{err}");
            assert!(!err.message().contains("ghp_token_secret"), "{err}");
        }
    }

    #[test]
    fn check_runs_uses_reviewed_head_instead_of_moved_pr_head() {
        let reviewed = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let moved = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let pr_json = format!(
            r#"{{"number":42,"title":"PR","body":"","state":"open","head":{{"sha":"{moved}"}},"base":{{"ref":"main"}},"labels":[]}}"#
        );
        let checks_json = r#"{"total_count":1,"check_runs":[{"id":1,"name":"harness","status":"completed","conclusion":"success"}]}"#;
        let (handle, reqs) = handle_from_config(
            vec![ok_resp(&pr_json, None), ok_resp(checks_json, None)],
            &Secrets::default(),
            Some(reviewed),
        );
        let pr = handle.pull_request().unwrap();
        assert_eq!(pr.head_sha, moved);
        let checks = handle.check_runs(2).unwrap();
        assert_eq!(checks.runs.items.len(), 1);
        assert_eq!(checks.commit, reviewed);
        let urls: Vec<String> = reqs.lock().unwrap().iter().map(|r| r.url.clone()).collect();
        assert!(
            urls.iter()
                .any(|u| u.contains(&format!("/commits/{reviewed}/check-runs"))),
            "expected reviewed head URL, got {urls:?}"
        );
        assert!(
            !urls.iter().any(|u| u.contains(moved)),
            "must not query moved PR head {moved}: {urls:?}"
        );
    }

    #[test]
    fn origin_key_treats_explicit_and_default_https_port_as_same_origin() {
        let explicit = OriginKey::parse("https://api.github.com:443/repos/a/b").unwrap();
        let implicit = OriginKey::parse("https://api.github.com/repos/a/b").unwrap();
        let other = OriginKey::parse("https://api.github.com:8443/repos/a/b").unwrap();
        assert_eq!(explicit, implicit);
        assert_eq!(implicit, explicit);
        assert_ne!(explicit, other);
        assert_ne!(implicit, other);
    }

    #[test]
    fn github_pr_config_validates_pr_number_and_preserves_fields() {
        let origin = Origin::try_from(DEFAULT_GITHUB_API_ORIGIN.to_string()).unwrap();
        let repo = GitHubRepo::parse("octocat/hello-world").unwrap();
        assert!(GitHubPrConfig::new(origin.clone(), repo.clone(), 0).is_err());

        let config = GitHubPrConfig::new(origin.clone(), repo.clone(), 84)
            .unwrap()
            .with_reviewed_head("0123456789abcdef0123456789abcdef01234567");
        assert_eq!(config.origin(), &origin);
        assert_eq!(config.repo(), &repo);
        assert_eq!(config.pr_number(), 84);
        assert_eq!(
            config.reviewed_head(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
    }
}
