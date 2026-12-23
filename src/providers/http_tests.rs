//! Mock-HTTP-server tests for the key-based and local HTTP providers.

use std::time::Duration;

use serde_json::{Value, json};

use crate::{
    Config, Error, Message, Provider, ReasoningEffort, Request,
    http::testing::{Reply, serve},
};

fn schema() -> Value {
    json!({"type":"object","properties":{"ok":{"type":"boolean"}}})
}

fn completion(text: &str) -> Value {
    json!({"model":"m-1","choices":[{"message":{"content":text},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}})
}

#[cfg(feature = "openai")]
mod openai {
    use super::*;
    use crate::providers::openai::OpenAi;

    fn provider(url: &str) -> OpenAi {
        OpenAi::with_options(
            "sk-test-secret-key",
            url,
            Some("gpt-test"),
            Config::default(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn builds_the_documented_request_and_reports_usage() {
        let server = serve(|_, _| Reply::json(200, completion("{\"ok\":true}"))).await;
        let request = Request::conversation(vec![
            Message::user("a"),
            Message::assistant("b"),
            Message::user("c"),
        ])
        .system("be terse")
        .schema(schema())
        .reasoning(ReasoningEffort::Low)
        .temperature(0.2)
        .max_output_tokens(50);
        let response = provider(&server.url).generate(&request).await.unwrap();
        assert_eq!(response.text, "{\"ok\":true}");
        assert_eq!(response.usage.unwrap().total_tokens, Some(7));
        assert_eq!(response.model.as_deref(), Some("m-1"));
        let seen = server.seen.lock().unwrap()[0].clone();
        assert_eq!(seen.request_line, "POST /chat/completions HTTP/1.1");
        assert_eq!(
            seen.header("authorization"),
            Some("Bearer sk-test-secret-key")
        );
        let body = seen.json();
        assert_eq!(body["model"], "gpt-test");
        assert_eq!(
            body["messages"][0],
            json!({"role":"system","content":"be terse"})
        );
        assert_eq!(body["messages"].as_array().unwrap().len(), 4);
        assert_eq!(body["response_format"]["json_schema"]["strict"], true);
        assert_eq!(
            body["response_format"]["json_schema"]["schema"]["additionalProperties"],
            false
        );
        assert_eq!(body["reasoning_effort"], "low");
        assert_eq!(body["max_completion_tokens"], 50);
        assert!(body.get("stream").is_none());
    }

    #[tokio::test]
    async fn maps_http_failures_to_typed_errors_without_leaking_the_key() {
        let server = serve(|n, _| match n {
            0 => Reply::json(401, json!({"error":{"message":"Incorrect API key provided: sk-test-secret-key","code":"invalid_api_key"}})),
            1 => Reply::json(429, json!({"error":{"message":"slow down","code":"rate_limit_exceeded"}})).header("retry-after", "7"),
            2 => Reply::json(429, json!({"error":{"message":"You exceeded your current quota","code":"insufficient_quota"}})),
            3 => Reply::json(500, json!({"error":{"message":"boom sk-test-secret-key https://u:p@proxy/","code":"server_error"}})).header("x-request-id", "req_1"),
            _ => Reply::raw(502, "text/html", "<html>bad gateway</html>"),
        })
        .await;
        let p = provider(&server.url);
        let request = Request::new("x");
        let error = p.generate(&request).await.unwrap_err();
        assert!(matches!(error, Error::Auth { .. }), "{error}");
        assert!(!error.to_string().contains("sk-test"));
        let error = p.generate(&request).await.unwrap_err();
        assert!(
            matches!(error, Error::RateLimited { retry_after: Some(d), .. } if d == Duration::from_secs(7)),
            "{error}"
        );
        assert!(matches!(
            p.generate(&request).await.unwrap_err(),
            Error::QuotaExceeded { .. }
        ));
        let error = p.generate(&request).await.unwrap_err();
        let text = error.to_string();
        assert!(matches!(error, Error::Http { status: 500, .. }));
        assert!(
            text.contains("req_1") && !text.contains("sk-test") && !text.contains("u:p@"),
            "{text}"
        );
        assert!(matches!(
            p.generate(&request).await.unwrap_err(),
            Error::Http { status: 502, .. }
        ));
    }

    #[tokio::test]
    async fn rejects_refusals_missing_text_and_oversized_responses() {
        let server = serve(|n, _| match n {
            0 => Reply::json(200, json!({"choices":[{"message":{"content":null,"refusal":"no"},"finish_reason":"stop"}]})),
            1 => Reply::json(200, json!({"choices":[]})),
            _ => Reply::json(200, completion(&"x".repeat(5000))),
        })
        .await;
        let mut config = Config::default();
        config.limits.max_response_bytes = 1000;
        let p = OpenAi::with_options("k-k-k-k-k-k", &server.url, Some("m"), config).unwrap();
        assert!(matches!(
            p.generate(&Request::new("x")).await,
            Err(Error::Refused { .. })
        ));
        assert!(matches!(
            p.generate(&Request::new("x")).await,
            Err(Error::Protocol { .. })
        ));
        assert!(matches!(
            p.generate(&Request::new("x")).await,
            Err(Error::TooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn streams_deltas_with_usage_and_rejects_broken_streams() {
        let good = "data: {\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n: keepalive\n\n\
                    data: {\"choices\":[{\"delta\":{\"content\":\"lo \u{e9}\"},\"finish_reason\":\"stop\"}]}\n\n\
                    data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\ndata: [DONE]\n\n";
        let server = serve(move |n, seen| match n {
            0 => {
                assert_eq!(seen.json()["stream"], true);
                Reply::sse(good)
            }
            1 => Reply::sse("data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n"),
            2 => Reply::sse("data: {not json\n\n"),
            _ => Reply::sse(
                "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\ndata: [DONE]\n\n",
            ),
        })
        .await;
        let p = provider(&server.url);
        let mut pieces = Vec::new();
        let mut sink = |d: &str| pieces.push(d.to_owned());
        let response = p.stream(&Request::new("x"), &mut sink).await.unwrap();
        assert_eq!((response.text.as_str(), pieces.len()), ("Hello \u{e9}", 2));
        assert_eq!(response.usage.unwrap().total_tokens, Some(3));
        let mut sink = |_: &str| {};
        assert!(
            matches!(
                p.stream(&Request::new("x"), &mut sink).await,
                Err(Error::Protocol { .. })
            ),
            "early end"
        );
        assert!(
            matches!(
                p.stream(&Request::new("x"), &mut sink).await,
                Err(Error::Protocol { .. })
            ),
            "malformed"
        );
        assert!(
            matches!(
                p.stream(&Request::new("x"), &mut sink).await,
                Err(Error::Protocol { .. })
            ),
            "[DONE] without finish"
        );
    }

    #[tokio::test]
    async fn lists_models_and_validates_base_urls() {
        let server = serve(|_, _| Reply::json(200, json!({"data":[{"id":"b"},{"id":"a"}]}))).await;
        let ids: Vec<_> = provider(&server.url)
            .models()
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, ["a", "b"]);
        assert!(
            OpenAi::with_options("k", "http://example.com/v1", None, Config::default()).is_err()
        );
        assert!(
            OpenAi::with_options(
                "k",
                "https://user:pw@example.com/v1",
                None,
                Config::default()
            )
            .is_err()
        );
        assert!(
            matches!(
                OpenAi::with_options("k", "http://127.0.0.1:9", None, Config::default())
                    .unwrap()
                    .generate(&Request::new("x"))
                    .await,
                Err(Error::InvalidRequest(_))
            ),
            "no model chosen"
        );
        assert!(matches!(
            provider("http://127.0.0.1:9")
                .generate(&Request::new("x").reasoning(ReasoningEffort::Max))
                .await,
            Err(Error::Unsupported { .. })
        ));
    }

    #[tokio::test]
    async fn connection_failure_is_a_retry_safe_network_error() {
        let error = provider("http://127.0.0.1:1")
            .generate(&Request::new("x"))
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::Network { connect: true, .. }) && error.is_retry_safe(),
            "{error}"
        );
    }
}

#[cfg(feature = "openrouter")]
mod openrouter {
    use super::*;
    use crate::providers::openrouter::OpenRouter;

    #[tokio::test]
    async fn free_only_mode_restricts_models_and_prices() {
        let server = serve(|_, _| Reply::json(200, completion("hi"))).await;
        let p =
            OpenRouter::with_options("sk-or-test-key", &server.url, None, true, Config::default())
                .unwrap();
        assert!(matches!(
            p.generate(&Request::new("x").model("openai/gpt-5")).await,
            Err(Error::InvalidRequest(_))
        ));
        assert!(
            server.seen.lock().unwrap().is_empty(),
            "paid model must never reach the network"
        );
        p.generate(
            &Request::new("x")
                .model("meta/llama:free")
                .schema(schema())
                .reasoning(ReasoningEffort::Medium)
                .max_output_tokens(9),
        )
        .await
        .unwrap();
        let body = server.seen.lock().unwrap()[0].json();
        assert_eq!(
            body["provider"]["max_price"],
            json!({"prompt":0,"completion":0,"request":0})
        );
        assert_eq!(body["provider"]["require_parameters"], true);
        assert_eq!(body["reasoning"], json!({"effort":"medium"}));
        assert_eq!(body["max_tokens"], 9);
    }

    #[tokio::test]
    async fn errors_inside_a_200_body_are_surfaced() {
        let server =
            serve(|_, _| Reply::json(200, json!({"error":{"code":429,"message":"free limit"}})))
                .await;
        let p = OpenRouter::with_options(
            "sk-or-test-key",
            &server.url,
            Some("m:free"),
            false,
            Config::default(),
        )
        .unwrap();
        assert!(matches!(
            p.generate(&Request::new("x")).await,
            Err(Error::RateLimited { .. })
        ));
    }

    #[tokio::test]
    async fn streams_through_openrouter_comments() {
        let body = ": OPENROUTER PROCESSING\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let server = serve(move |_, _| Reply::sse(body)).await;
        let p = OpenRouter::with_options(
            "sk-or-test-key",
            &server.url,
            Some("m"),
            false,
            Config::default(),
        )
        .unwrap();
        let mut sink = |_: &str| {};
        assert_eq!(
            p.stream(&Request::new("x"), &mut sink).await.unwrap().text,
            "ok"
        );
    }
}

#[cfg(feature = "gemini")]
mod gemini {
    use super::*;
    use crate::{SecretString, providers::gemini::Gemini};

    fn candidate(text: &str) -> Value {
        json!({"candidates":[{"content":{"parts":[{"thought":true,"text":"hidden"},{"text":text}]},"finishReason":"STOP"}],
               "usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3,"totalTokenCount":5},"modelVersion":"g-1"})
    }

    #[tokio::test]
    async fn builds_requests_with_header_key_system_schema_and_thinking() {
        let server = serve(|_, _| Reply::json(200, candidate("{\"ok\":true}"))).await;
        let p = Gemini::with_options(
            [SecretString::from("gem-key-1")],
            &server.url,
            Some("gemini-3-flash-preview"),
            Config::default(),
        )
        .unwrap();
        let request = Request::new("hi")
            .system("sys")
            .schema(schema())
            .reasoning(ReasoningEffort::None)
            .temperature(0.1);
        let response = p.generate(&request).await.unwrap();
        assert_eq!(
            (response.text.as_str(), response.usage.unwrap().total_tokens),
            ("{\"ok\":true}", Some(5))
        );
        let seen = server.seen.lock().unwrap()[0].clone();
        assert_eq!(
            seen.request_line,
            "POST /models/gemini-3-flash-preview:generateContent HTTP/1.1"
        );
        assert_eq!(seen.header("x-goog-api-key"), Some("gem-key-1"));
        assert!(
            !seen.request_line.contains("gem-key"),
            "the key must not be in the URL"
        );
        let body = seen.json();
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "sys");
        assert_eq!(body["generationConfig"]["responseSchema"]["type"], "OBJECT");
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "minimal"
        );
        assert_eq!(body["contents"][0]["role"], "user");
    }

    #[tokio::test]
    async fn rotates_past_rate_limited_and_invalid_keys() {
        let server = serve(|n, seen| {
            let key = seen.header("x-goog-api-key").unwrap_or_default().to_owned();
            match (n, key.as_str()) {
                (_, "bad-key") => Reply::json(400, json!({"error":{"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"}]}})),
                (_, "busy-key") => Reply::json(429, json!({"error":{"message":"quota"}})).header("retry-after", "60"),
                _ => Reply::json(200, candidate("fine")),
            }
        })
        .await;
        let keys = ["bad-key", "busy-key", "good-key"].map(SecretString::from);
        let p = Gemini::with_options(keys, &server.url, Some("m"), Config::default()).unwrap();
        assert_eq!(p.generate(&Request::new("x")).await.unwrap().text, "fine");
        let used: Vec<_> = server
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.header("x-goog-api-key").unwrap().to_owned())
            .collect();
        assert_eq!(used, ["bad-key", "busy-key", "good-key"]);
        // Dead and cooling keys are not tried again.
        assert_eq!(p.generate(&Request::new("x")).await.unwrap().text, "fine");
        assert_eq!(server.seen.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn single_rate_limited_key_reports_rate_limit() {
        let server = serve(|_, _| {
            Reply::json(429, json!({"error":{"message":"quota"}})).header("retry-after", "3")
        })
        .await;
        let p = Gemini::with_options(
            [SecretString::from("only-key")],
            &server.url,
            Some("m"),
            Config::default(),
        )
        .unwrap();
        assert!(matches!(
            p.generate(&Request::new("x")).await,
            Err(Error::RateLimited {
                retry_after: Some(_),
                ..
            })
        ));
        assert!(matches!(
            p.generate(&Request::new("x")).await,
            Err(Error::RateLimited { .. }) | Err(Error::Unavailable { .. })
        ));
    }

    #[tokio::test]
    async fn streams_filters_thoughts_and_flags_safety_blocks() {
        let events = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"Hidden\"},{\"text\":\"First \"}]}}]}\r\n\r\n\
                      data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"second.\"}]},\"finishReason\":\"STOP\"}]}\r\n\r\n";
        let server = serve(move |n, _| match n {
            0 => Reply::sse(events),
            1 => Reply::sse("data: {\"promptFeedback\":{\"blockReason\":\"SAFETY\"}}\n\n"),
            _ => Reply::sse(
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"cut\"}]}}]}\n\n",
            ),
        })
        .await;
        let p = Gemini::with_options(
            [SecretString::from("k-k-k-k")],
            &server.url,
            Some("m"),
            Config::default(),
        )
        .unwrap();
        let mut pieces = String::new();
        let mut sink = |d: &str| pieces.push_str(d);
        assert_eq!(
            p.stream(&Request::new("x"), &mut sink).await.unwrap().text,
            "First second."
        );
        assert_eq!(pieces, "First second.");
        let mut sink = |_: &str| {};
        assert!(matches!(
            p.stream(&Request::new("x"), &mut sink).await,
            Err(Error::Refused { .. })
        ));
        assert!(matches!(
            p.stream(&Request::new("x"), &mut sink).await,
            Err(Error::Protocol { .. })
        ));
    }

    #[tokio::test]
    async fn lists_generating_models_across_pages() {
        let server = serve(|_, seen| {
            if seen.request_line.contains("pageToken=p2") {
                Reply::json(200, json!({"models":[{"name":"models/z","displayName":"Zed","supportedGenerationMethods":["generateContent"]}]}))
            } else {
                Reply::json(200, json!({"nextPageToken":"p2","models":[
                    {"name":"models/a","displayName":"Alpha","supportedGenerationMethods":["generateContent"]},
                    {"name":"models/embed","supportedGenerationMethods":["embedContent"]}]}))
            }
        })
        .await;
        let p = Gemini::with_options(
            [SecretString::from("k-k-k-k")],
            &server.url,
            None,
            Config::default(),
        )
        .unwrap();
        let ids: Vec<_> = p
            .models()
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, ["a", "z"]);
    }
}

#[cfg(feature = "ollama")]
mod ollama {
    use super::*;
    use crate::providers::ollama::{Ollama, OllamaSettings};

    fn provider(url: &str) -> Ollama {
        Ollama::new(OllamaSettings {
            base_url: url.into(),
            model: Some("llama".into()),
            ..OllamaSettings::default()
        })
        .unwrap()
    }

    fn chat(text: &str) -> Value {
        json!({"model":"llama","message":{"role":"assistant","content":text},"done":true,"done_reason":"stop","prompt_eval_count":5,"eval_count":6})
    }

    #[tokio::test]
    async fn generates_with_schema_options_and_usage() {
        let server = serve(|_, _| Reply::json(200, chat("{\"ok\":true}"))).await;
        let request = Request::new("x")
            .system("sys")
            .schema(schema())
            .temperature(0.5)
            .max_output_tokens(20);
        let response = provider(&server.url).generate(&request).await.unwrap();
        assert_eq!(response.usage.unwrap().total_tokens, Some(11));
        let body = server.seen.lock().unwrap()[0].json();
        assert_eq!(body["stream"], false);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["format"]["additionalProperties"], false);
        assert_eq!(body["options"]["num_predict"], 20);
        assert_eq!(body["options"]["num_ctx"], 4096);
        assert!(body.get("think").is_none());
    }

    #[tokio::test]
    async fn falls_back_to_json_mode_for_servers_that_reject_schema_objects() {
        let server = serve(|n, _| {
            if n == 0 { Reply::json(400, json!({"error":"json: cannot unmarshal object into Go struct field ChatRequest.format of type string"})) } else { Reply::json(200, chat("{}")) }
        })
        .await;
        provider(&server.url)
            .generate(&Request::new("x").schema(schema()))
            .await
            .unwrap();
        let second = server.seen.lock().unwrap()[1].json();
        assert_eq!(second["format"], "json");
        assert!(
            second["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("Return JSON matching this schema")
        );
    }

    #[tokio::test]
    async fn reasoning_follows_model_metadata_and_is_never_silently_ignored() {
        let server = serve(|_, seen| {
            if seen.request_line.contains("/api/show") {
                match seen.json()["model"].as_str() {
                    Some("thinker") => Reply::json(
                        200,
                        json!({"details":{},"capabilities":["completion","thinking"]}),
                    ),
                    _ => Reply::json(200, json!({"details":{},"capabilities":["completion"]})),
                }
            } else {
                Reply::json(200, chat("ok"))
            }
        })
        .await;
        let p = provider(&server.url);
        assert!(matches!(
            p.generate(&Request::new("x").reasoning(ReasoningEffort::High))
                .await,
            Err(Error::Unsupported { .. })
        ));
        p.generate(
            &Request::new("x")
                .model("thinker")
                .reasoning(ReasoningEffort::High),
        )
        .await
        .unwrap();
        p.generate(
            &Request::new("x")
                .model("thinker")
                .reasoning(ReasoningEffort::None),
        )
        .await
        .unwrap();
        let chats: Vec<_> = server
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.request_line.contains("/api/chat"))
            .map(|s| s.json()["think"].clone())
            .collect();
        assert_eq!(chats, [json!(true), json!(false)]);
        assert!(matches!(
            p.generate(&Request::new("x").model("big-cloud")).await,
            Err(Error::InvalidRequest(_))
        ));
    }

    #[tokio::test]
    async fn streams_ndjson_split_across_chunks() {
        let body = "{\"message\":{\"content\":\"He\"},\"done\":false}\n{\"message\":{\"content\":\"llo\"},\"done\":false}\n\n\
                    {\"message\":{\"content\":\"\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":1,\"eval_count\":2}\n";
        let server = serve(move |n, _| match n {
            0 => Reply::raw(200, "application/x-ndjson", body),
            1 => Reply::raw(
                200,
                "application/x-ndjson",
                "{\"message\":{\"content\":\"x\"},\"done\":false}\n",
            ),
            _ => Reply::raw(
                200,
                "application/x-ndjson",
                "{\"error\":\"model crashed\"}\n",
            ),
        })
        .await;
        let p = provider(&server.url);
        let mut pieces = Vec::new();
        let mut sink = |d: &str| pieces.push(d.to_owned());
        let response = p.stream(&Request::new("x"), &mut sink).await.unwrap();
        assert_eq!(
            (
                response.text.as_str(),
                pieces.len(),
                response.usage.unwrap().total_tokens
            ),
            ("Hello", 2, Some(3))
        );
        let mut sink = |_: &str| {};
        assert!(
            matches!(
                p.stream(&Request::new("x"), &mut sink).await,
                Err(Error::Protocol { .. })
            ),
            "disconnect"
        );
        assert!(
            matches!(
                p.stream(&Request::new("x"), &mut sink).await,
                Err(Error::Http { .. })
            ),
            "error record"
        );
    }

    #[tokio::test]
    async fn lists_local_chat_models_and_probes_availability() {
        let server = serve(|_, seen| {
            if seen.request_line.contains("/api/tags") {
                Reply::json(200, json!({"models":[{"name":"llama"},{"name":"x-cloud"},{"name":"embed","capabilities":["embedding"]}]}))
            } else if seen.request_line.contains("/api/ps") {
                Reply::json(200, json!({"models":[{"name":"llama"}]}))
            } else {
                Reply::json(200, json!({"version":"0.9.9"}))
            }
        })
        .await;
        let p = provider(&server.url);
        let models = p.models().await.unwrap();
        assert_eq!(models.len(), 1);
        assert!(models[0].local && models[0].display_name.contains("loaded"));
        assert!(
            matches!(p.availability().await, crate::Availability::Available { detail: Some(d) } if d.contains("0.9.9"))
        );
        assert!(
            !provider("http://127.0.0.1:1")
                .availability()
                .await
                .is_available()
        );
    }
}
