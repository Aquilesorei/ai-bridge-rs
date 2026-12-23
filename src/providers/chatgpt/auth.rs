//! ChatGPT OAuth: dynamic client registration, browser sign-in with PKCE, state/nonce
//! checks, identity-token verification, refresh-token rotation and revocation.
//!
//! Extracted from zamsse `chatgpt/auth.rs`. Generalized: the application name, endpoints,
//! browser opener and HTTP client are parameters; errors are typed; the process-wide
//! client singletons are gone.

use std::time::Duration;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, StatusCode, Url};
use ring::{
    digest::{SHA256, digest},
    rand::{SecureRandom, SystemRandom},
    signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents},
};
use serde::Deserialize;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use super::{Endpoints, UrlOpener, now, storage::Credentials};
use crate::{
    error::{Error, Result},
    http,
    provider::ProviderId,
};

const ID: ProviderId = ProviderId::ChatGpt;
const DYNAMIC_CLIENT: &str = "dynamic_agent_client";
const CALLBACK_PATH: &str = "/auth/callback";
const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const AUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// Saved identity reused when re-authorizing an existing account.
pub(super) struct Registration {
    pub client_id: String,
    pub subject: String,
    pub email: Option<String>,
    pub id_token: Option<String>,
    pub request_consent: bool,
}

pub(super) struct SignedIn {
    pub client_id: String,
    pub subject: String,
    pub email: Option<String>,
    pub credentials: Credentials,
}

/// Everything the flow needs from its owner.
pub(super) struct Context<'a> {
    pub endpoints: &'a Endpoints,
    pub http: &'a Client,
    pub display_name: &'a str,
    pub opener: &'a UrlOpener,
    pub callback_timeout: Duration,
}

struct Attempt {
    state: String,
    nonce: String,
    verifier: String,
    redirect_uri: String,
}

#[derive(Debug)]
enum Callback {
    Authorized { code: String, client_id: String },
    Denied,
    InvalidClient,
}

/// A failed token request, keeping the OAuth error code for control flow.
pub(super) struct GrantError {
    pub code: Option<String>,
    pub error: Error,
}

impl GrantError {
    fn local(message: &str) -> Self {
        Self {
            code: None,
            error: Error::auth(ID, message),
        }
    }
    pub fn code_is(&self, code: &str) -> bool {
        self.code.as_deref() == Some(code)
    }
}

fn auth_error(message: &str) -> Error {
    Error::auth(ID, message)
}

fn random_url_token() -> Result<String> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| auth_error("could not generate OAuth randomness"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn authorization_url(
    endpoints: &Endpoints,
    display_name: &str,
    attempt: &Attempt,
    host_id: &str,
    issued_client: Option<&str>,
    registration: Option<&Registration>,
) -> Result<Url> {
    let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, attempt.verifier.as_bytes()));
    let mut url = Url::parse(&endpoints.authorize_url)
        .map_err(|_| auth_error("invalid authorization endpoint"))?;
    let mut query = url.query_pairs_mut();
    query
        .append_pair("client_id", issued_client.unwrap_or(DYNAMIC_CLIENT))
        .append_pair("ext_agent_host_id", host_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &attempt.redirect_uri)
        .append_pair("scope", SCOPES)
        .append_pair("resource", &endpoints.resource)
        .append_pair("state", &attempt.state)
        .append_pair("nonce", &attempt.nonce)
        .append_pair("code_challenge_method", "S256")
        .append_pair("code_challenge", &challenge);
    if issued_client.is_none() {
        query.append_pair("agent_name_hint", display_name);
    }
    if let Some(registration) = registration {
        if let Some(token) = &registration.id_token {
            query.append_pair("id_token_hint", token);
        }
        if let Some(email) = &registration.email {
            query.append_pair("login_hint", email);
        }
        if registration.request_consent {
            query.append_pair("prompt", "consent");
        }
    }
    drop(query);
    Ok(url)
}

fn callback_outcome(target: &str, state: &str, issued_client: Option<&str>) -> Option<Callback> {
    let (path, query) = target.split_once('?')?;
    if path != CALLBACK_PATH || query.contains('#') {
        return None;
    }
    let url = Url::parse(&format!("http://127.0.0.1{target}")).ok()?;
    let (mut returned_state, mut code, mut client, mut error) = (None, None, None, None);
    for (key, value) in url.query_pairs() {
        let slot = match key.as_ref() {
            "state" => &mut returned_state,
            "code" => &mut code,
            "client_id" => &mut client,
            "error" => &mut error,
            _ => continue,
        };
        if slot.replace(value).is_some() {
            return None;
        }
    }
    // State is checked before anything else is trusted.
    if returned_state.as_deref() != Some(state) {
        return None;
    }
    if error.is_some() {
        return Some(Callback::Denied);
    }
    let code = code.filter(|value| !value.is_empty() && !value.chars().any(char::is_control))?;
    let client = match (issued_client, client.as_deref()) {
        (Some(expected), None) => expected,
        (Some(expected), Some(returned)) if expected == returned => expected,
        (None, Some(returned)) if valid_issued_client(returned) => returned,
        _ => return Some(Callback::InvalidClient),
    };
    Some(Callback::Authorized {
        code: code.into_owned(),
        client_id: client.to_owned(),
    })
}

fn valid_issued_client(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != DYNAMIC_CLIENT
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

async fn read_callback(
    socket: &mut TcpStream,
    host: &str,
    state: &str,
    issued_client: Option<&str>,
) -> Option<Callback> {
    let mut bytes = [0u8; 16_384];
    let mut size = 0;
    loop {
        let received = socket.read(&mut bytes[size..]).await.ok()?;
        if received == 0 {
            return None;
        }
        size += received;
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut request = httparse::Request::new(&mut headers);
        if request.parse(&bytes[..size]).ok()?.is_complete() {
            // DNS-rebinding defence: exactly one Host header, equal to our loopback address.
            let mut hosts = request
                .headers
                .iter()
                .filter(|h| h.name.eq_ignore_ascii_case("Host"));
            if request.method != Some("GET")
                || hosts.next()?.value != host.as_bytes()
                || hosts.next().is_some()
            {
                return None;
            }
            return callback_outcome(request.path?, state, issued_client);
        }
        if size == bytes.len() {
            return None;
        }
    }
}

async fn wait_for_callback(
    listener: TcpListener,
    host: &str,
    state: &str,
    issued_client: Option<&str>,
    display_name: &str,
    limit: Duration,
) -> Result<Callback> {
    tokio::time::timeout(limit, async {
        loop {
            let (mut socket, _) = listener.accept().await.map_err(|_| auth_error("the sign-in callback stopped listening"))?;
            let callback = tokio::time::timeout(Duration::from_secs(2), read_callback(&mut socket, host, state, issued_client)).await.ok().flatten();
            let (status, message) = match &callback {
                Some(Callback::Authorized { .. }) => ("200 OK", format!("Return to {display_name} to finish signing in.")),
                Some(Callback::Denied) => ("200 OK", format!("ChatGPT sign-in was declined. Return to {display_name}.")),
                _ => ("400 Bad Request", "This ChatGPT sign-in callback is invalid.".to_owned()),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{message}",
                message.len()
            );
            let _ = tokio::time::timeout(Duration::from_secs(1), socket.write_all(reply.as_bytes())).await;
            if let Some(callback) = callback {
                return Ok(callback);
            }
        }
    })
    .await
    .map_err(|_| auth_error("sign-in timed out; start a new sign-in"))?
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    jwks_uri: String,
    revocation_endpoint: String,
}

/// An advertised endpoint must live on the issuer's own origin.
fn same_origin(value: &str, issuer: &str) -> bool {
    let (Ok(url), Ok(issuer)) = (Url::parse(value), Url::parse(issuer)) else {
        return false;
    };
    url.scheme() == issuer.scheme()
        && url.host_str() == issuer.host_str()
        && url.port() == issuer.port()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

async fn discovery(ctx: &Context<'_>) -> Result<Discovery> {
    let response = ctx
        .http
        .get(&ctx.endpoints.discovery_url)
        .timeout(AUTH_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| http::transport(ID, e))?;
    let value = http::json(ID, response, 256 * 1024, &[]).await?;
    let metadata: Discovery = serde_json::from_value(value)
        .map_err(|_| Error::protocol(ID, "invalid sign-in metadata"))?;
    if metadata.issuer != ctx.endpoints.issuer
        || !same_origin(&metadata.jwks_uri, &ctx.endpoints.issuer)
        || !same_origin(&metadata.revocation_endpoint, &ctx.endpoints.issuer)
    {
        return Err(Error::protocol(ID, "unexpected sign-in endpoints"));
    }
    Ok(metadata)
}

#[derive(Deserialize)]
pub(super) struct Jwks {
    keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct Jwk {
    kid: String,
    kty: String,
    alg: Option<String>,
    #[serde(rename = "use")]
    purpose: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    kid: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Deserialize)]
pub(super) struct Identity {
    iss: String,
    pub sub: String,
    aud: Audience,
    azp: Option<String>,
    nonce: String,
    exp: u64,
    pub email: Option<String>,
}

/// Verify an RS256 identity token: signature, issuer, audience / authorized party,
/// nonce and expiry.
pub(super) fn verify_id_token(
    token: &str,
    jwks: &Jwks,
    issuer: &str,
    client_id: &str,
    nonce: &str,
    at: u64,
) -> Result<Identity> {
    let invalid = || Error::protocol(ID, "invalid identity token");
    let (signed, raw_signature) = token.rsplit_once('.').ok_or_else(invalid)?;
    let (header, claims) = signed.split_once('.').ok_or_else(invalid)?;
    let header: JwtHeader =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).map_err(|_| invalid())?)
            .map_err(|_| invalid())?;
    if header.alg != "RS256" || header.kid.is_empty() {
        return Err(invalid());
    }
    let key = jwks
        .keys
        .iter()
        .find(|key| {
            key.kid == header.kid
                && key.kty == "RSA"
                && key.alg.as_deref().is_none_or(|v| v == "RS256")
                && key.purpose.as_deref().is_none_or(|v| v == "sig")
        })
        .ok_or_else(invalid)?;
    let n = URL_SAFE_NO_PAD
        .decode(key.n.as_deref().ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    let e = URL_SAFE_NO_PAD
        .decode(key.e.as_deref().ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    let raw_signature = URL_SAFE_NO_PAD
        .decode(raw_signature)
        .map_err(|_| invalid())?;
    RsaPublicKeyComponents { n, e }
        .verify(
            &RSA_PKCS1_2048_8192_SHA256,
            signed.as_bytes(),
            &raw_signature,
        )
        .map_err(|_| invalid())?;
    let identity: Identity =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).map_err(|_| invalid())?)
            .map_err(|_| invalid())?;
    let valid_audience = match &identity.aud {
        Audience::Single(audience) => audience == client_id,
        Audience::Multiple(audiences) => {
            audiences.iter().any(|v| v == client_id)
                && (audiences.len() == 1 || identity.azp.as_deref() == Some(client_id))
        }
    };
    if !valid_audience
        || identity.azp.as_deref().is_some_and(|v| v != client_id)
        || identity.iss != issuer
        || identity.nonce != nonce
        || identity.exp <= at
        || identity.sub.is_empty()
    {
        return Err(invalid());
    }
    Ok(identity)
}

#[derive(Deserialize)]
pub(super) struct TokenGrant {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    token_type: String,
    expires_in: u64,
    scope: Option<String>,
    earliest_refresh_at: Option<Value>,
}

impl TokenGrant {
    pub fn credentials(
        self,
        previous: Option<&Credentials>,
    ) -> std::result::Result<Credentials, GrantError> {
        if !self.token_type.eq_ignore_ascii_case("bearer")
            || self.access_token.is_empty()
            || self.expires_in == 0
        {
            return Err(GrantError::local(
                "ChatGPT returned unusable OAuth credentials",
            ));
        }
        let scopes = self
            .scope
            .map(|scope| scope.split_whitespace().map(str::to_owned).collect())
            .or_else(|| previous.map(|c| c.scopes.clone()))
            .unwrap_or_default();
        let refresh_after = self
            .earliest_refresh_at
            .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()));
        Ok(Credentials {
            access_token: self.access_token,
            refresh_token: self
                .refresh_token
                .filter(|t| !t.is_empty())
                .or_else(|| previous.and_then(|c| c.refresh_token.clone())),
            // Only keep an identity token that was verified during authorization.
            id_token: previous.map_or(self.id_token, |c| c.id_token.clone()),
            expires_at: now().saturating_add(self.expires_in),
            refresh_after,
            scopes,
        })
    }
}

async fn token_grant(
    ctx: &Context<'_>,
    fields: &[(&str, &str)],
) -> std::result::Result<TokenGrant, GrantError> {
    let response = ctx
        .http
        .post(&ctx.endpoints.token_url)
        .timeout(AUTH_REQUEST_TIMEOUT)
        .form(fields)
        .send()
        .await
        .map_err(|e| GrantError {
            code: None,
            error: http::transport(ID, e),
        })?;
    if response.status() != StatusCode::OK {
        let status = response.status();
        let body = http::read_limited(ID, response, 64 * 1024)
            .await
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or_default();
        let error = http::status_error(ID, status, &body, None, None, &[]);
        let code = match &error {
            Error::Http { code, .. } => code.clone(),
            _ => body.get("error").and_then(Value::as_str).map(str::to_owned),
        };
        return Err(GrantError { code, error });
    }
    let bytes = http::read_limited(ID, response, 256 * 1024)
        .await
        .map_err(|error| GrantError { code: None, error })?;
    serde_json::from_slice(&bytes)
        .map_err(|_| GrantError::local("ChatGPT returned an invalid OAuth token response"))
}

/// Interactive browser sign-in. Binds a loopback port, opens the authorization URL and
/// waits for the redirect.
pub(super) async fn sign_in(
    ctx: &Context<'_>,
    host_id: &str,
    registration: Option<Registration>,
) -> Result<SignedIn> {
    let mut issued_client = registration.as_ref().map(|saved| saved.client_id.clone());
    for attempt_number in 0..2 {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|_| auth_error("could not open the local sign-in callback"))?;
        let host = listener
            .local_addr()
            .map_err(|_| auth_error("could not determine the local sign-in address"))?
            .to_string();
        let attempt = Attempt {
            state: random_url_token()?,
            nonce: random_url_token()?,
            verifier: random_url_token()?,
            redirect_uri: format!("http://{host}{CALLBACK_PATH}"),
        };
        let url = authorization_url(
            ctx.endpoints,
            ctx.display_name,
            &attempt,
            host_id,
            issued_client.as_deref(),
            registration.as_ref(),
        )?;
        (ctx.opener.0)(url.as_str())
            .map_err(|_| Error::unavailable(ID, "could not open the browser for sign-in"))?;
        let (code, client_id) = match wait_for_callback(
            listener,
            &host,
            &attempt.state,
            issued_client.as_deref(),
            ctx.display_name,
            ctx.callback_timeout,
        )
        .await?
        {
            Callback::Authorized { code, client_id } => (code, client_id),
            Callback::Denied => return Err(auth_error("sign-in was declined or cancelled")),
            Callback::InvalidClient => {
                return Err(auth_error(
                    "sign-in returned an invalid client registration",
                ));
            }
        };
        let grant = token_grant(
            ctx,
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &code),
                ("code_verifier", &attempt.verifier),
                ("redirect_uri", &attempt.redirect_uri),
                ("resource", &ctx.endpoints.resource),
            ],
        )
        .await;
        let grant = match grant {
            Ok(grant) => grant,
            // The registration may have been created for another client id: retry once with it.
            Err(error) if error.code_is("invalid_grant") && attempt_number == 0 => {
                issued_client = Some(client_id);
                continue;
            }
            Err(error) => return Err(error.error),
        };
        let id_token = grant
            .id_token
            .as_deref()
            .ok_or_else(|| Error::protocol(ID, "no identity token returned"))?;
        let metadata = discovery(ctx).await?;
        let response = ctx
            .http
            .get(metadata.jwks_uri)
            .timeout(AUTH_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| http::transport(ID, e))?;
        let jwks: Jwks = serde_json::from_value(http::json(ID, response, 256 * 1024, &[]).await?)
            .map_err(|_| Error::protocol(ID, "invalid identity verification keys"))?;
        let identity = verify_id_token(
            id_token,
            &jwks,
            &ctx.endpoints.issuer,
            &client_id,
            &attempt.nonce,
            now(),
        )?;
        if registration
            .as_ref()
            .is_some_and(|saved| saved.subject != identity.sub)
        {
            return Err(auth_error(
                "signed in to a different account; add it as a new account instead",
            ));
        }
        return Ok(SignedIn {
            client_id,
            subject: identity.sub,
            email: identity.email,
            credentials: grant.credentials(None).map_err(|e| e.error)?,
        });
    }
    Err(auth_error(
        "sign-in could not exchange the authorization code",
    ))
}

/// Rotate the refresh token. The caller must hold the store lock across this call and the
/// subsequent save.
pub(super) async fn refresh(
    ctx: &Context<'_>,
    client_id: &str,
    current: &Credentials,
) -> std::result::Result<Credentials, GrantError> {
    let refresh_token = current
        .refresh_token
        .as_deref()
        .ok_or_else(|| GrantError::local("sign in to ChatGPT again to renew this session"))?;
    token_grant(
        ctx,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
            ("resource", &ctx.endpoints.resource),
        ],
    )
    .await?
    .credentials(Some(current))
}

/// Revoke a refresh token remotely. Bounded retries on server errors (revocation is idempotent).
pub(super) async fn revoke(ctx: &Context<'_>, client_id: &str, refresh_token: &str) -> Result<()> {
    let endpoint = discovery(ctx).await?.revocation_endpoint;
    for attempt in 0..3 {
        let result = ctx
            .http
            .post(&endpoint)
            .timeout(AUTH_REQUEST_TIMEOUT)
            .form(&[
                ("token", refresh_token),
                ("token_type_hint", "refresh_token"),
                ("client_id", client_id),
            ])
            .send()
            .await;
        match result {
            Ok(response) if response.status() == StatusCode::OK => return Ok(()),
            Ok(response) if !response.status().is_server_error() => break,
            _ if attempt < 2 => tokio::time::sleep(Duration::from_millis(250 << attempt)).await,
            _ => break,
        }
    }
    Err(Error::Http {
        provider: ID,
        status: 0,
        code: None,
        message: "remote sign-out was not confirmed".into(),
        request_id: None,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const ISSUER: &str = "https://auth.openai.com";

    fn test_attempt() -> Attempt {
        Attempt {
            state: "expected-state".into(),
            nonce: "expected-nonce".into(),
            verifier: "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into(),
            redirect_uri: "http://127.0.0.1:1455/auth/callback".into(),
        }
    }

    #[test]
    fn uses_the_configured_app_identity_and_pkce_for_dynamic_registration() {
        let endpoints = Endpoints::default();
        let host = "urn:uuid:37a6b7f3-0447-49eb-b76f-4e029008eba5";
        let attempt = test_attempt();
        let url = authorization_url(&endpoints, "My App", &attempt, host, None, None).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["client_id"], "dynamic_agent_client");
        assert_eq!(query["agent_name_hint"], "My App");
        assert_eq!(query["ext_agent_host_id"], host);
        assert_eq!(query["redirect_uri"], attempt.redirect_uri);
        assert_eq!(query["nonce"], attempt.nonce);
        assert_eq!(
            query["code_challenge"],
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert!(
            query["scope"]
                .split_whitespace()
                .any(|s| s == "chatgpt.tokens.use.direct")
        );
        let url = authorization_url(&endpoints, "My App", &attempt, host, Some("oaiapp_x"), None)
            .unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["client_id"], "oaiapp_x");
        assert!(!query.contains_key("agent_name_hint"));
    }

    #[test]
    fn validates_callback_state_before_accepting_the_issued_client() {
        let callback = |target, client| callback_outcome(target, "state", client);
        assert!(callback("/auth/callback?error=access_denied&state=other", None).is_none());
        assert!(callback("/auth/callback?code=x&state=state&state=state", None).is_none());
        assert!(matches!(
            callback("/auth/callback?state=state&error=access_denied", None),
            Some(Callback::Denied)
        ));
        assert!(matches!(
            callback(
                "/auth/callback?code=x&state=state&client_id=dynamic_agent_client",
                None
            ),
            Some(Callback::InvalidClient)
        ));
        assert!(matches!(
            callback(
                "/auth/callback?code=x&state=state&client_id=oaiapp_other",
                Some("oaiapp_mine")
            ),
            Some(Callback::InvalidClient)
        ));
        assert!(
            matches!(callback("/auth/callback?code=x%2By&state=state&client_id=oaiapp_mine", None),
            Some(Callback::Authorized { code, client_id }) if code == "x+y" && client_id == "oaiapp_mine")
        );
        assert!(
            matches!(callback("/auth/callback?code=x&state=state", Some("oaiapp_mine")),
            Some(Callback::Authorized { client_id, .. }) if client_id == "oaiapp_mine")
        );
        assert!(callback("/other?code=x&state=state&client_id=oaiapp_mine", None).is_none());
    }

    #[tokio::test]
    async fn loopback_callback_reads_a_browser_request_and_rejects_foreign_hosts() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let host = listener.local_addr().unwrap();
        let host_header = host.to_string();
        let browser = async {
            // A request with a wrong Host header is answered 400 and ignored.
            let mut bad = TcpStream::connect(host).await.unwrap();
            bad.write_all(b"GET /auth/callback?code=evil&state=state&client_id=oaiapp_mine HTTP/1.1\r\nHost: evil.example\r\n\r\n").await.unwrap();
            let mut response = String::new();
            bad.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 400"));
            let mut socket = TcpStream::connect(host).await.unwrap();
            let request = format!(
                "GET /auth/callback?code=test-code&state=state&client_id=oaiapp_mine HTTP/1.1\r\nHost: {host}\r\n\r\n"
            );
            socket.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200 OK"));
            assert!(!response.contains("test-code"));
            assert!(response.contains("Return to My App"));
        };
        let (result, ()) = tokio::join!(
            wait_for_callback(
                listener,
                &host_header,
                "state",
                None,
                "My App",
                Duration::from_secs(10)
            ),
            browser
        );
        assert!(
            matches!(result.unwrap(), Callback::Authorized { client_id, .. } if client_id == "oaiapp_mine")
        );
    }

    #[test]
    fn endpoints_must_share_the_issuer_origin() {
        assert!(same_origin("https://auth.openai.com/jwks", ISSUER));
        assert!(!same_origin("https://evil.example/jwks", ISSUER));
        assert!(!same_origin("http://auth.openai.com/jwks", ISSUER));
        assert!(!same_origin("https://auth.openai.com:8443/jwks", ISSUER));
        assert!(!same_origin("https://u:p@auth.openai.com/jwks", ISSUER));
    }

    // Throwaway test token and public modulus; not a real credential.
    pub(crate) const TEST_JWT: &str = concat!(
        "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3QifQ.",
        "eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsInN1YiI6InRlc3Qtc3ViamVjdCIsImF1ZCI6Im9haWFw",
        "cF9leGFtcGxlIiwibm9uY2UiOiJ0ZXN0LW5vbmNlIiwiZXhwIjoyMDAwMDAwMDAwLCJlbWFpbCI6ImFsaWNlQGV4",
        "YW1wbGUudGVzdCJ9.",
        "DY-sTCDpu1MdmO-UI7B2ETcKkueo_mTCWHNWsM7DN8pzOlIe6DCbg26-IAPty3MELmbR71uH3oBv4f6rxGS5AFX",
        "K6pqXtWNWIRpFKSS08CgWrtZuTp2qYLElkS_0UvIT4QlN0Q_LjdRm0b_R5OTYqLnysoUVmq4jXZhgFu_rUA2e-g",
        "c0eSr4OXNX5gp6WwIMS_p6fXh8H8_xWq4cg0PSTbE4A0W7hoMsIhRRfZFJHb01LyUWe27lWb-NLnaR9IYc1pVXI",
        "8w-KKSoUw0Sarn9e5iMdOIWG0b77ZZ8Mq4t0NYrPjt1JvyLpIxpOROOX9UDxgHuSMp12PIEnJJStlH8xg"
    );

    #[test]
    fn verifies_signed_identity_and_rejects_a_different_audience_nonce_or_expiry() {
        let jwks = Jwks { keys: vec![Jwk {
            kid: "test".into(), kty: "RSA".into(), alg: Some("RS256".into()), purpose: Some("sig".into()),
            n: Some(concat!(
                "wp_XuQVH1nIEmzAsjCY6lxK7OB3E3Q_P2XeS69-JM5p9JC1gBk9EhzaM2Yn5nFHCCbZtWso_KxyULbWeS1xZ9QL",
                "zdw7gxss_36xFvwMfaP8bm6BftuD_7UCzdocoglyNpoReUkHiXZaCsYfy9ytz-uAA0rxQrHjkWGCO5TM_kHENDRpk",
                "R45733z8uabT6LD7-VUN-M7KERxidqLQ4EqZjNyVeaQIxYWzwkGWSqg9cbjGVru21Q1NrbvUNcKYjGZP6EbFulOu",
                "7JBz3P8PKP2fAFfyHENhXp4KgEJGYWh3zjkPHYy9kKfZTQUaPzMmw5AgSn1xECOcdrv_l3gkv6aW3w"
            ).into()),
            e: Some("AQAB".into()),
        }] };
        let jwt = TEST_JWT;
        let identity =
            verify_id_token(jwt, &jwks, ISSUER, "oaiapp_example", "test-nonce", 1).unwrap();
        assert_eq!(identity.sub, "test-subject");
        assert!(verify_id_token(jwt, &jwks, ISSUER, "oaiapp_other", "test-nonce", 1).is_err());
        assert!(verify_id_token(jwt, &jwks, ISSUER, "oaiapp_example", "other-nonce", 1).is_err());
        assert!(
            verify_id_token(
                jwt,
                &jwks,
                "https://other.example",
                "oaiapp_example",
                "test-nonce",
                1
            )
            .is_err()
        );
        assert!(
            verify_id_token(
                jwt,
                &jwks,
                ISSUER,
                "oaiapp_example",
                "test-nonce",
                2_000_000_000
            )
            .is_err()
        );
        let forged = jwt.replace(".DY-", ".AY-");
        assert!(
            verify_id_token(&forged, &jwks, ISSUER, "oaiapp_example", "test-nonce", 1).is_err()
        );
    }

    #[test]
    fn refresh_replaces_rotating_credentials_and_honors_returned_scopes() {
        let grant = |response: &str| serde_json::from_str::<TokenGrant>(response).unwrap();
        let initial = grant(r#"{"access_token":"a","refresh_token":"r","id_token":"i","token_type":"Bearer","expires_in":3600,"scope":"resource.invoke chatgpt.tokens.use.direct"}"#)
            .credentials(None).ok().unwrap();
        assert!(initial.plan_enabled());
        let refreshed = grant(
            r#"{"access_token":"b","refresh_token":"s","token_type":"Bearer","expires_in":3600}"#,
        )
        .credentials(Some(&initial))
        .ok()
        .unwrap();
        assert_eq!(refreshed.refresh_token.as_deref(), Some("s"));
        assert_eq!(refreshed.id_token.as_deref(), Some("i"));
        assert!(refreshed.plan_enabled());
        let revoked = grant(r#"{"access_token":"c","refresh_token":"t","token_type":"Bearer","expires_in":3600,"scope":"openid profile email"}"#)
            .credentials(Some(&refreshed)).ok().unwrap();
        assert!(!revoked.plan_enabled());
        assert!(
            grant(r#"{"access_token":"","token_type":"Bearer","expires_in":3600}"#)
                .credentials(None)
                .is_err()
        );
        assert!(
            grant(r#"{"access_token":"x","token_type":"mac","expires_in":3600}"#)
                .credentials(None)
                .is_err()
        );
    }
}
