//! Origin-bound HTTPS transport for model provider plugins.
//!
//! Only `review-kernel` owns live HTTP transport (`ureq` with `rustls`) and holds provider
//! credentials from [`Secrets`]. Provider plugins receive an [`HttpTransport`] handle in
//! [`plugin_api::ProviderCtx`], pass only a relative path and an [`HttpAuth`] scheme, and never
//! see a credential value or choose a host.

use std::fmt;
use std::time::{Duration, Instant};

use plugin_api::{
    BoxFuture, HttpAuth, HttpMethod, HttpRequest, HttpResponse, HttpTransport, PluginError,
};

use crate::secrets::{Secrets, normalize_origin};

/// Default per-request timeout when neither the request nor the run clock supplies one.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Default maximum HTTP response body size (16 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum number of strict same-origin redirects followed for one request.
const MAX_SAME_ORIGIN_REDIRECTS: u8 = 3;

/// Honest User-Agent identifying ByteMark without imitating any third-party client (#18).
pub const USER_AGENT: &str = "bytemark-review/0.1";

/// One outbound HTTP call handed to a [`RawHttpBackend`].
#[derive(Clone, Debug)]
struct RawRequest {
    method: HttpMethod,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    timeout: Duration,
    max_response_bytes: u64,
}

/// Low-level HTTP execution seam so unit tests verify origin binding, auth injection, redirect
/// refusal, timeout capping, body-size limits, and secret redaction with zero network I/O.
trait RawHttpBackend: Send + Sync {
    fn execute(&self, request: &RawRequest) -> Result<HttpResponse, PluginError>;
}

/// Live `ureq` + `rustls` HTTPS backend with redirects disabled so [`KernelHttpTransport`]
/// enforces same-origin checks itself.
struct UreqBackend {
    agent: ureq::Agent,
}

impl UreqBackend {
    fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .https_only(true)
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_global(Some(DEFAULT_REQUEST_TIMEOUT))
            .user_agent(USER_AGENT)
            .build();
        UreqBackend {
            agent: ureq::Agent::new_with_config(config),
        }
    }
}

impl RawHttpBackend for UreqBackend {
    fn execute(&self, request: &RawRequest) -> Result<HttpResponse, PluginError> {
        let result = match request.method {
            HttpMethod::Get => {
                let mut builder = self.agent.get(&request.url);
                for (name, value) in &request.headers {
                    builder = builder.header(name.as_str(), value.as_str());
                }
                builder
                    .config()
                    .timeout_global(Some(request.timeout))
                    .build()
                    .call()
            }
            HttpMethod::Post => {
                let mut builder = self.agent.post(&request.url);
                for (name, value) in &request.headers {
                    builder = builder.header(name.as_str(), value.as_str());
                }
                builder
                    .config()
                    .timeout_global(Some(request.timeout))
                    .build()
                    .send(&request.body[..])
            }
            _ => {
                return Err(PluginError::Request(
                    "unsupported HTTP method for kernel transport".into(),
                ));
            }
        };

        let mut response = result.map_err(map_ureq_error)?;
        let status = response.status().as_u16();
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                let val = value.to_str().ok()?;
                Some((name.as_str().to_ascii_lowercase(), val.to_string()))
            })
            .collect();
        let body = response
            .body_mut()
            .with_config()
            .limit(request.max_response_bytes)
            .read_to_vec()
            .map_err(map_body_error)?;
        Ok(HttpResponse::new(status, headers, body))
    }
}

fn map_ureq_error(err: ureq::Error) -> PluginError {
    match err {
        ureq::Error::Timeout(_) => PluginError::Transient("HTTP request timed out".into()),
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::Io(_)
        | ureq::Error::Tls(_)
        | ureq::Error::Protocol(_)
        | ureq::Error::Decompress(_, _) => {
            PluginError::Transient(format!("HTTP transport error: {err}"))
        }
        ureq::Error::BodyExceedsLimit(limit) => PluginError::BadResult(format!(
            "HTTP response body exceeded the {limit}-byte limit"
        )),
        ureq::Error::BadUri(_)
        | ureq::Error::RequireHttpsOnly(_)
        | ureq::Error::InvalidProxyUrl
        | ureq::Error::RedirectFailed => {
            PluginError::Request(format!("HTTP request rejected: {err}"))
        }
        other => PluginError::Transient(format!("HTTP transport error: {other}")),
    }
}

fn map_body_error(err: ureq::Error) -> PluginError {
    match err {
        ureq::Error::BodyExceedsLimit(limit) => PluginError::BadResult(format!(
            "HTTP response body exceeded the {limit}-byte limit"
        )),
        other => map_ureq_error(other),
    }
}

/// Parsed `https://` origin key: lowercase host and effective port (443 when omitted).
#[derive(Clone, Debug, PartialEq, Eq)]
struct OriginKey {
    host: String,
    port: u16,
}

impl OriginKey {
    fn parse(url: &str) -> Option<(Self, String)> {
        if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return None;
        }
        let rest = url.strip_prefix("https://")?;
        if rest.contains('?') || rest.contains('#') || rest.contains('\\') {
            return None;
        }
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let path = &rest[authority_end..];
        if authority.is_empty() || authority.contains('@') {
            return None;
        }
        let (host, explicit_port) = match authority.split_once(':') {
            Some((host, port_str)) => {
                if port_str.is_empty() || !port_str.chars().all(|c| c.is_ascii_digit()) {
                    return None;
                }
                let port: u16 = port_str.parse().ok()?;
                if port == 0 {
                    return None;
                }
                (host, Some(port))
            }
            None => (authority, None),
        };
        if host.is_empty()
            || host.starts_with('.')
            || host.ends_with('.')
            || host.contains("..")
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        {
            return None;
        }
        if has_traversal_segment(path) {
            return None;
        }
        let normalized_path = path.trim_end_matches('/').to_string();
        Some((
            OriginKey {
                host: host.to_ascii_lowercase(),
                port: explicit_port.unwrap_or(443),
            },
            normalized_path,
        ))
    }

    fn authority_prefix(&self) -> String {
        if self.port == 443 {
            format!("https://{}", self.host)
        } else {
            format!("https://{}:{}", self.host, self.port)
        }
    }
}

fn has_traversal_segment(path: &str) -> bool {
    let path_only = path.split_once('?').map_or(path, |(p, _)| p);
    path_only.split('/').any(|seg| {
        seg == ".."
            || seg.eq_ignore_ascii_case("%2e%2e")
            || seg.eq_ignore_ascii_case(".%2e")
            || seg.eq_ignore_ascii_case("%2e.")
    })
}

/// Returns whether `header_name` is owned exclusively by the kernel transport and must not be set
/// by a plugin.
fn is_kernel_managed_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("x-api-key")
        || name.eq_ignore_ascii_case("host")
        || name.eq_ignore_ascii_case("content-length")
        || name.eq_ignore_ascii_case("transfer-encoding")
}

/// Origin-bound HTTPS transport owned by `review-kernel`.
///
/// Enforces `https://` origins only, binds to one normalized origin from operator config, injects
/// any credential from [`Secrets`] inside the kernel, refuses cross-origin and escaping redirects,
/// caps request timeouts by the remaining run budget, caps response body size, and redacts any
/// secrets from transport error messages.
pub struct KernelHttpTransport {
    origin: String,
    origin_key: OriginKey,
    base_path: String,
    credential: Option<String>,
    secrets: Secrets,
    deadline: Option<Instant>,
    max_response_bytes: u64,
    backend: Box<dyn RawHttpBackend>,
}

impl fmt::Debug for KernelHttpTransport {
    // Never prints the credential value or secret store contents.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KernelHttpTransport")
            .field("origin", &self.origin)
            .field("has_credential", &self.credential.is_some())
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

impl KernelHttpTransport {
    /// Creates a live `ureq` + `rustls` HTTPS transport bound to `origin`.
    ///
    /// Rejects non-`https://` origins, userinfo, queries, fragments, and path traversal. Looks up
    /// any credential bound to the normalized origin in `secrets` without exposing it to callers.
    pub fn new(
        origin: &str,
        secrets: &Secrets,
        deadline: Option<Instant>,
    ) -> Result<Self, PluginError> {
        Self::with_backend(origin, secrets, deadline, Box::new(UreqBackend::new()))
    }

    fn with_backend(
        origin: &str,
        secrets: &Secrets,
        deadline: Option<Instant>,
        backend: Box<dyn RawHttpBackend>,
    ) -> Result<Self, PluginError> {
        let normalized = normalize_origin(origin);
        let (origin_key, base_path) = OriginKey::parse(&normalized).ok_or_else(|| {
            PluginError::Config(format!(
                "provider origin must be a valid https:// origin with no credentials, query or fragment: {}",
                secrets.redact(origin)
            ))
        })?;
        let canonical_origin = format!("{}{}", origin_key.authority_prefix(), base_path);
        let credential = secrets
            .credential_for_origin(&normalized)
            .or_else(|| secrets.credential_for_origin(&canonical_origin))
            .map(str::to_string);
        Ok(KernelHttpTransport {
            origin: canonical_origin,
            origin_key,
            base_path,
            credential,
            secrets: secrets.clone(),
            deadline,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            backend,
        })
    }

    /// Overrides the maximum response body size in bytes (defaults to
    /// [`DEFAULT_MAX_RESPONSE_BYTES`]).
    pub fn with_max_response_bytes(mut self, max_bytes: u64) -> Self {
        self.max_response_bytes = max_bytes;
        self
    }

    fn redact_error(&self, err: PluginError) -> PluginError {
        let clean = self.secrets.redact(err.message()).into_owned();
        match err {
            PluginError::Transient(_) => PluginError::Transient(clean),
            PluginError::Quota(_) => PluginError::Quota(clean),
            PluginError::Auth(_) => PluginError::Auth(clean),
            PluginError::Request(_) => PluginError::Request(clean),
            PluginError::BadResult(_) => PluginError::BadResult(clean),
            PluginError::Config(_) => PluginError::Config(clean),
            _ => PluginError::Request(clean),
        }
    }

    /// Resolves a plugin-supplied relative path under the bound origin.
    fn resolve_path(&self, raw_path: &str) -> Result<String, PluginError> {
        if raw_path.is_empty()
            || raw_path
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
            || raw_path.contains('\\')
            || raw_path.contains('#')
            || raw_path.contains("://")
            || raw_path.starts_with("//")
        {
            return Err(PluginError::Request(
                "HTTP request path must be a relative path under the bound https:// origin".into(),
            ));
        }
        let normalized = if raw_path.starts_with('/') {
            raw_path.to_string()
        } else {
            // Reject scheme-like relative strings such as `http:evil.example/x`.
            let first = raw_path.split('/').next().unwrap_or("");
            if first.contains(':') || first.contains('@') {
                return Err(PluginError::Request(
                    "HTTP request path must be a relative path under the bound https:// origin"
                        .into(),
                ));
            }
            format!("/{raw_path}")
        };
        if has_traversal_segment(&normalized) {
            return Err(PluginError::Request(
                "HTTP request path must not contain `..` path traversal segments".into(),
            ));
        }
        let full = format!("{}{}", self.origin, normalized);
        let path_without_query = full.split_once('?').map_or(full.as_str(), |(p, _)| p);
        let Some((key, _)) = OriginKey::parse(path_without_query) else {
            return Err(PluginError::Request(
                "resolved HTTP request URL is not a valid https:// URL".into(),
            ));
        };
        if key != self.origin_key {
            return Err(PluginError::Request(
                "refused HTTP request escaping the bound origin".into(),
            ));
        }
        Ok(full)
    }

    /// Resolves a redirect `Location` strictly within the bound `https://` origin and base path.
    /// Rejects plain `http://`, userinfo, scheme-relative (`//`), relative escapes, and any
    /// cross-origin URL.
    fn resolve_redirect(&self, location: &str) -> Option<String> {
        let target = location.trim();
        if target.is_empty()
            || target.chars().any(|c| c.is_control() || c.is_whitespace())
            || target.contains('\\')
            || target.contains('#')
            || target.starts_with("//")
        {
            return None;
        }
        let candidate = if target.starts_with('/') {
            if has_traversal_segment(target) {
                return None;
            }
            format!("{}{}", self.origin_key.authority_prefix(), target)
        } else if target.starts_with("https://") {
            let without_query = target.split_once('?').map_or(target, |(p, _)| p);
            if has_traversal_segment(without_query) {
                return None;
            }
            target.to_string()
        } else {
            // Refuse `http://`, other schemes, and relative redirect escapes.
            return None;
        };

        let without_query = candidate
            .split_once('?')
            .map_or(candidate.as_str(), |(p, _)| p);
        let (key, resolved_path) = OriginKey::parse(without_query)?;
        if key != self.origin_key {
            return None;
        }
        if !self.base_path.is_empty()
            && resolved_path != self.base_path
            && !resolved_path.starts_with(&format!("{}/", self.base_path))
        {
            return None;
        }
        Some(candidate)
    }

    fn effective_timeout(&self, requested: Option<Duration>) -> Result<Duration, PluginError> {
        let deadline_remaining = self
            .deadline
            .map(|d| d.saturating_duration_since(Instant::now()));
        if let Some(rem) = deadline_remaining
            && rem.is_zero()
        {
            return Err(PluginError::Transient(
                "run-time budget exceeded before sending HTTP request".into(),
            ));
        }
        if let Some(req) = requested
            && req.is_zero()
        {
            return Err(PluginError::Transient(
                "request timeout budget is exhausted".into(),
            ));
        }
        let timeout = match (requested, deadline_remaining) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => DEFAULT_REQUEST_TIMEOUT,
        };
        Ok(timeout)
    }

    fn build_headers(&self, request: &HttpRequest) -> Result<Vec<(String, String)>, PluginError> {
        let mut headers = Vec::with_capacity(request.headers.len() + 2);
        let mut has_user_agent = false;
        for (name, value) in &request.headers {
            if name.is_empty()
                || name
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace() || c == ':')
                || value.chars().any(|c| c == '\r' || c == '\n' || c == '\0')
            {
                return Err(PluginError::Request(
                    "HTTP request contains an invalid header name or value".into(),
                ));
            }
            if is_kernel_managed_header(name) {
                continue;
            }
            if name.eq_ignore_ascii_case("user-agent") {
                has_user_agent = true;
            }
            headers.push((name.clone(), value.clone()));
        }
        if !has_user_agent {
            headers.push(("User-Agent".to_string(), USER_AGENT.to_string()));
        }
        if let Some(token) = self.credential.as_deref().filter(|t| !t.is_empty()) {
            match request.auth {
                HttpAuth::Bearer => {
                    headers.push(("Authorization".to_string(), format!("Bearer {token}")));
                }
                HttpAuth::XApiKey => {
                    headers.push(("x-api-key".to_string(), token.to_string()));
                }
                HttpAuth::None => {}
                _ => {}
            }
        }
        Ok(headers)
    }

    fn response_contains_secret(&self, response: &HttpResponse) -> bool {
        if self.secrets.found_in(&response.body) {
            return true;
        }
        response.headers.iter().any(|(name, value)| {
            self.secrets.found_in(name.as_bytes()) || self.secrets.found_in(value.as_bytes())
        })
    }

    fn send_sync(&self, request: HttpRequest) -> Result<HttpResponse, PluginError> {
        let mut url = self.resolve_path(&request.path)?;
        let headers = self.build_headers(&request)?;

        for hop in 0..=MAX_SAME_ORIGIN_REDIRECTS {
            let timeout = self.effective_timeout(request.timeout)?;
            let raw = RawRequest {
                method: request.method,
                url: url.clone(),
                headers: headers.clone(),
                body: request.body.clone(),
                timeout,
                max_response_bytes: self.max_response_bytes,
            };
            let response = self
                .backend
                .execute(&raw)
                .map_err(|e| self.redact_error(e))?;
            if response.body.len() as u64 > self.max_response_bytes {
                return Err(PluginError::BadResult(format!(
                    "HTTP response body exceeded the {}-byte limit",
                    self.max_response_bytes
                )));
            }
            if self.response_contains_secret(&response) {
                return Err(PluginError::Request(
                    "HTTP response rejected because it echoed a held credential".into(),
                ));
            }
            if matches!(response.status, 301..=303 | 307 | 308) {
                if hop == MAX_SAME_ORIGIN_REDIRECTS {
                    return Err(PluginError::Request(
                        "HTTP request exceeded redirect limit".into(),
                    ));
                }
                let Some(location) = response.header("location") else {
                    return Err(PluginError::Request(
                        "HTTP redirect lacked a Location header".into(),
                    ));
                };
                let Some(next) = self.resolve_redirect(location) else {
                    return Err(PluginError::Request(
                        "refused cross-origin or escaping HTTP redirect".into(),
                    ));
                };
                if request.method == HttpMethod::Post && matches!(response.status, 301..=303) {
                    return Err(PluginError::Request(format!(
                        "refused HTTP {} redirect for POST request",
                        response.status
                    )));
                }
                url = next;
                continue;
            }
            return Ok(response);
        }
        Err(PluginError::Request(
            "HTTP request exceeded redirect limit".into(),
        ))
    }
}

impl HttpTransport for KernelHttpTransport {
    fn origin(&self) -> &str {
        &self.origin
    }

    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, PluginError>> {
        Box::pin(async move { self.send_sync(request) })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::secrets::REDACTED;

    fn block_now<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("KernelHttpTransport future unexpectedly yielded Pending"),
        }
    }

    struct MockBackend {
        responses: Mutex<VecDeque<Result<HttpResponse, PluginError>>>,
        recorded: Arc<Mutex<Vec<RawRequest>>>,
    }

    impl MockBackend {
        fn new(
            responses: Vec<Result<HttpResponse, PluginError>>,
        ) -> (Self, Arc<Mutex<Vec<RawRequest>>>) {
            let recorded = Arc::new(Mutex::new(Vec::new()));
            (
                MockBackend {
                    responses: Mutex::new(VecDeque::from(responses)),
                    recorded: Arc::clone(&recorded),
                },
                recorded,
            )
        }
    }

    impl RawHttpBackend for MockBackend {
        fn execute(&self, request: &RawRequest) -> Result<HttpResponse, PluginError> {
            self.recorded.lock().unwrap().push(request.clone());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(PluginError::Transient("unexpected extra request".into())))
        }
    }

    #[test]
    fn rejects_non_https_userinfo_query_fragment_and_traversal_origins() {
        let secrets = Secrets::default();
        for bad in [
            "http://api.openai.com",
            "ftp://api.openai.com",
            "https://user:pass@api.openai.com",
            "https://user@api.openai.com",
            "https://api.openai.com?foo=bar",
            "https://api.openai.com#frag",
            "https://api.openai.com/v1/../etc",
            "https://api.openai.com:0",
            "https://",
            "",
        ] {
            let err = KernelHttpTransport::new(bad, &secrets, None).unwrap_err();
            assert!(
                matches!(err, PluginError::Config(_)),
                "origin `{bad}` expected Config error, got {err:?}"
            );
        }
    }

    #[test]
    fn injects_origin_bound_auth_headers_and_strips_plugin_auth_headers() {
        let secret = "sk-test-secret-never-leak-61";
        let secrets =
            Secrets::default().with_origin_credential("https://api.example.test/v1/", secret);

        // Bearer scheme
        let (backend, recorded) = MockBackend::new(vec![Ok(HttpResponse::new(
            200,
            vec![("retry-after".into(), "5".into())],
            b"{}".to_vec(),
        ))]);
        let transport = KernelHttpTransport::with_backend(
            "https://api.example.test/v1/",
            &secrets,
            None,
            Box::new(backend),
        )
        .unwrap();
        assert_eq!(transport.origin(), "https://api.example.test/v1");
        assert!(!format!("{transport:?}").contains(secret));

        let req = HttpRequest::new(HttpMethod::Post, "/chat/completions")
            .with_auth(HttpAuth::Bearer)
            .with_headers(vec![
                ("Authorization".into(), "Bearer spoofed".into()),
                ("x-api-key".into(), "spoofed".into()),
                ("Host".into(), "evil.example".into()),
                ("Content-Type".into(), "application/json".into()),
            ])
            .with_body(b"{}".to_vec());
        let resp = block_now(transport.send(req)).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("Retry-After"), Some("5"));

        let sent = recorded.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].url, "https://api.example.test/v1/chat/completions");
        assert!(
            sent[0]
                .headers
                .iter()
                .any(|(k, v)| k == "Authorization" && v == &format!("Bearer {secret}")),
            "{:?}",
            sent[0].headers
        );
        assert!(
            !sent[0]
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v.contains("spoofed"))
        );
        assert!(
            !sent[0]
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-api-key") || k.eq_ignore_ascii_case("host"))
        );

        // XApiKey scheme
        let (backend, recorded) =
            MockBackend::new(vec![Ok(HttpResponse::new(200, vec![], vec![]))]);
        let transport = KernelHttpTransport::with_backend(
            "https://api.example.test/v1",
            &secrets,
            None,
            Box::new(backend),
        )
        .unwrap();
        let req = HttpRequest::new(HttpMethod::Post, "/messages").with_auth(HttpAuth::XApiKey);
        block_now(transport.send(req)).unwrap();
        let sent = recorded.lock().unwrap();
        assert!(
            sent[0]
                .headers
                .iter()
                .any(|(k, v)| k == "x-api-key" && v == secret),
            "{:?}",
            sent[0].headers
        );
        assert!(
            !sent[0]
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        );

        // None scheme sends no credential even when bound
        let (backend, recorded) =
            MockBackend::new(vec![Ok(HttpResponse::new(200, vec![], vec![]))]);
        let transport = KernelHttpTransport::with_backend(
            "https://api.example.test/v1",
            &secrets,
            None,
            Box::new(backend),
        )
        .unwrap();
        let req = HttpRequest::new(HttpMethod::Get, "/models").with_auth(HttpAuth::None);
        block_now(transport.send(req)).unwrap();
        let sent = recorded.lock().unwrap();
        assert!(!sent[0].headers.iter().any(|(k, _)| {
            k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("x-api-key")
        }));
    }

    #[test]
    fn refuses_cross_origin_scheme_downgrade_userinfo_and_relative_escape_redirects() {
        let secret = "sk-redirect-secret-61";
        let secrets =
            Secrets::default().with_origin_credential("https://opencode.ai/inference", secret);

        for bad_location in [
            "https://evil.example/steal",
            "http://opencode.ai/inference/openai/v1/chat/completions",
            "//evil.example/inference/openai/v1/chat/completions",
            "https://user:pass@opencode.ai/inference/openai/v1/chat/completions",
            "https://opencode.ai:8443/inference/openai/v1/chat/completions",
            "https://opencode.ai/other-base/v1/chat/completions",
            "/other-base/v1/chat/completions",
            "../escape",
            "relative/path",
            "https://opencode.ai/inference/../other",
        ] {
            let (backend, recorded) = MockBackend::new(vec![Ok(HttpResponse::new(
                307,
                vec![("location".into(), bad_location.into())],
                vec![],
            ))]);
            let transport = KernelHttpTransport::with_backend(
                "https://opencode.ai/inference",
                &secrets,
                None,
                Box::new(backend),
            )
            .unwrap();
            let err = block_now(transport.send(HttpRequest::new(
                HttpMethod::Post,
                "/openai/v1/chat/completions",
            )))
            .unwrap_err();
            assert!(
                matches!(err, PluginError::Request(_)),
                "location `{bad_location}` got {err:?}"
            );
            // Must never send a second request after refusing the redirect.
            assert_eq!(
                recorded.lock().unwrap().len(),
                1,
                "redirect `{bad_location}` sent a second request"
            );
        }
    }

    #[test]
    fn allows_strict_same_origin_307_and_rejects_path_escape_requests() {
        let secrets =
            Secrets::default().with_origin_credential("https://opencode.ai/inference", "tok-61");

        // Strict same-origin 307 under /inference succeeds.
        let (backend, recorded) = MockBackend::new(vec![
            Ok(HttpResponse::new(
                307,
                vec![(
                    "location".into(),
                    "https://opencode.ai/inference/openai/v1/chat/completions".into(),
                )],
                vec![],
            )),
            Ok(HttpResponse::new(200, vec![], b"{\"ok\":true}".to_vec())),
        ]);
        let transport = KernelHttpTransport::with_backend(
            "https://opencode.ai/inference",
            &secrets,
            None,
            Box::new(backend),
        )
        .unwrap();
        let resp =
            block_now(transport.send(HttpRequest::new(HttpMethod::Post, "/v1/chat/completions")))
                .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(recorded.lock().unwrap().len(), 2);

        // Request path escapes are refused before touching the backend.
        for bad_path in [
            "",
            "https://evil.example/v1/messages",
            "http://opencode.ai/v1/messages",
            "//evil.example/v1/messages",
            "/../outside",
            "/v1/%2e%2e/outside",
            "http:evil.example",
        ] {
            let (backend, recorded) = MockBackend::new(vec![]);
            let transport = KernelHttpTransport::with_backend(
                "https://opencode.ai/inference",
                &secrets,
                None,
                Box::new(backend),
            )
            .unwrap();
            let err = block_now(transport.send(HttpRequest::new(HttpMethod::Post, bad_path)))
                .unwrap_err();
            assert!(
                matches!(err, PluginError::Request(_)),
                "{bad_path}: {err:?}"
            );
            assert_eq!(recorded.lock().unwrap().len(), 0);
        }
    }

    #[test]
    fn caps_timeout_by_remaining_budget_and_enforces_body_size_limit_and_redaction() {
        let secret = "sk-very-secret-token-61";
        let secrets = Secrets::default().with_origin_credential("https://api.example.test", secret);

        // 1. Timeout capped by deadline when deadline is tighter than request.timeout.
        let deadline = Instant::now() + Duration::from_secs(5);
        let (backend, recorded) =
            MockBackend::new(vec![Ok(HttpResponse::new(200, vec![], vec![]))]);
        let transport = KernelHttpTransport::with_backend(
            "https://api.example.test",
            &secrets,
            Some(deadline),
            Box::new(backend),
        )
        .unwrap();
        block_now(
            transport.send(
                HttpRequest::new(HttpMethod::Post, "/v1/messages")
                    .with_timeout(Duration::from_secs(60)),
            ),
        )
        .unwrap();
        let effective = recorded.lock().unwrap()[0].timeout;
        assert!(effective <= Duration::from_secs(5), "{effective:?}");

        // 2. Expired deadline fails immediately without touching the backend.
        let expired = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        let (backend, recorded) = MockBackend::new(vec![]);
        let transport = KernelHttpTransport::with_backend(
            "https://api.example.test",
            &secrets,
            Some(expired),
            Box::new(backend),
        )
        .unwrap();
        let err = block_now(transport.send(HttpRequest::new(HttpMethod::Post, "/v1/messages")))
            .unwrap_err();
        assert!(matches!(err, PluginError::Transient(_)), "{err:?}");
        assert_eq!(recorded.lock().unwrap().len(), 0);

        // 3. Body size cap rejects oversized bodies.
        let (backend, _) =
            MockBackend::new(vec![Ok(HttpResponse::new(200, vec![], vec![b'a'; 128]))]);
        let transport = KernelHttpTransport::with_backend(
            "https://api.example.test",
            &secrets,
            None,
            Box::new(backend),
        )
        .unwrap()
        .with_max_response_bytes(64);
        let err = block_now(transport.send(HttpRequest::new(HttpMethod::Post, "/v1/messages")))
            .unwrap_err();
        assert!(matches!(err, PluginError::BadResult(_)), "{err:?}");

        // 4. Transport errors redact secret values.
        let (backend, _) = MockBackend::new(vec![Err(PluginError::Transient(format!(
            "connection reset while sending {secret}"
        )))]);
        let transport = KernelHttpTransport::with_backend(
            "https://api.example.test",
            &secrets,
            None,
            Box::new(backend),
        )
        .unwrap();
        let err = block_now(transport.send(HttpRequest::new(HttpMethod::Post, "/v1/messages")))
            .unwrap_err();
        assert!(!err.message().contains(secret), "{err}");
        assert!(err.message().contains(REDACTED), "{err}");
    }

    #[test]
    fn rejects_credential_echoes_in_headers_body_and_across_1024_byte_boundary() {
        let secret = "offline-canary-61-secret-token";
        let origin = "https://api.example.test/v1";
        let secrets = Secrets::default().with_origin_credential(origin, secret);

        let boundary_body = format!("{}{secret} trailing", "x".repeat(1015)).into_bytes();
        let cases = [
            (
                "200 body echo",
                HttpResponse::new(
                    200,
                    vec![],
                    format!("{{\"echo\":\"{secret}\"}}").into_bytes(),
                ),
            ),
            (
                "200 header value echo",
                HttpResponse::new(
                    200,
                    vec![("x-request-id".into(), secret.into())],
                    b"{}".to_vec(),
                ),
            ),
            (
                "200 header name echo",
                HttpResponse::new(200, vec![(secret.into(), "ok".into())], b"{}".to_vec()),
            ),
            (
                "401 header and body echo",
                HttpResponse::new(
                    401,
                    vec![("request-id".into(), secret.into())],
                    secret.as_bytes().to_vec(),
                ),
            ),
            (
                "401 body spanning 1024-byte limit",
                HttpResponse::new(401, vec![], boundary_body.clone()),
            ),
            (
                "200 body spanning 1024-byte limit",
                HttpResponse::new(200, vec![], boundary_body),
            ),
        ];

        for (label, resp) in cases {
            let (backend, _) = MockBackend::new(vec![Ok(resp)]);
            let transport =
                KernelHttpTransport::with_backend(origin, &secrets, None, Box::new(backend))
                    .unwrap();
            let err = block_now(transport.send(
                HttpRequest::new(HttpMethod::Post, "/messages").with_auth(HttpAuth::XApiKey),
            ))
            .unwrap_err();
            assert!(
                matches!(err, PluginError::Request(_)),
                "{label}: expected Request error, got {err:?}"
            );
            assert!(
                !err.message().contains(secret) && !err.message().contains(&secret[..12]),
                "{label}: error leaked credential: {err}"
            );
        }
    }
}
