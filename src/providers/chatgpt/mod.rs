//! ChatGPT subscription access through an OAuth sign-in flow.
//!
//! Every consuming application supplies **its own** identity ([`ChatGptSettings::app_id`],
//! display name) and **its own** credential store. Nothing is read from any other
//! application's storage, and requests never fall back to API-key billing.
//!
//! This relies on endpoints whose terms and stability this crate does not control; see
//! `PROVIDERS.md` for the manual validation required before relying on it.

mod auth;
mod storage;

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

pub use storage::Account;
use storage::{Credentials, Locked, Profile};

use crate::{
    capabilities::{Billing, Capabilities, Support},
    config::Config,
    credentials::CredentialStore,
    error::{Error, Result},
    http,
    provider::{
        Availability, ModelInfo, Provider, ProviderId, ReasoningEffort, Request, Response, Role,
        Usage,
    },
    schema,
    streaming::{Collector, Sink, malformed},
};

const ID: ProviderId = ProviderId::ChatGpt;

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How the sign-in URL reaches the user.
#[derive(Clone)]
pub struct UrlOpener(pub(crate) Arc<OpenFn>);

type OpenFn = dyn Fn(&str) -> std::result::Result<(), String> + Send + Sync;

impl UrlOpener {
    /// Custom behaviour, e.g. print the URL for a headless terminal.
    pub fn new(
        open: impl Fn(&str) -> std::result::Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(open))
    }

    /// Invoke the opener.
    pub fn open(&self, url: &str) -> std::result::Result<(), String> {
        (self.0)(url)
    }

    /// Launch the platform browser opener (`xdg-open`, `open`, `rundll32`) without a shell.
    pub fn system() -> Self {
        Self::new(|url| {
            let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
                ("open", vec![url])
            } else if cfg!(windows) {
                ("rundll32", vec!["url.dll,FileProtocolHandler", url])
            } else {
                ("xdg-open", vec![url])
            };
            std::process::Command::new(program)
                .args(args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }
}

/// OAuth and API endpoints. Defaults are OpenAI's; override only for tests.
#[derive(Clone, Debug)]
pub struct Endpoints {
    pub issuer: String,
    pub discovery_url: String,
    pub authorize_url: String,
    pub token_url: String,
    /// OAuth resource and API base.
    pub resource: String,
    pub models_url: String,
    pub responses_url: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            issuer: "https://auth.openai.com".into(),
            discovery_url: "https://auth.openai.com/.well-known/openid-configuration".into(),
            authorize_url: "https://auth.openai.com/api/accounts/authorize".into(),
            token_url: "https://auth.openai.com/api/accounts/oauth/token".into(),
            resource: "https://api.openai.com/v1".into(),
            models_url: "https://api.openai.com/v1/models".into(),
            responses_url: "https://api.openai.com/v1/responses".into(),
        }
    }
}

impl Endpoints {
    /// All endpoints on one (loopback http) server. Test support.
    #[doc(hidden)]
    pub fn local_test(base: &str) -> Self {
        Self {
            issuer: base.into(),
            discovery_url: format!("{base}/.well-known/openid-configuration"),
            authorize_url: format!("{base}/authorize"),
            token_url: format!("{base}/token"),
            resource: format!("{base}/v1"),
            models_url: format!("{base}/v1/models"),
            responses_url: format!("{base}/v1/responses"),
        }
    }

    fn insecure(&self) -> bool {
        self.issuer.starts_with("http://")
    }
}

/// Application identity and wiring.
#[derive(Clone)]
pub struct ChatGptSettings {
    /// Stable identifier of the consuming application; namespaces stored credentials.
    pub app_id: String,
    /// Name shown on the ChatGPT consent screen and the local callback page.
    pub display_name: String,
    pub store: Arc<dyn CredentialStore>,
    pub opener: UrlOpener,
    pub default_model: Option<String>,
    pub endpoints: Endpoints,
    pub config: Config,
    /// How long the browser flow may take.
    pub sign_in_timeout: Duration,
}

impl ChatGptSettings {
    pub fn new(
        app_id: impl Into<String>,
        display_name: impl Into<String>,
        store: Arc<dyn CredentialStore>,
    ) -> Self {
        Self {
            app_id: app_id.into(),
            display_name: display_name.into(),
            store,
            opener: UrlOpener::system(),
            default_model: None,
            endpoints: Endpoints::default(),
            config: Config::default(),
            sign_in_timeout: Duration::from_secs(300),
        }
    }
}

/// Outcome of [`ChatGpt::sign_out`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignOut {
    /// Tokens deleted and the refresh token revoked at ChatGPT.
    Revoked,
    /// Tokens deleted locally; ChatGPT did not confirm revocation (disconnect the app in ChatGPT settings).
    LocalOnly,
}

struct Inner {
    settings: ChatGptSettings,
    key: String,
    http: Client,
    selected: Mutex<Option<String>>,
    sign_in_lock: tokio::sync::Mutex<()>,
    cancel_sign_in: Notify,
}

#[derive(Clone)]
pub struct ChatGpt(Arc<Inner>);

fn valid_label(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= 64 && !text.chars().any(char::is_control)
}

impl ChatGpt {
    pub fn new(settings: ChatGptSettings) -> Result<Self> {
        if !valid_label(&settings.display_name) {
            return Err(Error::InvalidRequest(
                "display name must be 1-64 printable characters".into(),
            ));
        }
        if settings.app_id.is_empty()
            || settings.app_id.len() > 64
            || !settings
                .app_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(Error::InvalidRequest(
                "app id must be 1-64 characters of [A-Za-z0-9_-]".into(),
            ));
        }
        let http = http::build_client(&settings.config, !settings.endpoints.insecure(), true)?;
        let key = format!("{}.chatgpt", settings.app_id);
        Ok(Self(Arc::new(Inner {
            settings,
            key,
            http,
            selected: Mutex::new(None),
            sign_in_lock: tokio::sync::Mutex::new(()),
            cancel_sign_in: Notify::new(),
        })))
    }

    fn ctx(&self) -> auth::Context<'_> {
        auth::Context {
            endpoints: &self.0.settings.endpoints,
            http: &self.0.http,
            display_name: &self.0.settings.display_name,
            opener: &self.0.settings.opener,
            callback_timeout: self.0.settings.sign_in_timeout,
        }
    }

    async fn open(&self) -> Result<Locked> {
        Locked::open(&self.0.settings.store, &self.0.key).await
    }

    /// Saved accounts of this application.
    pub async fn accounts(&self) -> Result<Vec<Account>> {
        let locked = self.open().await?;
        Ok(locked
            .read()
            .await?
            .map_or_else(Vec::new, |s| s.profiles.iter().map(Account::from).collect()))
    }

    /// Choose the account used for requests. Without a selection, a single signed-in
    /// account is used; several accounts require an explicit choice.
    pub async fn select_account(&self, id: &str) -> Result<()> {
        if !self.accounts().await?.iter().any(|a| a.id == id) {
            return Err(Error::InvalidRequest("unknown ChatGPT account".into()));
        }
        *self.0.selected.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.to_owned());
        Ok(())
    }

    /// Browser sign-in. `account_id` re-authorizes an existing account (and must return
    /// to the same identity); `None` adds a new one. Only one sign-in runs at a time.
    pub async fn sign_in(&self, account_id: Option<&str>) -> Result<Account> {
        let _guard = self
            .0
            .sign_in_lock
            .try_lock()
            .map_err(|_| Error::auth(ID, "a sign-in is already in progress"))?;
        tokio::select! {
            biased;
            () = self.0.cancel_sign_in.notified() => Err(Error::Cancelled),
            result = self.sign_in_inner(account_id) => result,
        }
    }

    /// Abort a pending [`ChatGpt::sign_in`].
    pub fn cancel_sign_in(&self) {
        self.0.cancel_sign_in.notify_waiters();
    }

    async fn sign_in_inner(&self, account_id: Option<&str>) -> Result<Account> {
        let locked = self.open().await?;
        let store = locked.initialize().await?;
        let registration = match account_id {
            Some(id) => {
                let profile = store.profiles.iter().find(|p| p.id == id).ok_or_else(|| {
                    Error::InvalidRequest("choose a saved ChatGPT account".into())
                })?;
                Some(auth::Registration {
                    client_id: profile.client_id.clone(),
                    subject: profile.subject.clone(),
                    email: profile.email.clone(),
                    id_token: profile
                        .credentials
                        .as_ref()
                        .and_then(|c| c.id_token.clone()),
                    request_consent: profile
                        .credentials
                        .as_ref()
                        .is_some_and(|c| !c.plan_enabled()),
                })
            }
            None => None,
        };
        // Do not hold the store lock while the user is in the browser.
        drop(locked);
        let result = auth::sign_in(&self.ctx(), &store.host_id, registration).await?;
        let locked = self.open().await?;
        let mut store = locked.read().await?.ok_or_else(|| {
            Error::Credential("the registration was removed during sign-in".into())
        })?;
        let existing = store
            .profiles
            .iter()
            .position(|p| p.client_id == result.client_id && p.subject == result.subject);
        let id = existing.map_or_else(
            || uuid::Uuid::new_v4().to_string(),
            |i| store.profiles[i].id.clone(),
        );
        let profile = Profile {
            id,
            client_id: result.client_id,
            subject: result.subject,
            email: result.email,
            credentials: Some(result.credentials),
        };
        let account = Account::from(&profile);
        match existing {
            Some(index) => store.profiles[index] = profile,
            None => store.profiles.push(profile),
        }
        locked.save(&store).await?;
        Ok(account)
    }

    /// Delete the local tokens and revoke the refresh token at ChatGPT.
    pub async fn sign_out(&self, account_id: &str) -> Result<SignOut> {
        let locked = self.open().await?;
        let mut store = locked
            .read()
            .await?
            .ok_or_else(|| Error::InvalidRequest("no ChatGPT account is saved".into()))?;
        let profile = store
            .profiles
            .iter_mut()
            .find(|p| p.id == account_id)
            .ok_or_else(|| Error::InvalidRequest("no such ChatGPT account".into()))?;
        let revoked = match profile
            .credentials
            .as_ref()
            .and_then(|c| c.refresh_token.as_deref())
        {
            Some(token) => auth::revoke(&self.ctx(), &profile.client_id, token)
                .await
                .is_ok(),
            None => true,
        };
        profile.credentials = None;
        locked.save(&store).await?;
        Ok(if revoked {
            SignOut::Revoked
        } else {
            SignOut::LocalOnly
        })
    }

    /// Selected account, or the only signed-in one.
    async fn resolve_account(&self) -> Result<String> {
        let selected = self
            .0
            .selected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(id) = selected {
            return Ok(id);
        }
        let usable: Vec<_> = self
            .accounts()
            .await?
            .into_iter()
            .filter(|a| a.signed_in)
            .collect();
        match usable.as_slice() {
            [only] => Ok(only.id.clone()),
            [] => Err(Error::auth(ID, "sign in to ChatGPT first")),
            _ => Err(Error::InvalidRequest(
                "several ChatGPT accounts are saved; call select_account".into(),
            )),
        }
    }

    /// Valid access token; renews it under the store lock when needed. The exchange and
    /// its write are spawned so cancelling the caller cannot lose a rotated refresh token.
    async fn access_token(&self, account: &str, rejected: Option<&str>) -> Result<String> {
        let (this, account, rejected) = (
            self.clone(),
            account.to_owned(),
            rejected.map(str::to_owned),
        );
        tokio::spawn(async move {
            let locked = this.open().await?;
            let this = &this;
            refresh_access_token(
                locked,
                &account,
                rejected.as_deref(),
                |client_id, current| async move {
                    auth::refresh(&this.ctx(), &client_id, &current).await
                },
            )
            .await
        })
        .await
        .map_err(|_| Error::auth(ID, "could not renew the ChatGPT session"))?
    }

    async fn authenticated(
        &self,
        make: impl Fn(&Client) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        let account = self.resolve_account().await?;
        let token = self.access_token(&account, None).await?;
        let send = |token: String| {
            let request = make(&self.0.http).bearer_auth(token);
            async move { request.send().await.map_err(|e| http::transport(ID, e)) }
        };
        let response = send(token.clone()).await?;
        // A 401 means the token was rejected before processing: renew once and resend.
        let response = if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            drop(response);
            send(self.access_token(&account, Some(&token)).await?).await?
        } else {
            response
        };
        let response = http::check_status(ID, response, &[])
            .await
            .map_err(map_error)?;
        Ok(response)
    }

    fn request_body(&self, request: &Request) -> Result<Value> {
        let model = request
            .model
            .clone()
            .or_else(|| self.0.settings.default_model.clone())
            .filter(|m| !m.trim().is_empty())
            .ok_or_else(|| Error::InvalidRequest("choose a ChatGPT model".into()))?;
        let input: Vec<_> = request.messages.iter().map(|m| json!({"role": if m.role == Role::User { "user" } else { "assistant" }, "content": m.content})).collect();
        let mut body = json!({"model": model, "input": input, "store": false, "stream": true});
        if let Some(system) = &request.system {
            body["instructions"] = json!(system);
        }
        if let Some(effort) = request.reasoning {
            body["reasoning"] = json!({"effort": effort});
        }
        if let Some(schema) = &request.schema {
            body["text"] = json!({"format": {"type": "json_schema", "name": "response", "strict": true, "schema": schema::strict_schema(schema.clone())}});
        }
        Ok(body)
    }

    async fn run(&self, request: &Request, sink: Option<Sink<'_>>) -> Result<Response> {
        let body = self.request_body(request)?;
        let timeout = self.0.settings.config.timeouts.request;
        let response = self
            .authenticated(|http| {
                http.post(&self.0.settings.endpoints.responses_url)
                    .header("Accept", "text/event-stream")
                    .timeout(timeout)
                    .json(&body)
            })
            .await?;
        let request_id = response
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let mut events = Events::new(
            self.0.settings.config.limits.max_response_bytes,
            sink,
            request_id,
        );
        let config = self.0.settings.config;
        http::read_sse(ID, response, &config, |data| {
            if data == b"[DONE]" {
                return Ok(None);
            }
            let event: Value = serde_json::from_slice(data).map_err(|_| malformed(ID))?;
            events.event(&event)
        })
        .await
        .map_err(map_error)
    }
}

/// Translate ChatGPT-specific error codes into typed errors.
fn map_error(error: Error) -> Error {
    let Error::Http {
        code: Some(code), ..
    } = &error
    else {
        return error;
    };
    match code.as_str() {
        "subscription_sharing_usage_limit_exceeded" => Error::QuotaExceeded {
            provider: ID,
            message: "ChatGPT plan usage has reached its limit".into(),
        },
        "subscription_sharing_usage_unavailable"
        | "chatpass_v2_scope_not_authorized"
        | "chatpass_v2_invalid_authorization_context" => Error::auth(
            ID,
            "this ChatGPT account cannot use its plan for this request",
        ),
        "invalid_grant" => Error::auth(
            ID,
            "the ChatGPT authorization expired or was revoked; sign in again",
        ),
        _ => error,
    }
}

/// Renew the access token of `profile_id` if needed. `refresh` runs while `storage`
/// (an exclusive store lock) is held, so concurrent callers — in this process or another —
/// see the rotated token instead of reusing a spent refresh token.
async fn refresh_access_token<
    Fut: std::future::Future<Output = std::result::Result<Credentials, auth::GrantError>>,
>(
    storage: Locked,
    profile_id: &str,
    rejected: Option<&str>,
    refresh: impl Fn(String, Credentials) -> Fut,
) -> Result<String> {
    let mut store = storage
        .read()
        .await?
        .ok_or_else(|| Error::auth(ID, "sign in to ChatGPT first"))?;
    let profile = store
        .profiles
        .iter_mut()
        .find(|p| p.id == profile_id)
        .ok_or_else(|| Error::auth(ID, "select a ChatGPT account"))?;
    let credentials = profile
        .credentials
        .as_ref()
        .ok_or_else(|| Error::auth(ID, "sign in to ChatGPT again"))?;
    if !credentials.plan_enabled() {
        return Err(Error::auth(
            ID,
            "plan usage is not authorized for this account; sign in again and allow it",
        ));
    }
    let current_time = now();
    let was_rejected = rejected == Some(credentials.access_token.as_str());
    if !was_rejected
        && (credentials.expires_at > current_time.saturating_add(60)
            || (credentials.expires_at > current_time
                && credentials.refresh_after.is_some_and(|t| t > current_time)))
    {
        return Ok(credentials.access_token.clone());
    }
    let updated = match refresh(profile.client_id.clone(), credentials.clone()).await {
        Ok(updated) => updated,
        Err(error) if error.code_is("invalid_grant") => {
            profile.credentials = None;
            storage.save(&store).await?;
            return Err(map_error(Error::Http {
                provider: ID,
                status: 400,
                code: Some("invalid_grant".into()),
                message: String::new(),
                request_id: None,
            }));
        }
        Err(error) => return Err(error.error),
    };
    let access_token = updated.access_token.clone();
    let plan_enabled = updated.plan_enabled();
    profile.credentials = Some(updated);
    storage.save(&store).await?;
    if !plan_enabled {
        return Err(Error::auth(
            ID,
            "plan usage is no longer authorized; sign in again and allow it",
        ));
    }
    Ok(access_token)
}

/// Responses-API event interpreter.
struct Events<'a, 'b> {
    collector: Collector<'a, 'b>,
    messages: HashSet<String>,
    request_id: Option<String>,
}

impl<'a, 'b> Events<'a, 'b> {
    fn new(
        limit: usize,
        sink: Option<&'a mut (dyn FnMut(&str) + Send + 'b)>,
        request_id: Option<String>,
    ) -> Self {
        Self {
            collector: Collector::new(limit, sink),
            messages: HashSet::new(),
            request_id,
        }
    }

    fn event(&mut self, event: &Value) -> Result<Option<Response>> {
        match event["type"].as_str() {
            Some("response.output_item.added") => {
                let item = &event["item"];
                // Commentary ("preamble") messages are not part of the answer.
                if item["type"] == "message"
                    && item["role"] == "assistant"
                    && item["phase"] != "commentary"
                    && let Some(id) = item["id"].as_str()
                {
                    self.messages.insert(id.to_owned());
                }
            }
            Some("response.output_text.delta") => {
                let listed = event["item_id"]
                    .as_str()
                    .is_some_and(|id| self.messages.contains(id));
                if let (Some(delta), true) = (event["delta"].as_str(), listed) {
                    self.collector.push(delta)?;
                }
            }
            Some("response.completed") => return self.completed(event).map(Some),
            Some("response.failed" | "response.incomplete" | "error") => {
                return Err(self.failure(event));
            }
            _ => {}
        }
        Ok(None)
    }

    fn completed(&mut self, event: &Value) -> Result<Response> {
        let mut output = String::new();
        if let Some(items) = event.pointer("/response/output").and_then(Value::as_array) {
            for item in items
                .iter()
                .filter(|i| i["type"] == "message" && i["phase"] != "commentary")
            {
                for part in item["content"].as_array().into_iter().flatten() {
                    match part["type"].as_str() {
                        Some("output_text") => {
                            output.push_str(part["text"].as_str().unwrap_or_default())
                        }
                        Some("refusal") => return Err(Error::Refused { provider: ID }),
                        _ => {}
                    }
                }
            }
        }
        if output.is_empty() {
            output = std::mem::take(&mut self.collector.text);
        }
        if output.trim().is_empty() {
            return Err(Error::protocol(ID, "completed without an answer"));
        }
        let mut response = Response::new(ID, output);
        response.model = event
            .pointer("/response/model")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let usage = event.pointer("/response/usage");
        response.usage = usage.and_then(|u| {
            Usage::new(
                u["input_tokens"].as_u64(),
                u["output_tokens"].as_u64(),
                u["total_tokens"].as_u64(),
            )
        });
        Ok(response)
    }

    fn failure(&self, event: &Value) -> Error {
        let code = [
            "/response/error/code",
            "/response/incomplete_details/reason",
            "/error/code",
            "/code",
        ]
        .iter()
        .find_map(|p| event.pointer(p).and_then(Value::as_str))
        .map(str::to_owned);
        if event["type"] == "response.incomplete" {
            return Error::protocol(
                ID,
                format!(
                    "incomplete answer ({})",
                    code.as_deref().unwrap_or("unknown reason")
                ),
            );
        }
        map_error(Error::Http {
            provider: ID,
            status: 0,
            code,
            message: "the response failed".into(),
            request_id: self.request_id.clone(),
        })
    }
}

#[derive(Deserialize)]
struct Catalog {
    models: Vec<CatalogModel>,
}

#[derive(Deserialize)]
struct CatalogModel {
    slug: String,
    display_name: String,
    visibility: String,
    supported_reasoning_levels: Option<Vec<Value>>,
}

impl From<CatalogModel> for ModelInfo {
    fn from(model: CatalogModel) -> Self {
        use ReasoningEffort::{High, Low, Max, Medium, XHigh};
        let reasoning_efforts = if let Some(levels) = model.supported_reasoning_levels {
            levels
                .into_iter()
                .filter_map(|level| {
                    serde_json::from_value(level.get("effort").cloned().unwrap_or(level)).ok()
                })
                .collect()
        } else {
            // The account catalog can omit capability metadata; these are the levels
            // documented for these exact IDs (kept from zamsse).
            match model.slug.as_str() {
                "gpt-6-luna" | "gpt-5.6-luna" | "gpt-6.1-terra" => {
                    vec![ReasoningEffort::None, Low, Medium, High, XHigh, Max]
                }
                "gpt-6.2-sol" | "gpt-6.2-astra" => vec![Low, Medium, High, XHigh, Max],
                _ => Vec::new(),
            }
        };
        ModelInfo {
            id: model.slug,
            display_name: model.display_name,
            reasoning_efforts,
            local: false,
        }
    }
}

#[async_trait]
impl Provider for ChatGpt {
    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: Support::Native,
            structured_output: Support::Native,
            system_prompt: Support::Native,
            multi_turn: Support::Native,
            reasoning_effort: Support::Native,
            model_listing: Support::Native,
            token_usage: Support::Native,
            // The subscription endpoint takes neither sampling temperature nor an output cap.
            ..Capabilities::none(Billing::Subscription)
        }
    }

    /// Local check only: a signed-in account with plan usage authorized.
    async fn availability(&self) -> Availability {
        match self.accounts().await {
            Ok(accounts) if accounts.iter().any(|a| a.signed_in && a.plan_enabled) => {
                Availability::Available { detail: None }
            }
            Ok(accounts) if accounts.iter().any(|a| a.signed_in) => Availability::Unavailable {
                reason: "plan usage is not authorized for the signed-in account".into(),
            },
            Ok(_) => Availability::Unavailable {
                reason: "not signed in".into(),
            },
            Err(error) => Availability::Unavailable {
                reason: error.to_string(),
            },
        }
    }

    async fn models(&self) -> Result<Vec<ModelInfo>> {
        let timeout = self.0.settings.config.timeouts.connect * 2;
        let response = self
            .authenticated(|http| {
                http.get(&self.0.settings.endpoints.models_url)
                    .timeout(timeout)
            })
            .await?;
        let bytes = http::read_limited(
            ID,
            response,
            self.0.settings.config.limits.max_response_bytes,
        )
        .await?;
        let catalog: Catalog = serde_json::from_slice(&bytes)
            .map_err(|_| Error::protocol(ID, "invalid model list"))?;
        Ok(catalog
            .models
            .into_iter()
            .filter(|m| m.visibility == "list")
            .map(ModelInfo::from)
            .collect())
    }

    async fn generate(&self, request: &Request) -> Result<Response> {
        self.run(request, None).await
    }

    async fn stream(&self, request: &Request, sink: Sink<'_>) -> Result<Response> {
        self.run(request, Some(sink)).await
    }
}

#[cfg(test)]
mod tests;
