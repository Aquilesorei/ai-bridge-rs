//! ChatGPT provider tests: refresh-token rotation under concurrency, SSE framing, error
//! mapping, 401 renewal, subscription checks, a full OAuth sign-in against a mock issuer,
//! revocation and credential isolation between applications.
//!
//! Extended from zamsse `chatgpt/tests.rs`. The test RSA key below was generated for these
//! tests only.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use ring::{
    rand::SystemRandom,
    signature::{RSA_PKCS1_SHA256, RsaKeyPair},
};
use serde_json::json;

use super::*;
use crate::{
    Message, Request,
    credentials::{FileStore, MemoryStore},
    http::testing::{Reply, Server, serve},
};

pub const TEST_KEY_PKCS8_B64: &str = "MIIEvwIBADANBgkqhkiG9w0BAQEFAASCBKkwggSlAgEAAoIBAQCvWOxr1dPNaFBPCybTsuah8qLMEcpGW+p+YyigGN5WMVQOB/+GXz6lZCIdm2C5417xByICFHoYBmImrOfhfO8AgrYvsYD0N4MPowIw8qnEtEIgA2Jvao7NMjX5+pR1fYLjHuPV9Y1aevulrg0zr8zUPSUvB396ZdVCfXEl8dJGLwAzfbRu8EdVJZxtk1pGEacgPwbrKI7wRX/v2b38g9nxwNM3PwaHIc50GpcAcxqWyBYxpRnkXI9tWAJApVHs5Gpa8po5zOxVSW415EoTBHK8y4U7WoV1KuEW3Ck1ocrEOcGn+REqU/xtjzAeRhkol5QZpozhoEtHXgYOK/ayfnb/AgMBAAECggEAAKjWds9elRKz3qA9nKU7HdfSSe81Mg+Ncb1AvV1qlKtp1AWurdw02Z1nTXI0qm5TAJgUxio6jVWUz+1tj9kO8xMKyWIjCIge65Oi4fk/rzg4WXN5zs55TAdI0bBiF5EJyX3nwHnEdtcolCZz8UJThGbYeXVPQvAYHcBoCQsATfhEr3xqX3qSGRln32wNpiUCKmBm6u3zUDf1FCppJsI9LLB7XJ2Wi9H7pKEDXmdVlV2Y7p/co2jwKPn/nra5lhJwe37z7QzXncZLq8OhvH8CEzGOYWlWK05fnZmDIA0Rj9VtDWC7eZtV/7evDvEUozSP/rNdofweYTRKKjDhVqdtPQKBgQDpd/sG9vidOOKZrnRr8PC61l0y/Rkh5Gv5mRdP5w0s1mOZQhE5O3F6BxmnPPJHqUSVYy1+Pxr3CsbOMJM5HGzTeU0JavBGR3kyfHF0O34+4WU2WwfKBCAqVdKD0y0tBF+g+lEPQf37KrWfQZf7FSrIjsuw0CriuHU4s/z2fUKfqwKBgQDARQMVbq3ZL/11KirM5M2EjdYZKvOnB2oXm1BhcgHo5beGtVxeRGOEFRW1sR4tEraaBTRZan/Vv1oPflEi5Cw9HW4VvO2clfQelU33diq8vBt00QnzX9yUgpexQxkbg6EgXN+424zwEdlHg72dAAEZKNuNS1sQ/EyjT8BdpBUB/QKBgQC5BvhwHZ0M5T9Y8pSb0zjFqgv00/duD9yu1HBQR9n+Ne57UIvb4stdHXFsQ/XzayfKiO5OBm81aFoEoSScd3Wb559xHkpMOGrJ4yv7JQc5iGIxQNWcecaQJrIO/XbpHXU4XAmP4QoLW17TVyW+vJjKl7jAaUoDopJsHOEW7FC3vwKBgQCoKzSZSGdSsgD0u98Xu4Bu0khTVxgqHfgTkctqj/dPp60wa+zQnuyUGIUWmEaWkemZKbgyBU6uvGGfb5Kz+/MduWISLV9/OEF/hoPdUEPtNHKnaDdV4aDjXJ4lc1TAlg8WaWVdINtTF6l+PaJZcimDwhLWsPSEFMlLhnPw85VUWQKBgQC3LH1HFgK10o/wMVWt648UUEsJwm9w02rroquQgr1TSGHj7fNOrnsph01tS81qFE6w9UEWEXoVOBNz9HdWuBuFT5b30fGfOoSNBNFjja+NIcy1BJmDBiyxGiLFpBS6kQ5u4UoGNxbayp7X/QgGPqgAkL6ZE4kHJYgnOr4ZYqa29g==";
pub const TEST_KEY_N_B64URL: &str = "r1jsa9XTzWhQTwsm07LmofKizBHKRlvqfmMooBjeVjFUDgf_hl8-pWQiHZtgueNe8QciAhR6GAZiJqzn4XzvAIK2L7GA9DeDD6MCMPKpxLRCIANib2qOzTI1-fqUdX2C4x7j1fWNWnr7pa4NM6_M1D0lLwd_emXVQn1xJfHSRi8AM320bvBHVSWcbZNaRhGnID8G6yiO8EV_79m9_IPZ8cDTNz8GhyHOdBqXAHMalsgWMaUZ5FyPbVgCQKVR7ORqWvKaOczsVUluNeRKEwRyvMuFO1qFdSrhFtwpNaHKxDnBp_kRKlP8bY8wHkYZKJeUGaaM4aBLR14GDiv2sn52_w";

const PLAN: [&str; 2] = ["resource.invoke", "chatgpt.tokens.use.direct"];

fn creds(access: &str, refresh: &str, expires_in: i64, scopes: &[&str]) -> Credentials {
    Credentials {
        access_token: access.into(),
        refresh_token: Some(refresh.into()),
        id_token: None,
        expires_at: (now() as i64 + expires_in) as u64,
        refresh_after: None,
        scopes: scopes.iter().map(|s| (*s).into()).collect(),
    }
}

fn profile(id: &str, credentials: Option<Credentials>) -> Profile {
    Profile {
        id: id.into(),
        client_id: "oaiapp_example".into(),
        subject: format!("sub-{id}"),
        email: Some(format!("{id}@example.test")),
        credentials,
    }
}

async fn seed(store: &Arc<dyn CredentialStore>, app: &str, profiles: Vec<Profile>) {
    let key = format!("{app}.chatgpt");
    let locked = Locked::open(store, &key).await.unwrap();
    let mut data = locked.initialize().await.unwrap();
    data.profiles = profiles;
    locked.save(&data).await.unwrap();
}

fn settings(app: &str, store: Arc<dyn CredentialStore>, url: &str) -> ChatGptSettings {
    let mut s = ChatGptSettings::new(app, "Test App", store);
    s.endpoints = Endpoints::local_test(url);
    s.default_model = Some("gpt-test".into());
    s
}

/// A signed-in provider against a scripted mock server.
async fn signed_in(
    handler: impl Fn(usize, &crate::http::testing::Seen) -> Reply + Send + Sync + 'static,
) -> (ChatGpt, Server, Arc<dyn CredentialStore>) {
    let server = serve(handler).await;
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryStore::new());
    seed(
        &store,
        "app",
        vec![profile(
            "acct",
            Some(creds("access-1", "refresh-1", 3600, &PLAN)),
        )],
    )
    .await;
    let chatgpt = ChatGpt::new(settings("app", store.clone(), &server.url)).unwrap();
    (chatgpt, server, store)
}

fn completed(text: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({"type":"response.completed","response":{"model":"gpt-test","usage":{"input_tokens":4,"output_tokens":5,"total_tokens":9},
        "output":[{"type":"message","phase":"commentary","content":[{"type":"output_text","text":"ignore this"}]},
                  {"type":"message","phase":"final_answer","content":[{"type":"output_text","text":text}]}]}})
    )
}

#[test]
fn model_reasoning_choices_follow_account_metadata_with_documented_fallback() {
    let model = |slug: &str, levels| {
        ModelInfo::from(CatalogModel {
            slug: slug.into(),
            display_name: "T".into(),
            visibility: "list".into(),
            supported_reasoning_levels: levels,
        })
    };
    assert!(
        model("gpt-6-luna", None)
            .reasoning_efforts
            .contains(&ReasoningEffort::None)
    );
    assert!(
        !model("gpt-6.2-sol", None)
            .reasoning_efforts
            .contains(&ReasoningEffort::None)
    );
    let restricted = model(
        "gpt-6-luna",
        Some(vec![
            json!({"effort":"low"}),
            json!("xhigh"),
            json!({"effort":"unsupported"}),
        ]),
    );
    assert_eq!(
        restricted.reasoning_efforts,
        [ReasoningEffort::Low, ReasoningEffort::XHigh]
    );
    assert!(
        model("gpt-6-luna", Some(vec![]))
            .reasoning_efforts
            .is_empty()
    );
    assert!(model("future-model", None).reasoning_efforts.is_empty());
}

#[tokio::test]
async fn concurrent_refreshes_share_one_token_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let stores: [Arc<dyn CredentialStore>; 2] = [
        Arc::new(MemoryStore::new()),
        Arc::new(FileStore::new(dir.path(), "app").unwrap()),
    ];
    for store in stores {
        seed(
            &store,
            "app",
            vec![profile(
                "p",
                Some(creds("old-access", "old-refresh", -10, &PLAN)),
            )],
        )
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let access = || {
            let (store, calls) = (store.clone(), calls.clone());
            async move {
                let locked = Locked::open(&store, "app.chatgpt").await.unwrap();
                refresh_access_token(locked, "p", Some("old-access"), |client_id, current| {
                    let calls = calls.clone();
                    async move {
                        assert_eq!(client_id, "oaiapp_example");
                        assert_eq!(
                            current.refresh_token.as_deref(),
                            Some("old-refresh"),
                            "a spent refresh token must never be reused"
                        );
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        Ok(creds("new-access", "new-refresh", 3600, &PLAN))
                    }
                })
                .await
                .unwrap()
            }
        };
        let (first, second, third) = tokio::join!(access(), access(), access());
        assert_eq!(
            (first.as_str(), second.as_str(), third.as_str()),
            ("new-access", "new-access", "new-access")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let locked = Locked::open(&store, "app.chatgpt").await.unwrap();
        let saved = locked.read().await.unwrap().unwrap();
        assert_eq!(
            saved.profiles[0]
                .credentials
                .as_ref()
                .unwrap()
                .refresh_token
                .as_deref(),
            Some("new-refresh")
        );
    }
}

#[tokio::test]
async fn refresh_rejection_signs_the_account_out_and_missing_plan_scope_is_refused() {
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryStore::new());
    seed(
        &store,
        "app",
        vec![
            profile("p", Some(creds("a", "r", -10, &PLAN))),
            profile("noplan", Some(creds("a", "r", 3600, &["openid"]))),
        ],
    )
    .await;
    let locked = Locked::open(&store, "app.chatgpt").await.unwrap();
    let rejected = refresh_access_token(locked, "p", None, |_, _| async {
        Err(auth::GrantError {
            code: Some("invalid_grant".into()),
            error: Error::auth(ID, "x"),
        })
    })
    .await;
    assert!(matches!(rejected, Err(Error::Auth { .. })));
    let locked = Locked::open(&store, "app.chatgpt").await.unwrap();
    let data = locked.read().await.unwrap().unwrap();
    assert!(
        data.profiles[0].credentials.is_none(),
        "revoked grant must clear local tokens"
    );
    let refresh_called = AtomicUsize::new(0);
    let denied = refresh_access_token(locked, "noplan", None, |_, _| async {
        refresh_called.fetch_add(1, Ordering::SeqCst);
        unreachable!()
    })
    .await;
    assert!(matches!(denied, Err(Error::Auth { message, .. }) if message.contains("plan usage")));
    assert_eq!(refresh_called.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn generates_with_the_documented_responses_request_and_ignores_commentary() {
    let (chatgpt, server, _) = signed_in(|_, _| {
        Reply::sse(&format!(
            "data: {}\n\n{}",
            json!({"type":"response.output_text.delta","delta":"intermediate"}),
            completed("{\"ok\":true}")
        ))
    })
    .await;
    let request = Request::conversation(vec![
        Message::user("a"),
        Message::assistant("b"),
        Message::user("Check this"),
    ])
    .system("sys")
    .reasoning(ReasoningEffort::Low)
    .schema(json!({"type":"OBJECT","properties":{"passed":{"type":"BOOLEAN"}}}));
    let response = chatgpt.generate(&request).await.unwrap();
    assert_eq!(response.text, "{\"ok\":true}");
    assert_eq!(response.usage.unwrap().total_tokens, Some(9));
    let seen = server.seen.lock().unwrap()[0].clone();
    assert_eq!(seen.request_line, "POST /v1/responses HTTP/1.1");
    assert_eq!(seen.header("authorization"), Some("Bearer access-1"));
    let body = seen.json();
    assert_eq!(
        (&body["store"], &body["stream"], &body["instructions"]),
        (&json!(false), &json!(true), &json!("sys"))
    );
    assert_eq!(
        body["input"][2],
        json!({"role":"user","content":"Check this"})
    );
    assert_eq!(body["reasoning"], json!({"effort":"low"}));
    assert_eq!(
        body["text"]["format"]["schema"],
        json!({"type":"object","properties":{"passed":{"type":"boolean"}},"required":["passed"],"additionalProperties":false})
    );
    assert!(body.get("max_output_tokens").is_none() && body.get("temperature").is_none());
    // Options this endpoint cannot honor are refused up front by the client layer.
    let caps = chatgpt.capabilities();
    assert!(
        caps.check(ID, &Request::new("x").temperature(0.1), false)
            .is_err()
    );
    assert!(
        caps.check(ID, &Request::new("x").max_output_tokens(5), false)
            .is_err()
    );
}

#[tokio::test]
async fn streams_only_final_answer_text_across_split_utf8_and_crlf() {
    let events = format!(
        ": keepalive\r\n\r\ndata: {}\r\n\r\ndata: {}\r\n\r\ndata: {}\r\n\r\ndata: {}\r\n\r\n{}",
        json!({"type":"response.output_item.added","item":{"id":"pre","type":"message","role":"assistant","phase":"commentary"}}),
        json!({"type":"response.output_text.delta","item_id":"pre","delta":"Working on it."}),
        json!({"type":"response.output_item.added","item":{"id":"final","type":"message","role":"assistant","phase":"final_answer"}}),
        json!({"type":"response.output_text.delta","item_id":"final","delta":"The café. "}),
        completed("The café. ")
    );
    let (chatgpt, _server, _) = signed_in(move |_, _| Reply::sse(&events)).await;
    let mut received = Vec::new();
    let mut sink = |d: &str| received.push(d.to_owned());
    let response = chatgpt.stream(&Request::new("x"), &mut sink).await.unwrap();
    assert_eq!(received, ["The café. "]);
    assert_eq!(response.text, "The café. ");
}

#[tokio::test]
async fn interrupted_malformed_failed_refused_and_empty_streams_are_distinct_errors() {
    let delta = format!(
        "data: {}\n\n",
        json!({"type":"response.output_text.delta","delta":"intermediate"})
    );
    let failed = |code: &str| {
        format!(
            "data: {}\n\n",
            json!({"type":"response.failed","response":{"error":{"code":code}}})
        )
    };
    let streams = [
        delta.clone(),
        "data: {oops\n\n".to_owned(),
        failed("subscription_sharing_usage_limit_exceeded"),
        failed("chatpass_v2_scope_not_authorized"),
        format!(
            "data: {}\n\n",
            json!({"type":"response.completed","response":{"output":[{"type":"message","content":[{"type":"refusal","refusal":"no"}]}]}})
        ),
        format!(
            "data: {}\n\n",
            json!({"type":"response.completed","response":{"output":[]}})
        ),
        format!(
            "data: {}\n\n",
            json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}})
        ),
    ];
    let streams = Arc::new(streams);
    let shared = streams.clone();
    let (chatgpt, _server, _) = signed_in(move |n, _| Reply::sse(&shared[n])).await;
    let mut results = Vec::new();
    for _ in 0..streams.len() {
        results.push(chatgpt.generate(&Request::new("x")).await.unwrap_err());
    }
    assert!(
        matches!(&results[0], Error::Protocol { message, .. } if message.contains("before it completed"))
    );
    assert!(matches!(&results[1], Error::Protocol { .. }));
    assert!(matches!(&results[2], Error::QuotaExceeded { .. }));
    assert!(matches!(&results[3], Error::Auth { .. }));
    assert!(matches!(&results[4], Error::Refused { .. }));
    assert!(matches!(&results[5], Error::Protocol { .. }));
    assert!(
        matches!(&results[6], Error::Protocol { message, .. } if message.contains("max_output_tokens"))
    );
}

#[tokio::test]
async fn a_rejected_token_is_renewed_once_and_the_request_resent() {
    let (chatgpt, server, store) = signed_in(|n, seen| match (n, seen.request_line.as_str()) {
        (0, _) => Reply::json(401, json!({"error":{"code":"invalid_token"}})),
        (1, line) if line.contains("/token") => {
            assert!(seen.body.contains("grant_type=refresh_token") && seen.body.contains("refresh_token=refresh-1"), "{}", seen.body);
            Reply::json(200, json!({"access_token":"access-2","refresh_token":"refresh-2","token_type":"Bearer","expires_in":3600}))
        }
        _ => Reply::sse(&completed("done")),
    })
    .await;
    assert_eq!(
        chatgpt.generate(&Request::new("x")).await.unwrap().text,
        "done"
    );
    let seen = server.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[2].header("authorization"), Some("Bearer access-2"));
    let locked = Locked::open(&store, "app.chatgpt").await.unwrap();
    let saved = locked.read().await.unwrap().unwrap();
    let saved = saved.profiles[0].credentials.as_ref().unwrap();
    assert_eq!(
        (saved.access_token.as_str(), saved.refresh_token.as_deref()),
        ("access-2", Some("refresh-2"))
    );
    assert!(
        saved.plan_enabled(),
        "scopes survive a refresh response without a scope field"
    );
}

#[tokio::test]
async fn subscription_authorization_is_checked_before_any_request() {
    let server = serve(|_, _| Reply::sse(&completed("x"))).await;
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryStore::new());
    seed(
        &store,
        "app",
        vec![profile(
            "acct",
            Some(creds("a", "r", 3600, &["openid", "profile"])),
        )],
    )
    .await;
    let chatgpt = ChatGpt::new(settings("app", store, &server.url)).unwrap();
    assert!(matches!(
        chatgpt.generate(&Request::new("x")).await,
        Err(Error::Auth { .. })
    ));
    assert!(
        server.seen.lock().unwrap().is_empty(),
        "no request, in particular no API-key fallback, may be sent"
    );
    assert!(
        matches!(chatgpt.availability().await, Availability::Unavailable { reason } if reason.contains("plan usage"))
    );
}

#[tokio::test]
async fn account_selection_is_explicit_when_several_accounts_exist() {
    let server = serve(|_, _| Reply::sse(&completed("x"))).await;
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryStore::new());
    seed(
        &store,
        "app",
        vec![
            profile("one", Some(creds("tok-one", "r", 3600, &PLAN))),
            profile("two", Some(creds("tok-two", "r", 3600, &PLAN))),
        ],
    )
    .await;
    let chatgpt = ChatGpt::new(settings("app", store, &server.url)).unwrap();
    assert!(matches!(
        chatgpt.generate(&Request::new("x")).await,
        Err(Error::InvalidRequest(_))
    ));
    assert!(chatgpt.select_account("nope").await.is_err());
    chatgpt.select_account("two").await.unwrap();
    chatgpt.generate(&Request::new("x")).await.unwrap();
    assert_eq!(
        server.seen.lock().unwrap()[0].header("authorization"),
        Some("Bearer tok-two")
    );
    assert_eq!(chatgpt.accounts().await.unwrap().len(), 2);
}

#[tokio::test]
async fn lists_visible_models_with_reasoning_levels() {
    let (chatgpt, server, _) = signed_in(|_, _| Reply::json(200, json!({"models":[
        {"slug":"gpt-6-luna","display_name":"Luna","visibility":"list"},
        {"slug":"hidden","display_name":"Hidden","visibility":"hide"},
        {"slug":"other","display_name":"Other","visibility":"list","supported_reasoning_levels":[{"effort":"low"}]}]}))).await;
    let models = chatgpt.models().await.unwrap();
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["gpt-6-luna", "other"]
    );
    assert_eq!(models[1].reasoning_efforts, [ReasoningEffort::Low]);
    assert!(
        server.seen.lock().unwrap()[0]
            .request_line
            .starts_with("GET /v1/models")
    );
}

#[tokio::test]
async fn applications_cannot_see_each_others_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let store_a: Arc<dyn CredentialStore> = Arc::new(FileStore::new(dir.path(), "app-a").unwrap());
    let store_b: Arc<dyn CredentialStore> = Arc::new(FileStore::new(dir.path(), "app-b").unwrap());
    seed(
        &store_a,
        "app-a",
        vec![profile("alice", Some(creds("a", "r", 3600, &PLAN)))],
    )
    .await;
    let a = ChatGpt::new(settings("app-a", store_a.clone(), "http://127.0.0.1:1")).unwrap();
    let b = ChatGpt::new(settings("app-b", store_b, "http://127.0.0.1:1")).unwrap();
    assert_eq!(a.accounts().await.unwrap().len(), 1);
    assert!(b.accounts().await.unwrap().is_empty());
    assert!(!b.availability().await.is_available());
    assert!(matches!(
        b.generate(&Request::new("x")).await,
        Err(Error::Auth { .. })
    ));
    // Even with a shared store, the key embeds the application id.
    let shared = ChatGpt::new(settings("app-b", store_a, "http://127.0.0.1:1")).unwrap();
    assert!(shared.accounts().await.unwrap().is_empty());
    // Settings are validated.
    let bad = |app: &str, name: &str| {
        ChatGpt::new(ChatGptSettings::new(
            app,
            name,
            Arc::new(MemoryStore::new()),
        ))
    };
    assert!(
        bad("../x", "n").is_err()
            && bad("", "n").is_err()
            && bad("a", "bad\nname").is_err()
            && bad("a", " ").is_err()
    );
}

// ---- full OAuth flow against a mock issuer ----

fn sign_jwt(claims: serde_json::Value) -> String {
    let pair = RsaKeyPair::from_pkcs8(&STANDARD.decode(TEST_KEY_PKCS8_B64).unwrap()).unwrap();
    let header = URL_SAFE_NO_PAD.encode(json!({"alg":"RS256","kid":"k1"}).to_string());
    let body = URL_SAFE_NO_PAD.encode(claims.to_string());
    let signed = format!("{header}.{body}");
    let mut signature = vec![0; pair.public().modulus_len()];
    pair.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signed.as_bytes(),
        &mut signature,
    )
    .unwrap();
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))
}

#[derive(Default)]
struct Flow {
    nonce: Mutex<String>,
    issuer: Mutex<String>,
    subject: Mutex<String>,
    verifier_seen: Mutex<Option<String>>,
    revoked: Mutex<Vec<String>>,
}

async fn issuer(flow: Arc<Flow>) -> Server {
    let handler_flow = flow.clone();
    let server = serve(move |_, seen| {
        let base = handler_flow.issuer.lock().unwrap().clone();
        let path = seen.request_line.split(' ').nth(1).unwrap_or_default().to_owned();
        match path.as_str() {
            "/.well-known/openid-configuration" => Reply::json(200, json!({"issuer":base,"jwks_uri":format!("{base}/jwks"),"revocation_endpoint":format!("{base}/revoke")})),
            "/jwks" => Reply::json(200, json!({"keys":[{"kid":"k1","kty":"RSA","alg":"RS256","use":"sig","n":TEST_KEY_N_B64URL,"e":"AQAB"}]})),
            "/token" => {
                assert!(seen.body.contains("code_verifier="), "PKCE verifier must be sent: {}", seen.body);
                *handler_flow.verifier_seen.lock().unwrap() = seen.body.split('&').find_map(|p| p.strip_prefix("code_verifier=")).map(str::to_owned);
                let id_token = sign_jwt(json!({"iss":base,"sub":handler_flow.subject.lock().unwrap().clone(),"aud":"oaiapp_issued","nonce":handler_flow.nonce.lock().unwrap().clone(),
                    "exp":now() + 600,"email":"me@example.test"}));
                Reply::json(200, json!({"access_token":"signed-in-access","refresh_token":"signed-in-refresh","id_token":id_token,"token_type":"Bearer","expires_in":3600,
                    "scope":"openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"}))
            }
            "/revoke" => { handler_flow.revoked.lock().unwrap().push(seen.body.clone()); Reply::raw(200, "text/plain", "") }
            _ => Reply::raw(404, "text/plain", ""),
        }
    })
    .await;
    *flow.issuer.lock().unwrap() = server.url.clone();
    server
}

/// Opener that behaves like a browser: follows the authorization URL to the loopback callback.
fn browser(
    flow: Arc<Flow>,
    outcome: &'static str,
    seen_urls: Arc<Mutex<Vec<String>>>,
) -> UrlOpener {
    UrlOpener::new(move |url| {
        seen_urls.lock().unwrap().push(url.to_owned());
        let parsed = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
        let q: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        *flow.nonce.lock().unwrap() = q["nonce"].clone();
        let mut callback = reqwest::Url::parse(&q["redirect_uri"]).unwrap();
        let state = if outcome == "bad-state" {
            "forged".to_owned()
        } else {
            q["state"].clone()
        };
        callback
            .query_pairs_mut()
            .append_pair("state", &state)
            .append_pair("client_id", "oaiapp_issued");
        if outcome == "denied" {
            callback
                .query_pairs_mut()
                .append_pair("error", "access_denied");
        } else {
            callback.query_pairs_mut().append_pair("code", "auth-code");
        }
        tokio::spawn(async move {
            let _ = reqwest::Client::new().get(callback).send().await;
        });
        Ok(())
    })
}

fn flow_provider(url: &str, opener: UrlOpener, store: Arc<dyn CredentialStore>) -> ChatGpt {
    let mut s = settings("flow-app", store, url);
    s.opener = opener;
    s.display_name = "Flow App".into();
    s.sign_in_timeout = Duration::from_secs(3);
    ChatGpt::new(s).unwrap()
}

#[tokio::test]
async fn full_sign_in_verifies_identity_stores_the_session_and_signs_out_with_revocation() {
    let flow = Arc::new(Flow::default());
    *flow.subject.lock().unwrap() = "subject-1".into();
    let server = issuer(flow.clone()).await;
    let urls = Arc::new(Mutex::new(Vec::new()));
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryStore::new());
    let chatgpt = flow_provider(
        &server.url,
        browser(flow.clone(), "ok", urls.clone()),
        store.clone(),
    );

    let account = chatgpt.sign_in(None).await.unwrap();
    assert!(account.signed_in && account.plan_enabled);
    assert_eq!(account.email.as_deref(), Some("me@example.test"));
    let url = reqwest::Url::parse(&urls.lock().unwrap()[0]).unwrap();
    let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(
        q["agent_name_hint"], "Flow App",
        "the application's own identity is presented"
    );
    assert_eq!(q["code_challenge_method"], "S256");
    assert!(q["ext_agent_host_id"].starts_with("urn:uuid:"));
    // The PKCE challenge matches the verifier that reached the token endpoint.
    let verifier = flow.verifier_seen.lock().unwrap().clone().unwrap();
    assert_eq!(
        q["code_challenge"],
        URL_SAFE_NO_PAD.encode(ring::digest::digest(
            &ring::digest::SHA256,
            verifier.as_bytes()
        ))
    );
    assert!(chatgpt.availability().await.is_available());

    // Signing in again as the same identity updates the account instead of adding one.
    chatgpt.sign_in(Some(&account.id)).await.unwrap();
    assert_eq!(chatgpt.accounts().await.unwrap().len(), 1);
    // A different identity cannot hijack a saved account.
    *flow.subject.lock().unwrap() = "someone-else".into();
    assert!(chatgpt.sign_in(Some(&account.id)).await.is_err());

    assert_eq!(
        chatgpt.sign_out(&account.id).await.unwrap(),
        SignOut::Revoked
    );
    assert!(flow.revoked.lock().unwrap()[0].contains("token=signed-in-refresh"));
    let after = chatgpt.accounts().await.unwrap();
    assert!(!after[0].signed_in);
    assert!(!chatgpt.availability().await.is_available());
}

#[tokio::test]
async fn sign_in_rejects_forged_state_denial_and_a_wrong_nonce() {
    let flow = Arc::new(Flow::default());
    *flow.subject.lock().unwrap() = "subject-1".into();
    let server = issuer(flow.clone()).await;
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryStore::new());
    // Forged state: the callback is ignored and sign-in times out without exchanging a code.
    let forged = flow_provider(
        &server.url,
        browser(flow.clone(), "bad-state", Default::default()),
        store.clone(),
    );
    let mut short = forged.0.settings.clone();
    short.sign_in_timeout = Duration::from_millis(600);
    let forged = ChatGpt::new(short).unwrap();
    assert!(forged.sign_in(None).await.is_err());
    assert!(forged.accounts().await.unwrap().is_empty());
    // User denies consent.
    let denied = flow_provider(
        &server.url,
        browser(flow.clone(), "denied", Default::default()),
        store.clone(),
    );
    assert!(
        matches!(denied.sign_in(None).await, Err(Error::Auth { message, .. }) if message.contains("declined"))
    );
    // Identity token carries a different nonce than the one we sent.
    let tampered = UrlOpener::new({
        let inner = browser(flow.clone(), "ok", Default::default());
        let flow = flow.clone();
        move |url| {
            (inner.0)(url)?;
            *flow.nonce.lock().unwrap() = "attacker-nonce".into();
            Ok(())
        }
    });
    let replayed = flow_provider(&server.url, tampered, store);
    assert!(replayed.sign_in(None).await.is_err());
    assert!(replayed.accounts().await.unwrap().is_empty());
}

#[tokio::test]
async fn sign_in_can_be_cancelled_and_is_exclusive() {
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryStore::new());
    let mut s = settings("flow-app", store, "http://127.0.0.1:1");
    s.opener = UrlOpener::new(|_| Ok(()));
    let chatgpt = ChatGpt::new(s).unwrap();
    let first = {
        let c = chatgpt.clone();
        tokio::spawn(async move { c.sign_in(None).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        matches!(chatgpt.sign_in(None).await, Err(Error::Auth { message, .. }) if message.contains("already"))
    );
    chatgpt.cancel_sign_in();
    assert!(matches!(first.await.unwrap(), Err(Error::Cancelled)));
}

#[tokio::test]
async fn sign_out_reports_unconfirmed_revocation_and_still_clears_local_tokens() {
    let server = serve(|_, _| Reply::raw(500, "text/plain", "down")).await;
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryStore::new());
    seed(
        &store,
        "app",
        vec![profile("acct", Some(creds("a", "r", 3600, &PLAN)))],
    )
    .await;
    let chatgpt = ChatGpt::new(settings("app", store, &server.url)).unwrap();
    assert_eq!(chatgpt.sign_out("acct").await.unwrap(), SignOut::LocalOnly);
    assert!(!chatgpt.accounts().await.unwrap()[0].signed_in);
}
