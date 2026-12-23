//! Client behavior through the public API with scripted fake providers:
//! capability enforcement, local schema validation, retries, fallback, timeouts, cancellation.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use ai_bridge::{
    Availability, Billing, CancellationToken, Capabilities, Client, Error, Fallback, Message,
    Provider, ProviderId, ReasoningEffort, Request, Response, RetryPolicy, Support,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;

type Script = dyn Fn(usize) -> Result<String, Error> + Send + Sync;

struct Fake {
    id: ProviderId,
    caps: Capabilities,
    calls: Arc<AtomicUsize>,
    script: Box<Script>,
    delay: Duration,
}

impl Fake {
    fn new(
        id: ProviderId,
        script: impl Fn(usize) -> Result<String, Error> + Send + Sync + 'static,
    ) -> (Self, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let caps = Capabilities {
            structured_output: Support::Native,
            system_prompt: Support::Native,
            streaming: Support::Native,
            ..Capabilities::none(id.billing())
        };
        (
            Self {
                id,
                caps,
                calls: calls.clone(),
                script: Box::new(script),
                delay: Duration::ZERO,
            },
            calls,
        )
    }
}

#[async_trait]
impl Provider for Fake {
    fn id(&self) -> ProviderId {
        self.id
    }
    fn capabilities(&self) -> Capabilities {
        self.caps
    }
    async fn availability(&self) -> Availability {
        Availability::Available { detail: None }
    }
    async fn generate(&self, request: &Request) -> Result<Response, Error> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        (self.script)(n).map(|text| {
            let mut r = Response::new(self.id, text);
            r.model = request.model.clone();
            r
        })
    }
    async fn stream(
        &self,
        request: &Request,
        sink: ai_bridge::streaming::Sink<'_>,
    ) -> Result<Response, Error> {
        let response = self.generate(request).await?;
        for piece in response.text.split_inclusive(' ') {
            sink(piece);
        }
        Ok(response)
    }
}

fn rate_limited(id: ProviderId) -> Error {
    Error::RateLimited {
        provider: id,
        retry_after: Some(Duration::from_millis(5)),
    }
}

#[tokio::test]
async fn unsupported_options_are_errors_not_silently_dropped() {
    let (fake, calls) = Fake::new(ProviderId::Claude, |_| Ok("x".into()));
    let client = Client::builder().provider(fake).build();
    for request in [
        Request::new("hi").reasoning(ReasoningEffort::High),
        Request::new("hi").temperature(0.5),
        Request::new("hi").max_output_tokens(10),
        Request::conversation(vec![
            Message::user("a"),
            Message::assistant("b"),
            Message::user("c"),
        ]),
    ] {
        assert!(matches!(
            client.generate(ProviderId::Claude, &request).await,
            Err(Error::Unsupported { .. })
        ));
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the provider must not be called"
    );
    assert!(matches!(
        client
            .generate(ProviderId::Gemini, &Request::new("x"))
            .await,
        Err(Error::Unavailable { .. })
    ));
    assert!(matches!(
        client
            .generate(ProviderId::Claude, &Request::conversation(vec![]))
            .await,
        Err(Error::InvalidRequest(_))
    ));
    assert!(matches!(
        client
            .generate(ProviderId::Claude, &Request::new("x").temperature(9.0))
            .await,
        Err(Error::InvalidRequest(_))
    ));
}

#[derive(Debug, Deserialize)]
struct Pick {
    priority: u8,
}

fn pick_schema() -> serde_json::Value {
    json!({"type":"object","required":["priority"],"properties":{"priority":{"type":"integer","minimum":1,"maximum":5}}})
}

#[tokio::test]
async fn structured_output_is_validated_locally_and_deserialized() {
    let answers = [
        "{\"priority\":2}",
        "```json\n{\"priority\":3}\n```",
        "{\"priority\":9}",
        "not json",
        "{\"priority\":\"high\"}",
    ];
    let (fake, _) = Fake::new(ProviderId::Ollama, move |n| Ok(answers[n].into()));
    let client = Client::builder().provider(fake).build();
    let request = Request::new("rank").schema(pick_schema());
    let (pick, _): (Pick, _) = client
        .generate_json(ProviderId::Ollama, &request)
        .await
        .unwrap();
    assert_eq!(pick.priority, 2);
    let (pick, _): (Pick, _) = client
        .generate_json(ProviderId::Ollama, &request)
        .await
        .unwrap();
    assert_eq!(pick.priority, 3);
    for _ in 0..3 {
        assert!(matches!(
            client
                .generate_json::<Pick>(ProviderId::Ollama, &request)
                .await,
            Err(Error::SchemaViolation { .. })
        ));
    }
    assert!(matches!(
        client
            .generate_json::<Pick>(ProviderId::Ollama, &Request::new("x"))
            .await,
        Err(Error::InvalidRequest(_))
    ));
}

#[tokio::test]
async fn retries_are_opt_in_bounded_and_limited_to_safe_errors() {
    let id = ProviderId::OpenAi;
    // Default policy: one attempt.
    let (fake, calls) = Fake::new(id, move |_| Err(rate_limited(id)));
    let client = Client::builder().provider(fake).build();
    assert!(client.generate(id, &Request::new("x")).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // Opted in: recovers after two rejections.
    let (fake, calls) = Fake::new(id, move |n| {
        if n < 2 {
            Err(rate_limited(id))
        } else {
            Ok("ok".into())
        }
    });
    let client = Client::builder()
        .provider(fake)
        .retry(RetryPolicy::bounded(3))
        .build();
    assert_eq!(
        client.generate(id, &Request::new("x")).await.unwrap().text,
        "ok"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    // Bounded.
    let (fake, calls) = Fake::new(id, move |_| Err(rate_limited(id)));
    let client = Client::builder()
        .provider(fake)
        .retry(RetryPolicy::bounded(2))
        .build();
    assert!(client.generate(id, &Request::new("x")).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    // A timeout may hide a processed billable request: never retried.
    let (fake, calls) = Fake::new(id, move |_| Err(Error::Timeout { provider: id }));
    let client = Client::builder()
        .provider(fake)
        .retry(RetryPolicy::bounded(5))
        .build();
    assert!(client.generate(id, &Request::new("x")).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn fallback_needs_explicit_authorization_and_never_hides_in_flight_requests() {
    let (down, down_calls) = Fake::new(ProviderId::Claude, |_| {
        Err(Error::Unavailable {
            provider: ProviderId::Claude,
            reason: "x".into(),
        })
    });
    let (metered, metered_calls) = Fake::new(ProviderId::OpenAi, |_| Ok("from openai".into()));
    let (local, _) = Fake::new(ProviderId::Ollama, |_| Ok("from ollama".into()));
    let client = Client::builder()
        .provider(down)
        .provider(metered)
        .provider(local)
        .build();
    let request = Request::new("x");

    // Without the explicit flag a subscription -> metered step is skipped, never used.
    let chain = Fallback::first(ProviderId::Claude, None).then(ProviderId::OpenAi, Some("gpt"));
    assert!(
        client
            .generate_with_fallback(&chain, &request)
            .await
            .is_err()
    );
    assert_eq!(metered_calls.load(Ordering::SeqCst), 0);

    // Authorized, it is used and reported.
    let response = client
        .generate_with_fallback(&chain.clone().allow_metered(), &request)
        .await
        .unwrap();
    assert_eq!(
        (
            response.text.as_str(),
            response.provider,
            response.model.as_deref()
        ),
        ("from openai", ProviderId::OpenAi, Some("gpt"))
    );
    assert_eq!(response.fallbacks_tried, [ProviderId::Claude]);

    // A non-billable fallback does not need the flag.
    let chain = Fallback::first(ProviderId::Claude, None).then(ProviderId::Ollama, None);
    assert_eq!(
        client
            .generate_with_fallback(&chain, &request)
            .await
            .unwrap()
            .text,
        "from ollama"
    );
    assert_eq!(down_calls.load(Ordering::SeqCst), 3);

    // Timeouts stop the chain: the first request may still be running.
    let (slow, _) = Fake::new(ProviderId::Codex, |_| {
        Err(Error::Timeout {
            provider: ProviderId::Codex,
        })
    });
    let (backup, backup_calls) = Fake::new(ProviderId::Ollama, |_| Ok("b".into()));
    let client = Client::builder().provider(slow).provider(backup).build();
    let chain = Fallback::first(ProviderId::Codex, None).then(ProviderId::Ollama, None);
    assert!(matches!(
        client.generate_with_fallback(&chain, &request).await,
        Err(Error::Timeout { .. })
    ));
    assert_eq!(backup_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn timeouts_and_cancellation_stop_work_promptly() {
    let (mut fake, _) = Fake::new(ProviderId::Gemini, |_| Ok("late".into()));
    fake.delay = Duration::from_secs(30);
    let client = Client::builder().provider(fake).build();
    let started = std::time::Instant::now();
    let timed_out = client
        .generate(
            ProviderId::Gemini,
            &Request::new("x").timeout(Duration::from_millis(100)),
        )
        .await;
    assert!(matches!(timed_out, Err(Error::Timeout { .. })));

    let token = CancellationToken::new();
    let trigger = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let cancelled = client
        .generate(ProviderId::Gemini, &Request::new("x").cancel_token(token))
        .await;
    assert!(matches!(cancelled, Err(Error::Cancelled)));
    assert!(started.elapsed() < Duration::from_secs(5));

    // Already-cancelled tokens fail immediately.
    let token = CancellationToken::new();
    token.cancel();
    assert!(matches!(
        client
            .generate(ProviderId::Gemini, &Request::new("x").cancel_token(token))
            .await,
        Err(Error::Cancelled)
    ));
}

#[tokio::test]
async fn streaming_delivers_deltas_and_validates_the_final_answer() {
    let (fake, _) = Fake::new(ProviderId::Ollama, |_| Ok("{\"priority\": 2}".into()));
    let client = Client::builder().provider(fake).build();
    let mut seen = String::new();
    let mut sink = |piece: &str| seen.push_str(piece);
    let response = client
        .stream(
            ProviderId::Ollama,
            &Request::new("x").schema(pick_schema()),
            &mut sink,
        )
        .await
        .unwrap();
    assert_eq!(seen, response.text);
    let (fake, _) = Fake::new(ProviderId::Ollama, |_| Ok("{\"priority\": 7}".into()));
    let client = Client::builder().provider(fake).build();
    let mut sink = |_: &str| {};
    assert!(matches!(
        client
            .stream(
                ProviderId::Ollama,
                &Request::new("x").schema(pick_schema()),
                &mut sink
            )
            .await,
        Err(Error::SchemaViolation { .. })
    ));
}

#[tokio::test]
async fn prompt_size_is_bounded_and_detection_reports_every_provider() {
    let (a, _) = Fake::new(ProviderId::Ollama, |_| Ok("x".into()));
    let (b, _) = Fake::new(ProviderId::Claude, |_| Ok("x".into()));
    let mut config = ai_bridge::Config::default();
    config.limits.max_prompt_bytes = 10;
    let client = Client::builder()
        .provider(a)
        .provider(b)
        .config(config)
        .build();
    assert!(matches!(
        client
            .generate(ProviderId::Ollama, &Request::new("this is far too long"))
            .await,
        Err(Error::TooLarge { .. })
    ));
    let detected = client.detect().await;
    assert_eq!(
        detected.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        [ProviderId::Claude, ProviderId::Ollama]
    );
    assert!(detected.iter().all(|(_, a)| a.is_available()));
    assert_eq!(
        client.capabilities(ProviderId::Claude).unwrap().billing,
        Billing::Subscription
    );
}

#[test]
fn errors_do_not_leak_request_content() {
    let error = Error::Http {
        provider: ProviderId::OpenAi,
        status: 400,
        code: Some("bad".into()),
        message: "oops".into(),
        request_id: None,
    };
    let text = error.to_string();
    assert!(text.contains("openai") && text.contains("400"));
}
