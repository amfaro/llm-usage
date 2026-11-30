//! `CLIProxyAPI` v8 management transport.
use std::{collections::HashMap, env, time::Duration};

use chrono::Utc;
use clap::{Args, builder::NonEmptyStringValueParser};
use reqwest::{StatusCode, Url, blocking::Client, header::HeaderValue, redirect::Policy};
use serde_json::{Value, json};

use super::{
    CLAUDE_CODE_RATE_LIMIT_COOLDOWN, CLAUDE_CODE_REFRESH_INTERVAL, CLAUDE_CODE_USAGE_URL,
    CODEX_USAGE_URL, ClaudeCodeCache, ClaudeCodeCooldown, GEMINI_QUOTA_URLS, Provider,
    ProviderUsage, cached_claude_code_usage, claude_code_retry_after, claude_code_windows,
    codex_windows, gemini_windows, provider_status,
};

const SOURCE: &str = "cliproxy";
const URL_ENV: &str = "LLM_USAGE_CLIPROXY_URL";
const KEY_ENV: &str = "LLM_USAGE_CLIPROXY_MANAGEMENT_KEY";
const CODEX_INDEX_ENV: &str = "LLM_USAGE_CLIPROXY_CODEX_AUTH_INDEX";
const CLAUDE_INDEX_ENV: &str = "LLM_USAGE_CLIPROXY_CLAUDE_AUTH_INDEX";
const GEMINI_INDEX_ENV: &str = "LLM_USAGE_CLIPROXY_GEMINI_AUTH_INDEX";
const ACCOUNT_ENV: &str = "LLM_USAGE_CLIPROXY_CODEX_ACCOUNT_ID";
const INVALID_RESPONSE: &str = "CLIProxyAPI management response was invalid";
// Cloud Code rejects newer models for older clients; keep aligned with
// CLIProxyAPI's Antigravity hub user agent.
const ANTIGRAVITY_USER_AGENT: &str = "antigravity/hub/2.23.0 darwin/arm64";

/// Command-line server and credential selection. Each option takes precedence
/// over its environment variable; a selected index must match a listed credential,
/// with no fallback to another account. The management key is never accepted as an
/// argument, only the name of the variable holding it.
#[derive(Args, Clone, Default)]
pub(super) struct Options {
    /// `CLIProxyAPI` server URL; overrides `LLM_USAGE_CLIPROXY_URL`.
    #[arg(long = "cliproxy-url", value_name = "URL", requires = "key_env", value_parser = NonEmptyStringValueParser::new())]
    url: Option<String>,
    /// Name of the environment variable holding the management key for `--cliproxy-url`.
    #[arg(long = "cliproxy-key-env", value_name = "NAME", requires = "url", value_parser = NonEmptyStringValueParser::new())]
    key_env: Option<String>,
    /// `CLIProxyAPI` `auth_index` of the Codex credential to use.
    #[arg(long = "codex-auth-index", value_name = "INDEX", value_parser = NonEmptyStringValueParser::new())]
    codex: Option<String>,
    /// `CLIProxyAPI` `auth_index` of the Claude credential to use.
    #[arg(long = "claude-auth-index", value_name = "INDEX", value_parser = NonEmptyStringValueParser::new())]
    claude: Option<String>,
    /// `CLIProxyAPI` `auth_index` of the Gemini (Antigravity) credential to use.
    #[arg(long = "gemini-auth-index", value_name = "INDEX", value_parser = NonEmptyStringValueParser::new())]
    gemini: Option<String>,
}

impl Options {
    pub(super) fn any(&self) -> bool {
        self.url.is_some()
            || self.key_env.is_some()
            || self.codex.is_some()
            || self.claude.is_some()
            || self.gemini.is_some()
    }
}

pub(super) struct Session {
    client: Client,
    base: Url,
    authorization: HeaderValue,
    codex_index: Option<String>,
    claude_index: Option<String>,
    gemini_index: Option<String>,
    codex_account: Option<String>,
    // Isolated per session/server and remote credential identity, never written to disk.
    claude_cache: HashMap<String, ClaudeCodeCache>,
    last_claude_key: Option<String>,
    discovery_failure: Option<(u64, Failure)>,
}

#[derive(Clone)]
struct Failure {
    message: &'static str,
    authentication: bool,
    delay: u64,
    cooldown: ClaudeCodeCooldown,
}

impl Failure {
    fn transient(message: &'static str) -> Self {
        Self {
            message,
            authentication: false,
            delay: CLAUDE_CODE_REFRESH_INTERVAL,
            cooldown: ClaudeCodeCooldown::Transient,
        }
    }

    fn authentication(message: &'static str) -> Self {
        Self {
            authentication: true,
            ..Self::transient(message)
        }
    }

    fn rate_limited(headers: &Value) -> Self {
        let value = headers
            .as_object()
            .and_then(|headers| {
                headers
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("retry-after"))
                    .and_then(|(_, value)| value.as_str().or_else(|| value.get(0)?.as_str()))
            })
            .and_then(|value| HeaderValue::from_str(value).ok());
        Self::rate_limited_header(value.as_ref())
    }

    fn rate_limited_header(value: Option<&HeaderValue>) -> Self {
        Self {
            message: "CLIProxyAPI quota request was rate limited (HTTP 429)",
            authentication: false,
            delay: claude_code_retry_after(value, Utc::now())
                .unwrap_or(CLAUDE_CODE_RATE_LIMIT_COOLDOWN)
                .max(60),
            cooldown: ClaudeCodeCooldown::RateLimited,
        }
    }
}

pub(super) fn unavailable(provider: Provider, message: &str, fetched_at: u64) -> ProviderUsage {
    let mut usage = super::unavailable(provider, message, fetched_at);
    usage.source = Some(SOURCE);
    usage
}

fn setting_with(name: &str, lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    let work_name = format!("WORK_{name}");
    [name, &work_name].into_iter().find_map(|name| {
        lookup(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

impl Session {
    pub(super) fn from_env(options: Options) -> Result<Self, &'static str> {
        Self::from_settings(options, |name| env::var(name).ok())
    }

    fn from_settings(
        options: Options,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, &'static str> {
        let setting = |name: &str| setting_with(name, &lookup);
        // An explicit server never borrows the default key, which may belong to
        // another server.
        let (url, key) = if let (Some(url), Some(key_env)) = (options.url, options.key_env) {
            let key = lookup(&key_env)
                .map(|key| key.trim().to_owned())
                .filter(|key| !key.is_empty())
                .ok_or("The variable named by --cliproxy-key-env is unset or empty")?;
            (url, key)
        } else {
            (
                setting(URL_ENV).ok_or("Set LLM_USAGE_CLIPROXY_URL for CLIProxyAPI mode")?,
                setting(KEY_ENV)
                    .ok_or("Set LLM_USAGE_CLIPROXY_MANAGEMENT_KEY for CLIProxyAPI mode")?,
            )
        };
        Self::new(
            &url,
            &key,
            options.codex.or_else(|| setting(CODEX_INDEX_ENV)),
            options.claude.or_else(|| setting(CLAUDE_INDEX_ENV)),
            options.gemini.or_else(|| setting(GEMINI_INDEX_ENV)),
            setting(ACCOUNT_ENV),
        )
    }

    fn new(
        url: &str,
        key: &str,
        codex_index: Option<String>,
        claude_index: Option<String>,
        gemini_index: Option<String>,
        codex_account: Option<String>,
    ) -> Result<Self, &'static str> {
        let mut base = Url::parse(url).map_err(|_| "CLIProxyAPI URL was invalid")?;
        if !matches!(base.scheme(), "http" | "https")
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
            || !matches!(base.path().trim_end_matches('/'), "" | "/v8/management")
        {
            return Err(
                "CLIProxyAPI URL must be an HTTP(S) server base or /v8/management URL, without credentials, query or fragment",
            );
        }
        base.set_path("/v8/management/");
        if key.trim().is_empty() {
            return Err("CLIProxyAPI management key was empty");
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| "CLIProxyAPI management key was invalid")?;
        authorization.set_sensitive(true);
        let client = Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(Policy::none())
            .user_agent(concat!("llm-usage/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| "CLIProxyAPI HTTP client could not be created")?;
        Ok(Self {
            client,
            base,
            authorization,
            codex_index,
            claude_index,
            gemini_index,
            codex_account,
            claude_cache: HashMap::new(),
            last_claude_key: None,
            discovery_failure: None,
        })
    }

    pub(super) fn fetch(&mut self, providers: &[Provider], fetched_at: u64) -> Vec<ProviderUsage> {
        let files = if providers.is_empty() {
            Ok(Vec::new())
        } else if let Some((retry_at, failure)) = &self.discovery_failure
            && *retry_at > fetched_at
        {
            Err(failure.clone())
        } else {
            let result = self.credentials();
            self.discovery_failure = result
                .as_ref()
                .err()
                .map(|failure| (fetched_at.saturating_add(failure.delay), failure.clone()));
            result
        };
        if let Err(failure) = &files
            && failure.authentication
        {
            self.claude_cache.clear();
            self.last_claude_key = None;
        }
        providers
            .iter()
            .map(|&provider| {
                let files = match &files {
                    Ok(files) => files,
                    Err(failure) => {
                        if matches!(provider, Provider::ClaudeCode)
                            && let Some(key) = self.last_claude_key.clone()
                        {
                            return self.failed_claude_refresh(&key, failure, fetched_at);
                        }
                        return unavailable(provider, failure.message, fetched_at);
                    }
                };
                let selector = match provider {
                    Provider::Codex => self.codex_index.as_deref(),
                    Provider::ClaudeCode => self.claude_index.as_deref(),
                    Provider::Gemini => self.gemini_index.as_deref(),
                };
                let (file, index) = match select_credential(files, provider, selector) {
                    Ok(credential) => credential,
                    Err(message) => {
                        if matches!(provider, Provider::ClaudeCode) {
                            self.last_claude_key = None;
                        }
                        return unavailable(provider, message, fetched_at);
                    }
                };
                self.fetch_provider(provider, file, &index, fetched_at)
            })
            .collect()
    }

    fn credentials(&self) -> Result<Vec<Value>, Failure> {
        let response = self
            .client
            .get(self.base.join("credentials").expect("fixed API path"))
            .header("Authorization", self.authorization.clone())
            .send()
            .map_err(|_| Failure::transient("CLIProxyAPI credential discovery failed"))?;
        check_management_response(&response)?;
        let data: Value = response
            .json()
            .map_err(|_| Failure::transient(INVALID_RESPONSE))?;
        data.get("files")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| Failure::transient(INVALID_RESPONSE))
    }

    fn request_usage(
        &self,
        provider: Provider,
        file: &Value,
        index: &str,
    ) -> Result<Value, Failure> {
        if matches!(provider, Provider::Gemini) {
            return self.request_gemini_usage(file, index);
        }
        let mut header = json!({"Authorization": "Bearer $TOKEN$", "Accept": "application/json"});
        let url = match provider {
            Provider::Codex => {
                if let Some(account) = self.codex_account.clone().or_else(|| account_id(file)) {
                    header["ChatGPT-Account-Id"] = json!(account);
                }
                CODEX_USAGE_URL
            }
            Provider::ClaudeCode => {
                header["anthropic-beta"] = json!("oauth-2025-04-20");
                CLAUDE_CODE_USAGE_URL
            }
            Provider::Gemini => unreachable!("Gemini uses request_gemini_usage"),
        };
        let response = self
            .client
            .post(self.base.join("requests/api-call").expect("fixed API path"))
            .header("Authorization", self.authorization.clone())
            .json(&json!({"authIndex": index, "method": "GET", "url": url, "header": header}))
            .send()
            .map_err(|_| Failure::transient("CLIProxyAPI quota request failed"))?;
        check_management_response(&response)?;
        let envelope: Value = response
            .json()
            .map_err(|_| Failure::transient(INVALID_RESPONSE))?;
        parse_envelope(&envelope)
    }

    // Antigravity quota is a POST per project. Hosts are tried in order until one
    // reports Gemini buckets; the proxy substitutes and refreshes the OAuth token.
    fn request_gemini_usage(&self, file: &Value, index: &str) -> Result<Value, Failure> {
        let project = project_id(file).ok_or_else(|| {
            Failure::transient("CLIProxyAPI Antigravity credential metadata lacks a project_id")
        })?;
        let header = json!({
            "Authorization": "Bearer $TOKEN$",
            "Content-Type": "application/json",
            "User-Agent": ANTIGRAVITY_USER_AGENT,
        });
        let data = json!({"project": project}).to_string();
        let mut last = Failure::transient("CLIProxyAPI Gemini quota request failed");
        for url in GEMINI_QUOTA_URLS {
            let response = self
                .client
                .post(self.base.join("requests/api-call").expect("fixed API path"))
                .header("Authorization", self.authorization.clone())
                .json(&json!({"authIndex": index, "method": "POST", "url": url,
                    "header": header, "data": data}))
                .send()
                .map_err(|_| Failure::transient("CLIProxyAPI quota request failed"))?;
            // Management-level failures apply to every host; stop immediately.
            check_management_response(&response)?;
            let envelope: Value = response
                .json()
                .map_err(|_| Failure::transient(INVALID_RESPONSE))?;
            match parse_envelope(&envelope) {
                Ok(data) if !gemini_windows(&data).is_empty() => return Ok(data),
                Ok(_) => {
                    last =
                        Failure::transient("CLIProxyAPI Antigravity quota has no Gemini buckets");
                }
                Err(failure) => last = failure,
            }
        }
        Err(last)
    }

    fn fetch_provider(
        &mut self,
        provider: Provider,
        file: &Value,
        index: &str,
        fetched_at: u64,
    ) -> ProviderUsage {
        let cache_key = credential_identity(file, index);
        if matches!(provider, Provider::ClaudeCode) {
            self.last_claude_key = Some(cache_key.clone());
        }
        if matches!(provider, Provider::ClaudeCode)
            && let Some(cache) = self.claude_cache.get(&cache_key)
            && cache.refresh_after > fetched_at
        {
            let remaining = cache.refresh_after - fetched_at;
            let reason = if cache.cooldown.is_some() {
                "CLIProxyAPI Claude quota refresh is in cooldown"
            } else {
                "CLIProxyAPI Claude quota refresh is throttled"
            };
            let message = format!("{reason}; retry in {}", super::short_duration(remaining));
            return remote_cached_usage(cache, fetched_at, &message)
                .unwrap_or_else(|| unavailable(provider, &message, fetched_at));
        }
        let result = self
            .request_usage(provider, file, index)
            .and_then(|data| usage_from_data(provider, &data, fetched_at));
        match result {
            Ok(usage) => {
                if matches!(provider, Provider::ClaudeCode) {
                    self.claude_cache.insert(
                        cache_key.clone(),
                        ClaudeCodeCache::from_usage(
                            &usage,
                            fetched_at.saturating_add(CLAUDE_CODE_REFRESH_INTERVAL),
                        ),
                    );
                }
                usage
            }
            Err(failure) => {
                if matches!(provider, Provider::ClaudeCode) {
                    return self.failed_claude_refresh(&cache_key, &failure, fetched_at);
                }
                unavailable(provider, failure.message, fetched_at)
            }
        }
    }

    fn failed_claude_refresh(
        &mut self,
        key: &str,
        failure: &Failure,
        fetched_at: u64,
    ) -> ProviderUsage {
        if failure.authentication {
            self.claude_cache.remove(key);
            return unavailable(Provider::ClaudeCode, failure.message, fetched_at);
        }
        let cache = self
            .claude_cache
            .entry(key.to_owned())
            .or_insert_with(ClaudeCodeCache::empty);
        cache.refresh_after = fetched_at.saturating_add(failure.delay);
        cache.cooldown = Some(failure.cooldown);
        let message = format!(
            "{}; retry in {}",
            failure.message,
            super::short_duration(failure.delay)
        );
        remote_cached_usage(cache, fetched_at, &message)
            .unwrap_or_else(|| unavailable(Provider::ClaudeCode, &message, fetched_at))
    }
}

fn remote_cached_usage(
    cache: &ClaudeCodeCache,
    fetched_at: u64,
    message: &str,
) -> Option<ProviderUsage> {
    let mut usage = cached_claude_code_usage(cache, fetched_at, message)?;
    usage.source = Some(SOURCE);
    // Normal five-minute refresh throttling is not a failed refresh.
    if cache.cooldown.is_none() {
        usage.status = provider_status(&usage.windows);
        usage.error = None;
    }
    Some(usage)
}

fn check_management_response(response: &reqwest::blocking::Response) -> Result<(), Failure> {
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        let mut failure =
            Failure::rate_limited_header(response.headers().get(reqwest::header::RETRY_AFTER));
        failure.message = "CLIProxyAPI management request was rate limited (HTTP 429)";
        return Err(failure);
    }
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        Err(Failure::authentication(
            "CLIProxyAPI management key was rejected",
        ))
    } else if status.is_success() {
        Ok(())
    } else if status == StatusCode::NOT_FOUND {
        Err(Failure::transient(
            "CLIProxyAPI v8 management endpoint was not found",
        ))
    } else {
        Err(Failure::transient("CLIProxyAPI management request failed"))
    }
}

fn parse_envelope(envelope: &Value) -> Result<Value, Failure> {
    let status = envelope
        .get("status_code")
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
        .and_then(|status| StatusCode::from_u16(status).ok())
        .ok_or_else(|| Failure::transient(INVALID_RESPONSE))?;
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Err(Failure::authentication(
            "CLIProxyAPI remote provider credential was rejected",
        ));
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(Failure::rate_limited(&envelope["header"]));
    }
    if !status.is_success() {
        return Err(Failure::transient(
            "CLIProxyAPI upstream quota request failed",
        ));
    }
    let body = envelope
        .get("body")
        .ok_or_else(|| Failure::transient(INVALID_RESPONSE))?;
    let data = match body {
        Value::String(body) => {
            serde_json::from_str(body).map_err(|_| Failure::transient(INVALID_RESPONSE))?
        }
        body => body.clone(),
    };
    if !data.is_object() {
        return Err(Failure::transient(INVALID_RESPONSE));
    }
    Ok(data)
}

fn usage_from_data(
    provider: Provider,
    data: &Value,
    fetched_at: u64,
) -> Result<ProviderUsage, Failure> {
    let windows = match provider {
        Provider::Codex => codex_windows(data),
        Provider::ClaudeCode => claude_code_windows(data),
        Provider::Gemini => gemini_windows(data),
    };
    // The existing parsers may retain an unavailable 5h placeholder even for malformed data.
    if !windows.iter().any(|window| window.used_percent.is_some()) {
        return Err(Failure::transient(
            "CLIProxyAPI provider usage windows unavailable",
        ));
    }
    let plan = data
        .get("plan_type")
        .or_else(|| data.get("plan"))
        .and_then(Value::as_str)
        // Keep arbitrary server text (and any echoed credential) out of public output/cache.
        .filter(|plan| {
            matches!(
                *plan,
                "free" | "plus" | "pro" | "team" | "enterprise" | "edu" | "max" | "max5" | "max20"
            )
        })
        .map(ToOwned::to_owned);
    Ok(ProviderUsage {
        provider: provider.name(),
        status: provider_status(&windows),
        available: true,
        plan,
        source: Some(SOURCE),
        windows,
        error: None,
        fetched_at,
    })
}

fn identifier(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) => Some(value.trim().to_owned()).filter(|value| !value.is_empty()),
        Value::Number(value) if value.is_u64() => Some(value.to_string()),
        _ => None,
    }
}

fn select_credential<'a>(
    files: &'a [Value],
    provider: Provider,
    selector: Option<&str>,
) -> Result<(&'a Value, String), &'static str> {
    let candidates = files
        .iter()
        .filter(|file| {
            let disabled = match file.get("disabled") {
                Some(Value::Bool(value)) => *value,
                Some(Value::Number(value)) => value.as_f64().is_some_and(|value| value != 0.0),
                Some(Value::String(value)) => {
                    value.trim().eq_ignore_ascii_case("true") || value.trim() == "1"
                }
                _ => false,
            };
            if disabled
                || file
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|status| status.trim().eq_ignore_ascii_case("disabled"))
            {
                return false;
            }
            [file.get("type"), file.get("provider")]
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|name| match provider {
                    Provider::Codex => name.eq_ignore_ascii_case("codex"),
                    Provider::ClaudeCode => {
                        name.eq_ignore_ascii_case("claude")
                            || name.eq_ignore_ascii_case("anthropic")
                    }
                    // Gemini models are reached through the proxy's Antigravity
                    // OAuth credential; Gemini CLI and API-key types differ.
                    Provider::Gemini => name.eq_ignore_ascii_case("antigravity"),
                })
        })
        .filter_map(|file| {
            identifier(file.get("auth_index").or_else(|| file.get("authIndex")))
                .map(|index| (file, index))
        })
        .filter(|(_, index)| selector.is_none_or(|selector| selector == index))
        .collect::<Vec<_>>();
    match candidates.len() {
        0 => Err(
            "No matching enabled CLIProxyAPI credential with an auth index; check the provider and account selector",
        ),
        1 => Ok(candidates.into_iter().next().expect("one credential")),
        _ => Err(match provider {
            Provider::Codex => {
                "Multiple CLIProxyAPI Codex credentials; pass --codex-auth-index or set LLM_USAGE_CLIPROXY_CODEX_AUTH_INDEX"
            }
            Provider::ClaudeCode => {
                "Multiple CLIProxyAPI Claude credentials; pass --claude-auth-index or set LLM_USAGE_CLIPROXY_CLAUDE_AUTH_INDEX"
            }
            Provider::Gemini => {
                "Multiple CLIProxyAPI Antigravity credentials; pass --gemini-auth-index or set LLM_USAGE_CLIPROXY_GEMINI_AUTH_INDEX"
            }
        }),
    }
}

// Only explicitly non-secret identity/revision fields participate in cache isolation.
fn credential_identity(file: &Value, index: &str) -> String {
    let mut identity = vec![
        json!(index),
        file.get("name").cloned().unwrap_or_default(),
        json!(account_id(file)),
    ];
    for root in [Some(file), file.get("metadata"), file.get("attributes")]
        .into_iter()
        .flatten()
    {
        for key in [
            "id",
            "email",
            "account_id",
            "accountId",
            "account_uuid",
            "user_id",
            "userId",
            "organization_id",
            "organization_uuid",
            "modified",
            "modified_at",
            "updated_at",
            "last_refresh",
        ] {
            identity.push(json!([key, root.get(key)]));
        }
    }
    Value::Array(identity).to_string()
}

fn project_id(file: &Value) -> Option<String> {
    for root in [Some(file), file.get("metadata"), file.get("attributes")]
        .into_iter()
        .flatten()
    {
        for key in ["project_id", "projectId", "gemini_virtual_project"] {
            if let Some(id) = identifier(root.get(key)) {
                return Some(id);
            }
        }
    }
    None
}

fn account_id(file: &Value) -> Option<String> {
    for root in [Some(file), file.get("metadata"), file.get("attributes")]
        .into_iter()
        .flatten()
    {
        for key in [
            "chatgpt_account_id",
            "chatgptAccountId",
            "account_id",
            "accountId",
        ] {
            if let Some(id) = identifier(root.get(key)) {
                return Some(id);
            }
        }
        let token = match root.get("id_token") {
            Some(Value::String(value)) => serde_json::from_str(value).ok(),
            Some(value) => Some(value.clone()),
            None => None,
        };
        if let Some(token) = token {
            for key in ["chatgpt_account_id", "chatgptAccountId"] {
                if let Some(id) = identifier(token.get(key)) {
                    return Some(id);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Command, Source, UsageSource, UsageStatus, fetch_snapshot, snapshot_view};
    use clap::Parser;
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        thread,
        time::Instant,
    };

    struct Request {
        method: String,
        path: String,
        authorization: String,
        body: Value,
    }

    struct Reply {
        status: u16,
        body: String,
        headers: String,
    }

    impl Reply {
        fn json(body: Value) -> Self {
            Self {
                status: 200,
                body: body.to_string(),
                headers: String::new(),
            }
        }

        fn error(status: u16) -> Self {
            Self {
                status,
                body: "sensitive server body: TEST_SECRET".to_owned(),
                headers: String::new(),
            }
        }
    }

    struct Mock {
        url: String,
        worker: thread::JoinHandle<Vec<Request>>,
    }

    impl Mock {
        fn start(replies: Vec<Reply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();
            let worker = thread::spawn(move || {
                let mut requests = Vec::new();
                for reply in replies {
                    let deadline = Instant::now() + Duration::from_secs(3);
                    let (mut stream, _) = loop {
                        match listener.accept() {
                            Ok(connection) => break connection,
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                assert!(
                                    Instant::now() < deadline,
                                    "mock did not receive expected request"
                                );
                                thread::sleep(Duration::from_millis(2));
                            }
                            Err(error) => panic!("mock accept: {error}"),
                        }
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    requests.push(read_request(&mut stream));
                    write!(stream, "HTTP/1.1 {} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n{}",
                        reply.status, reply.body.len(), reply.headers, reply.body).unwrap();
                }
                requests
            });
            Self { url, worker }
        }

        fn session(&self) -> Session {
            Session::new(&self.url, "TEST_MANAGEMENT_KEY", None, None, None, None)
                .ok()
                .unwrap()
        }

        fn finish(self) -> Vec<Request> {
            self.worker.join().unwrap()
        }
    }

    fn read_request(stream: &mut TcpStream) -> Request {
        let mut bytes = Vec::new();
        let header_end = loop {
            let mut chunk = [0; 1024];
            let count = stream.read(&mut chunk).unwrap();
            assert!(count > 0);
            bytes.extend_from_slice(&chunk[..count]);
            if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break end + 4;
            }
        };
        let headers = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
        let header = |name: &str| {
            headers
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.trim().to_owned())
        };
        let length: usize = header("content-length").map_or(0, |value| value.parse().unwrap());
        while bytes.len() < header_end + length {
            let mut chunk = [0; 1024];
            let count = stream.read(&mut chunk).unwrap();
            assert!(count > 0);
            bytes.extend_from_slice(&chunk[..count]);
        }
        let first = headers
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>();
        Request {
            method: first[0].to_owned(),
            path: first[1].to_owned(),
            authorization: header("authorization").unwrap_or_default(),
            body: if length == 0 {
                Value::Null
            } else {
                serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap()
            },
        }
    }

    fn credentials(provider: &str, index: &str) -> Reply {
        Reply::json(
            json!({"files": [{"type": provider, "name": "work-account.json", "auth_index": index,
            "metadata": {"chatgpt_account_id": "work-account"}}]}),
        )
    }

    fn codex_data() -> Value {
        json!({"plan_type": "plus", "rate_limit": {
            "primary_window": {"used_percent": 42, "reset_at": 2000, "limit_window_seconds": 18000},
            "secondary_window": {"used_percent": 12, "reset_at": 3000, "limit_window_seconds": 604800}
        }})
    }

    fn claude_data() -> Value {
        json!({"five_hour": {"utilization": 23, "resets_at": "2026-10-10T12:00:00Z"},
            "seven_day": {"utilization": 11, "resets_at": "2026-10-17T12:00:00Z"}})
    }

    fn envelope(body: Value) -> Reply {
        Reply::json(json!({"status_code": 200, "header": {}, "body": body}))
    }

    #[test]
    fn work_prefixed_doppler_settings_are_supported_without_shell_mapping() {
        let lookup = |name: &str| match name {
            "WORK_LLM_USAGE_CLIPROXY_URL" => Some(" http://localhost:8318 ".to_owned()),
            "WORK_LLM_USAGE_CLIPROXY_MANAGEMENT_KEY" => Some("TEST_KEY".to_owned()),
            "WORK_LLM_USAGE_CLIPROXY_CODEX_AUTH_INDEX" => Some("0123456789abcdef".to_owned()),
            _ => None,
        };
        assert_eq!(
            setting_with(URL_ENV, lookup).as_deref(),
            Some("http://localhost:8318")
        );
        assert_eq!(setting_with(KEY_ENV, lookup).as_deref(), Some("TEST_KEY"));
        assert_eq!(
            setting_with(CODEX_INDEX_ENV, lookup).as_deref(),
            Some("0123456789abcdef")
        );
    }

    #[test]
    fn canonical_proxy_settings_take_precedence_unless_empty() {
        let lookup = |name: &str| match name {
            "LLM_USAGE_CLIPROXY_URL" => Some("http://canonical:8318".to_owned()),
            "LLM_USAGE_CLIPROXY_MANAGEMENT_KEY" => Some(" ".to_owned()),
            "WORK_LLM_USAGE_CLIPROXY_URL" => Some("http://work:8318".to_owned()),
            "WORK_LLM_USAGE_CLIPROXY_MANAGEMENT_KEY" => Some("TEST_KEY".to_owned()),
            _ => None,
        };
        assert_eq!(
            setting_with(URL_ENV, lookup).as_deref(),
            Some("http://canonical:8318")
        );
        assert_eq!(setting_with(KEY_ENV, lookup).as_deref(), Some("TEST_KEY"));
    }

    #[test]
    fn explicit_server_uses_only_its_named_key_variable() {
        let lookup = |name: &str| match name {
            "LLM_USAGE_CLIPROXY_URL" => Some("http://work:8318".to_owned()),
            "LLM_USAGE_CLIPROXY_MANAGEMENT_KEY" => Some("WORK_KEY".to_owned()),
            "PERSONAL_KEY" => Some(" PERSONAL_KEY ".to_owned()),
            _ => None,
        };
        let options = |key_env: &str| Options {
            url: Some("http://personal:8318".to_owned()),
            key_env: Some(key_env.to_owned()),
            ..Options::default()
        };

        let session = Session::from_settings(options("PERSONAL_KEY"), lookup)
            .ok()
            .unwrap();
        assert_eq!(session.base.host_str(), Some("personal"));
        assert_eq!(session.authorization, "Bearer PERSONAL_KEY");

        let error = Session::from_settings(options("MISSING_KEY"), lookup)
            .err()
            .unwrap();
        assert!(error.contains("--cliproxy-key-env"));

        let session = Session::from_settings(Options::default(), lookup)
            .ok()
            .unwrap();
        assert_eq!(session.base.host_str(), Some("work"));
    }

    #[test]
    fn cli_source_is_explicit_and_local_by_default() {
        let cli = Cli::try_parse_from(["llm-usage", "json"]).unwrap();
        let Some(Command::Json(args)) = cli.command else {
            panic!("expected JSON command")
        };
        assert!(matches!(args.query.source, Source::Local));
        let cli = Cli::try_parse_from([
            "llm-usage",
            "watch",
            "--source",
            "cliproxy",
            "--provider",
            "codex",
        ])
        .unwrap();
        let Some(Command::Watch(args)) = cli.command else {
            panic!("expected watch command")
        };
        assert!(matches!(args.display.query.source, Source::Cliproxy));
        assert_eq!(args.display.query.providers.len(), 1);
        assert!(
            Cli::try_parse_from(["llm-usage", "json", "--management-key", "TEST_SECRET"]).is_err()
        );
    }

    #[test]
    fn remote_codex_snapshot_uses_token_placeholder_and_existing_json_contract() {
        let mock = Mock::start(vec![
            credentials("codex", "codex-1"),
            envelope(codex_data()),
        ]);
        let mut source = UsageSource::Cliproxy(Ok(Box::new(mock.session())));
        let snapshot = fetch_snapshot(&[Provider::Codex], &mut source);
        let view = serde_json::to_value(snapshot_view(&snapshot)).unwrap();
        assert_eq!(view["schema_version"], 2);
        assert_eq!(view["providers"][0]["source"], SOURCE);
        assert_eq!(view["providers"][0]["windows"][0]["used_percent"], 42.0);
        assert_eq!(view["best_available"]["provider"], "codex");
        assert!(!view.to_string().contains("TEST_MANAGEMENT_KEY"));
        let requests = mock.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/v8/management/credentials");
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].path, "/v8/management/requests/api-call");
        assert_eq!(requests[1].authorization, "Bearer TEST_MANAGEMENT_KEY");
        assert_eq!(requests[1].body["authIndex"], "codex-1");
        assert_eq!(requests[1].body["method"], "GET");
        assert_eq!(requests[1].body["url"], CODEX_USAGE_URL);
        assert_eq!(
            requests[1].body["header"]["Authorization"],
            "Bearer $TOKEN$"
        );
        assert_eq!(
            requests[1].body["header"]["ChatGPT-Account-Id"],
            "work-account"
        );
        assert!(!requests[1].body.to_string().contains("TEST_MANAGEMENT_KEY"));
    }

    fn antigravity_credential(index: &str) -> Reply {
        Reply::json(json!({"files": [
            {"type": "codex", "auth_index": "codex-1"},
            {"type": "antigravity", "name": "antigravity-personal.json", "auth_index": index,
                "email": "personal@example.com", "project_id": "test-project-1"}
        ]}))
    }

    fn antigravity_data(gemini: bool) -> Value {
        let mut groups = vec![json!({"displayName": "Claude and GPT", "buckets": [
            {"bucketId": "claude-5h", "window": "5h", "remainingFraction": 0.0,
                "resetTime": "2026-10-10T12:00:00Z"}
        ]})];
        if gemini {
            groups.push(json!({"displayName": "Gemini", "buckets": [
                {"bucketId": "gemini-pro-5h", "window": "5h", "remainingFraction": 0.75,
                    "resetTime": "2026-10-10T12:00:00Z"},
                {"bucketId": "gemini-flash-5h", "window": "5h", "remainingFraction": "90%"},
                {"bucketId": "gemini-pro-weekly", "window": "weekly", "remainingFraction": 0.4,
                    "resetTime": "2026-10-17T12:00:00Z"}
            ]}));
        }
        json!({"groups": groups})
    }

    #[test]
    fn remote_gemini_uses_antigravity_quota_summary_and_skips_non_gemini_pools() {
        let mock = Mock::start(vec![
            antigravity_credential("ag-1"),
            envelope(antigravity_data(false)),
            Reply::json(json!({"status_code": 403, "body": "TEST_SECRET"})),
            envelope(json!(antigravity_data(true).to_string())),
        ]);
        let mut source = UsageSource::Cliproxy(Ok(Box::new(mock.session())));
        let snapshot = fetch_snapshot(&[Provider::Gemini], &mut source);
        let view = serde_json::to_value(snapshot_view(&snapshot)).unwrap();
        let gemini = &view["providers"][0];
        assert_eq!(gemini["provider"], "gemini");
        assert_eq!(gemini["status"], "ok");
        assert_eq!(gemini["source"], SOURCE);
        assert_eq!(gemini["display"]["name"], "Gemini");
        assert_eq!(gemini["windows"][0]["label"], "5h");
        assert_eq!(gemini["windows"][0]["used_percent"], 25.0);
        assert_eq!(gemini["windows"][0]["reset_at"], 1_791_633_600);
        assert_eq!(gemini["windows"][1]["label"], "7d");
        assert_eq!(gemini["windows"][1]["used_percent"], 60.0);
        assert_eq!(gemini["display"]["capacity_used_percent"], 25);
        assert!(!view.to_string().contains("TEST_SECRET"));
        let requests = mock.finish();
        assert_eq!(requests.len(), 4);
        for (request, url) in requests[1..].iter().zip(GEMINI_QUOTA_URLS) {
            assert_eq!(request.path, "/v8/management/requests/api-call");
            assert_eq!(request.body["authIndex"], "ag-1");
            assert_eq!(request.body["method"], "POST");
            assert_eq!(request.body["url"], url);
            assert_eq!(request.body["header"]["Authorization"], "Bearer $TOKEN$");
            assert_eq!(request.body["data"], r#"{"project":"test-project-1"}"#);
            assert!(!request.body.to_string().contains("TEST_MANAGEMENT_KEY"));
        }
    }

    #[test]
    fn gemini_without_project_or_gemini_buckets_is_unavailable() {
        let mock = Mock::start(vec![Reply::json(json!({"files": [
            {"type": "antigravity", "auth_index": "ag-1"}
        ]}))]);
        let mut source = UsageSource::Cliproxy(Ok(Box::new(mock.session())));
        let snapshot = fetch_snapshot(&[Provider::Gemini], &mut source);
        assert!(!snapshot.providers[0].available);
        assert_eq!(mock.finish().len(), 1);

        let mock = Mock::start(vec![
            antigravity_credential("ag-1"),
            envelope(antigravity_data(false)),
            envelope(antigravity_data(false)),
            envelope(antigravity_data(false)),
        ]);
        let mut source = UsageSource::Cliproxy(Ok(Box::new(mock.session())));
        let snapshot = fetch_snapshot(&[Provider::Gemini], &mut source);
        assert!(!snapshot.providers[0].available);
        assert_eq!(
            snapshot.providers[0].error.as_deref(),
            Some("CLIProxyAPI Antigravity quota has no Gemini buckets")
        );
        assert_eq!(mock.finish().len(), 4);
    }

    #[test]
    fn gemini_selection_requires_antigravity_and_honors_auth_index() {
        let files = vec![
            json!({"type": "gemini", "auth_index": "key"}),
            json!({"type": "antigravity", "auth_index": "a", "project_id": "p"}),
            json!({"type": "antigravity", "auth_index": "b", "project_id": "q"}),
        ];
        assert!(select_credential(&files, Provider::Gemini, None).is_err());
        let (file, index) = select_credential(&files, Provider::Gemini, Some("b")).unwrap();
        assert_eq!(index, "b");
        assert_eq!(project_id(file).as_deref(), Some("q"));
        assert!(select_credential(&files, Provider::Gemini, Some("key")).is_err());
    }

    #[test]
    fn default_remote_providers_share_one_credential_discovery() {
        let mock = Mock::start(vec![
            Reply::json(json!({"files": [
                {"type": "codex", "auth_index": "codex-1"},
                {"type": "claude", "auth_index": "claude-1"}
            ]})),
            envelope(codex_data()),
            envelope(claude_data()),
        ]);
        let mut source = UsageSource::Cliproxy(Ok(Box::new(mock.session())));
        let snapshot = fetch_snapshot(&[], &mut source);
        assert_eq!(snapshot.providers.len(), 2);
        assert!(
            snapshot
                .providers
                .iter()
                .all(|usage| usage.available && usage.source == Some(SOURCE))
        );
        let requests = mock.finish();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1].body["url"], CODEX_USAGE_URL);
        assert_eq!(requests[2].body["url"], CLAUDE_CODE_USAGE_URL);
    }

    #[test]
    fn claude_string_body_throttles_requests_without_marking_success_stale() {
        let mock = Mock::start(vec![
            credentials("claude", "claude-1"),
            envelope(json!(claude_data().to_string())),
            credentials("claude", "claude-1"),
        ]);
        let mut session = mock.session();
        let first = session.fetch(&[Provider::ClaudeCode], 1000);
        let second = session.fetch(&[Provider::ClaudeCode], 1030);
        assert_eq!(first[0].windows[0].used_percent, Some(23.0));
        assert_eq!(second[0].status, UsageStatus::Ok);
        assert_eq!(second[0].fetched_at, 1000);
        assert!(second[0].error.is_none());
        assert_eq!(second[0].source, Some(SOURCE));
        let requests = mock.finish();
        assert_eq!(requests.len(), 3); // two discoveries, only one upstream request
        assert_eq!(requests[1].body["url"], CLAUDE_CODE_USAGE_URL);
        assert_eq!(
            requests[1].body["header"]["anthropic-beta"],
            "oauth-2025-04-20"
        );
        assert_eq!(
            requests[1].body["header"]["Authorization"],
            "Bearer $TOKEN$"
        );
    }

    #[test]
    fn credential_selection_requires_unambiguous_enabled_matching_account() {
        let files = vec![
            json!({"type": "codex", "auth_index": "disabled", "disabled": true}),
            json!({"type": "codex", "auth_index": "a"}),
            json!({"provider": "codex", "authIndex": 2}),
            json!({"type": "claude", "auth_index": "c"}),
            json!({"type": "codex"}),
        ];
        assert!(
            select_credential(&files, Provider::Codex, None)
                .err()
                .unwrap()
                .contains(CODEX_INDEX_ENV)
        );
        assert_eq!(
            select_credential(&files, Provider::Codex, Some("2"))
                .unwrap()
                .1,
            "2"
        );
        assert!(select_credential(&files, Provider::Codex, Some("disabled")).is_err());
        assert!(select_credential(&files, Provider::Codex, Some("c")).is_err());
        assert!(select_credential(&[], Provider::Codex, None).is_err());
        assert_eq!(
            select_credential(&files, Provider::ClaudeCode, None)
                .unwrap()
                .1,
            "c"
        );
    }

    #[test]
    fn disabled_metadata_variants_are_never_selected() {
        for disabled in [json!(true), json!(1), json!(" TRUE "), json!("1")] {
            let files = vec![json!({"type": "codex", "auth_index": "a", "disabled": disabled})];
            assert!(select_credential(&files, Provider::Codex, Some("a")).is_err());
        }
    }

    #[test]
    fn ambiguous_accounts_never_trigger_upstream_requests() {
        let mock = Mock::start(vec![Reply::json(json!({"files": [
            {"type": "codex", "auth_index": "a"}, {"type": "codex", "auth_index": "b"}]}))]);
        let usage = mock.session().fetch(&[Provider::Codex], 1000);
        assert!(!usage[0].available);
        assert!(usage[0].error.as_ref().unwrap().contains(CODEX_INDEX_ENV));
        assert_eq!(mock.finish().len(), 1);
    }

    #[test]
    fn explicit_selector_and_account_override_are_sent() {
        let mock = Mock::start(vec![
            Reply::json(json!({"files": [
            {"type": "codex", "auth_index": "a"}, {"type": "codex", "auth_index": "b"}]})),
            envelope(codex_data()),
        ]);
        let mut session = Session::new(
            &format!("{}/v8/management/", mock.url),
            "TEST_MANAGEMENT_KEY",
            Some("b".to_owned()),
            None,
            None,
            Some("override-account".to_owned()),
        )
        .ok()
        .unwrap();
        assert!(session.fetch(&[Provider::Codex], 1000)[0].available);
        let requests = mock.finish();
        assert_eq!(requests[1].body["authIndex"], "b");
        assert_eq!(
            requests[1].body["header"]["ChatGPT-Account-Id"],
            "override-account"
        );
    }

    #[test]
    fn account_ids_are_extracted_from_metadata_attributes_and_json_id_tokens() {
        for file in [
            json!({"chatgpt_account_id": "account"}),
            json!({"metadata": {"chatgptAccountId": "account"}}),
            json!({"attributes": {"id_token": {"chatgpt_account_id": "account"}}}),
            json!({"id_token": "{\"chatgpt_account_id\":\"account\"}"}),
        ] {
            assert_eq!(account_id(&file).as_deref(), Some("account"));
        }
        assert!(account_id(&json!({"id_token": "invalid JWT"})).is_none());
    }

    #[test]
    fn remote_configuration_rejects_unsafe_urls_and_keys_without_echoing_them() {
        for url in [
            "not a URL TEST_SECRET",
            "file:///tmp/TEST_SECRET",
            "http://user:TEST_SECRET@example.com",
            "http://example.com?key=TEST_SECRET",
            "http://example.com/#TEST_SECRET",
            "http://example.com/management.html",
        ] {
            let message = Session::new(url, "TEST_KEY", None, None, None, None)
                .err()
                .unwrap();
            assert!(!message.contains("TEST_SECRET"));
        }
        assert!(
            Session::new(
                "http://localhost:8318",
                "TEST_SECRET\n",
                None,
                None,
                None,
                None
            )
            .is_err()
        );
        assert!(Session::new("http://localhost:8318", "", None, None, None, None).is_err());
        for url in [
            "http://localhost:8318",
            "https://localhost:8318/v8/management",
        ] {
            let session = Session::new(url, "TEST_KEY", None, None, None, None)
                .ok()
                .unwrap();
            assert_eq!(session.base.path(), "/v8/management/");
            assert!(session.authorization.is_sensitive());
        }
    }

    #[test]
    fn management_and_upstream_authentication_failures_are_distinct_and_redacted() {
        let mock = Mock::start(vec![Reply::error(401)]);
        let usage = mock.session().fetch(&[Provider::Codex], 1000);
        assert_eq!(
            usage[0].error.as_deref(),
            Some("CLIProxyAPI management key was rejected")
        );
        assert_eq!(mock.finish().len(), 1);
        let mock = Mock::start(vec![
            credentials("codex", "a"),
            Reply::json(json!({"status_code": 403, "body": "TEST_SECRET"})),
        ]);
        let usage = mock.session().fetch(&[Provider::Codex], 1000);
        assert_eq!(
            usage[0].error.as_deref(),
            Some("CLIProxyAPI remote provider credential was rejected")
        );
        assert!(
            !serde_json::to_string(&usage)
                .unwrap()
                .contains("TEST_SECRET")
        );
        assert_eq!(mock.finish().len(), 2);
    }

    #[test]
    fn malformed_envelopes_and_windows_are_unavailable_not_placeholder_success() {
        for envelope in [
            json!({}),
            json!({"status_code": "200", "body": {}}),
            json!({"status_code": 200, "body": "TEST_SECRET"}),
            json!({"status_code": 200, "body": []}),
            json!({"status_code": 999999, "body": {}}),
        ] {
            let failure = parse_envelope(&envelope).err().unwrap();
            assert_eq!(failure.message, INVALID_RESPONSE);
        }
        for provider in [Provider::Codex, Provider::ClaudeCode] {
            assert!(usage_from_data(provider, &json!({}), 1000).is_err());
        }
        let mock = Mock::start(vec![Reply::json(json!({"files": "TEST_SECRET"}))]);
        let usage = mock.session().fetch(&[Provider::Codex], 1000);
        assert_eq!(usage[0].error.as_deref(), Some(INVALID_RESPONSE));
        mock.finish();
    }

    #[test]
    fn rate_limits_obey_retry_after_array_case_and_default_without_body_disclosure() {
        for (header, expected) in [
            (json!({"Retry-After": ["1200"]}), 1200),
            (json!({"retry-after": "30"}), 60),
            (json!({}), 900),
            (json!({"retry-after": "invalid TEST_SECRET"}), 900),
        ] {
            let failure = parse_envelope(
                &json!({"status_code": 429, "header": header, "body": "TEST_SECRET"}),
            )
            .err()
            .unwrap();
            assert_eq!(failure.delay, expected);
            assert_eq!(failure.cooldown, ClaudeCodeCooldown::RateLimited);
            assert!(!failure.message.contains("TEST_SECRET"));
        }
    }

    #[test]
    fn claude_rate_limit_retains_stale_usage_and_suppresses_calls_until_retry() {
        let mock = Mock::start(vec![
            credentials("claude", "c"),
            envelope(claude_data()),
            credentials("claude", "c"),
            Reply::json(
                json!({"status_code": 429, "header": {"Retry-After": ["1200"]}, "body": "TEST_SECRET"}),
            ),
            credentials("claude", "c"),
        ]);
        let mut session = mock.session();
        assert!(session.fetch(&[Provider::ClaudeCode], 1000)[0].available);
        let stale = session.fetch(&[Provider::ClaudeCode], 1300);
        assert_eq!(stale[0].status, UsageStatus::Stale);
        assert_eq!(stale[0].source, Some(SOURCE));
        assert_eq!(stale[0].fetched_at, 1000);
        assert!(stale[0].error.as_ref().unwrap().contains("20m"));
        assert_eq!(
            session.fetch(&[Provider::ClaudeCode], 1400)[0].status,
            UsageStatus::Stale
        );
        assert_eq!(mock.finish().len(), 5);
    }

    #[test]
    fn claude_transient_failure_is_stale_but_auth_failure_clears_cached_usage() {
        let mock = Mock::start(vec![
            credentials("claude", "c"),
            envelope(claude_data()),
            credentials("claude", "c"),
            Reply::json(json!({"status_code": 500, "body": "TEST_SECRET"})),
            credentials("claude", "c"),
            Reply::json(json!({"status_code": 401, "body": "TEST_SECRET"})),
        ]);
        let mut session = mock.session();
        assert!(session.fetch(&[Provider::ClaudeCode], 1000)[0].available);
        assert_eq!(
            session.fetch(&[Provider::ClaudeCode], 1300)[0].status,
            UsageStatus::Stale
        );
        let rejected = session.fetch(&[Provider::ClaudeCode], 1600);
        assert!(!rejected[0].available);
        assert!(session.claude_cache.is_empty());
        assert!(
            !serde_json::to_string(&rejected)
                .unwrap()
                .contains("TEST_SECRET")
        );
        assert_eq!(mock.finish().len(), 6);
    }

    #[test]
    fn management_auth_failure_discards_remote_cache_and_stale_data_expires() {
        let mock = Mock::start(vec![
            credentials("claude", "c"),
            envelope(claude_data()),
            Reply::error(401),
        ]);
        let mut session = mock.session();
        assert!(session.fetch(&[Provider::ClaudeCode], 1000)[0].available);
        assert!(!session.fetch(&[Provider::ClaudeCode], 1030)[0].available);
        assert!(session.claude_cache.is_empty());
        mock.finish();
        let cache = ClaudeCodeCache::from_usage(
            &usage_from_data(Provider::ClaudeCode, &claude_data(), 1000)
                .ok()
                .unwrap(),
            6000,
        );
        assert!(remote_cached_usage(&cache, 4601, "retry").is_none());
    }

    #[test]
    fn remote_cache_is_isolated_between_accounts_and_server_sessions() {
        let mock = Mock::start(vec![
            credentials("claude", "a"),
            envelope(claude_data()),
            credentials("claude", "b"),
            Reply::json(json!({"status_code": 500})),
            Reply::json(
                json!({"files": [{"type": "claude", "auth_index": "a", "name": "different-account.json"}]}),
            ),
            Reply::json(json!({"status_code": 500})),
        ]);
        let mut session = mock.session();
        assert!(session.fetch(&[Provider::ClaudeCode], 1000)[0].available);
        assert!(!session.fetch(&[Provider::ClaudeCode], 1030)[0].available);
        assert!(!session.fetch(&[Provider::ClaudeCode], 1060)[0].available);
        assert!(mock.session().claude_cache.is_empty());
        assert_eq!(mock.finish().len(), 6);
    }

    #[test]
    fn proxy_errors_and_missing_credentials_never_fall_back_to_local_credentials() {
        // Exercise the same dispatch as watch/once/json. No local transport is constructed.
        let mut source = UsageSource::Cliproxy(Err("CLIProxyAPI configuration missing"));
        let snapshot = fetch_snapshot(&[], &mut source);
        assert_eq!(snapshot.providers.len(), 2);
        assert!(
            snapshot
                .providers
                .iter()
                .all(|usage| !usage.available && usage.source == Some(SOURCE))
        );
        let mock = Mock::start(vec![Reply::json(json!({"files": []}))]);
        let mut source = UsageSource::Cliproxy(Ok(Box::new(mock.session())));
        let snapshot = fetch_snapshot(&[Provider::Codex], &mut source);
        assert!(!snapshot.providers[0].available);
        assert_eq!(snapshot.providers[0].source, Some(SOURCE));
        assert!(
            snapshot.providers[0]
                .error
                .as_ref()
                .unwrap()
                .contains("No matching enabled")
        );
        assert_eq!(mock.finish().len(), 1);
    }

    #[test]
    fn redirects_do_not_receive_management_key() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let mock = Mock::start(vec![Reply {
            status: 302,
            body: String::new(),
            headers: format!(
                "Location: http://{}/stolen\r\n",
                target.local_addr().unwrap()
            ),
        }]);
        let usage = mock.session().fetch(&[Provider::Codex], 1000);
        assert!(!usage[0].available);
        assert_eq!(
            target.accept().err().unwrap().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(mock.finish().len(), 1);
    }

    #[test]
    fn same_index_and_filename_with_changed_claude_identity_never_reuses_usage() {
        let file = |email: &str| {
            Reply::json(json!({"files": [{"type": "claude", "auth_index": "c",
            "name": "work.json", "metadata": {"email": email}}]}))
        };
        let mock = Mock::start(vec![
            file("first@example.test"),
            envelope(claude_data()),
            file("second@example.test"),
            Reply::json(json!({"status_code": 500})),
        ]);
        let mut session = mock.session();
        assert!(session.fetch(&[Provider::ClaudeCode], 1000)[0].available);
        assert!(!session.fetch(&[Provider::ClaudeCode], 1030)[0].available);
        assert_eq!(mock.finish().len(), 4);
    }

    #[test]
    fn discovery_failure_retains_bounded_stale_usage_and_backs_off() {
        let mock = Mock::start(vec![
            credentials("claude", "c"),
            envelope(claude_data()),
            Reply::error(500),
        ]);
        let mut session = mock.session();
        assert!(session.fetch(&[Provider::ClaudeCode], 1000)[0].available);
        let stale = session.fetch(&[Provider::ClaudeCode], 1030);
        assert_eq!(stale[0].status, UsageStatus::Stale);
        assert_eq!(stale[0].fetched_at, 1000);
        assert_eq!(
            session.fetch(&[Provider::ClaudeCode], 1060)[0].status,
            UsageStatus::Stale
        );
        assert_eq!(mock.finish().len(), 3);
    }

    #[test]
    fn management_rate_limit_honors_retry_after_without_additional_discovery() {
        let mock = Mock::start(vec![Reply {
            status: 429,
            body: "TEST_SECRET".to_owned(),
            headers: "Retry-After: 1200\r\n".to_owned(),
        }]);
        let mut session = mock.session();
        assert!(!session.fetch(&[Provider::Codex], 1000)[0].available);
        assert!(!session.fetch(&[Provider::Codex], 1030)[0].available);
        assert_eq!(session.discovery_failure.as_ref().unwrap().0, 2200);
        assert_eq!(mock.finish().len(), 1);
    }

    #[test]
    fn credential_revision_changes_invalidate_cache_but_secret_fields_do_not_enter_key() {
        let first = json!({"name": "work.json", "email": "work@example.test", "modified_at": "before", "access_token": "TEST_SECRET"});
        let mut second = first.clone();
        second["modified_at"] = json!("after");
        assert_ne!(
            credential_identity(&first, "c"),
            credential_identity(&second, "c")
        );
        assert!(!credential_identity(&first, "c").contains("TEST_SECRET"));
    }

    #[test]
    fn unsafe_plan_text_is_not_emitted_or_cached() {
        let mut data = codex_data();
        data["plan_type"] = json!("TEST_SECRET");
        let usage = usage_from_data(Provider::Codex, &data, 1000).ok().unwrap();
        assert!(usage.plan.is_none());
        assert!(
            !serde_json::to_string(&usage)
                .unwrap()
                .contains("TEST_SECRET")
        );
    }
}
