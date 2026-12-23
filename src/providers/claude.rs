//! Claude through the user's own `claude` CLI in non-interactive print mode
//! (`claude -p`), using their existing login. Extracted from zamsse `claude_cli.rs`;
//! generalized with explicit settings, reasoning effort, usage and error classification.
//!
//! Restrictions applied to every call: no tools (`--tools ""`), no session persistence,
//! no slash commands, no user/project settings, an empty scratch working directory and
//! no metered API-key environment variables.

use std::{ffi::OsString, path::PathBuf, time::Duration};

use async_trait::async_trait;
use serde_json::Value;

use super::cli::{self, Spec};
use crate::{
    capabilities::{Billing, Capabilities, Support},
    config::Config,
    error::{Error, Result},
    provider::{Availability, Provider, ProviderId, ReasoningEffort, Request, Response, Usage},
    schema,
};

const ID: ProviderId = ProviderId::Claude;
const DEFAULT_SYSTEM: &str = "You are a text model behind an application. Follow the prompt and reply only with the requested output.";
const MAX_ARG_BYTES: usize = 100 * 1024;

#[derive(Clone, Debug, Default)]
pub struct ClaudeSettings {
    /// Explicit binary path; otherwise `claude` is searched in `PATH` and `~/.local/bin`.
    pub program: Option<PathBuf>,
    pub model: Option<String>,
    /// Keep `ANTHROPIC_API_KEY` & co. in the child environment. **Bills the API key
    /// instead of the subscription.** Off by default.
    pub allow_api_key_env: bool,
    pub config: Config,
}

pub struct Claude {
    settings: ClaudeSettings,
}

impl Claude {
    pub fn new(settings: ClaudeSettings) -> Self {
        Self { settings }
    }

    fn program(&self) -> Result<PathBuf> {
        cli::locate("claude", self.settings.program.as_deref()).ok_or_else(|| {
            Error::unavailable(
                ID,
                "the `claude` command was not found; install Claude Code and sign in with `claude`",
            )
        })
    }

    fn args(&self, request: &Request) -> Result<Vec<OsString>> {
        let system = request.system.as_deref().unwrap_or(DEFAULT_SYSTEM);
        let mut args: Vec<OsString> = [
            "-p",
            "--output-format",
            "json",
            "--tools",
            "",
            "--no-session-persistence",
            "--disable-slash-commands",
            "--setting-sources",
            "",
            "--system-prompt",
        ]
        .map(Into::into)
        .into();
        args.push(system.into());
        if let Some(schema) = &request.schema {
            args.push("--json-schema".into());
            args.push(schema::strict_schema(schema.clone()).to_string().into());
        }
        if args.iter().map(|a| a.len()).max().unwrap_or(0) > MAX_ARG_BYTES {
            return Err(Error::TooLarge {
                what: "CLI argument (system text or schema)",
                limit: MAX_ARG_BYTES,
            });
        }
        if let Some(model) = request
            .model
            .as_ref()
            .or(self.settings.model.as_ref())
            .filter(|m| !m.is_empty())
        {
            args.extend(["--model".into(), model.into()]);
        }
        if let Some(effort) = request.reasoning {
            if matches!(effort, ReasoningEffort::None | ReasoningEffort::Minimal) {
                return Err(Error::Unsupported {
                    provider: ID,
                    capability: "reasoning effort below `low`",
                });
            }
            args.extend(["--effort".into(), effort.as_str().into()]);
        }
        Ok(args)
    }
}

/// `claude -p --output-format json` envelope → response.
fn parse_output(stdout: &str) -> Result<Response> {
    let envelope: Value = serde_json::from_str(stdout.trim())
        .map_err(|_| Error::protocol(ID, "output is not JSON"))?;
    let result = envelope["result"].as_str().unwrap_or_default();
    if envelope["is_error"].as_bool() == Some(true) {
        return Err(cli::classify_failure(ID, result));
    }
    let text = match &envelope["structured_output"] {
        Value::Null if result.is_empty() => return Err(Error::protocol(ID, "answer is empty")),
        Value::Null => result.to_owned(),
        value => value.to_string(),
    };
    let mut response = Response::new(ID, text);
    response.model = envelope["model"].as_str().map(str::to_owned);
    let usage = &envelope["usage"];
    response.usage = Usage::new(
        usage["input_tokens"].as_u64(),
        usage["output_tokens"].as_u64(),
        None,
    );
    Ok(response)
}

#[async_trait]
impl Provider for Claude {
    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            structured_output: Support::Native,
            system_prompt: Support::Native,
            multi_turn: Support::Emulated,
            reasoning_effort: Support::Native,
            token_usage: Support::Native,
            ..Capabilities::none(Billing::Subscription)
        }
    }

    async fn availability(&self) -> Availability {
        let probe = async { cli::version(ID, &self.program()?).await };
        match probe.await {
            Ok(version) => Availability::Available {
                detail: Some(version),
            },
            Err(error) => Availability::Unavailable {
                reason: error.to_string(),
            },
        }
    }

    async fn generate(&self, request: &Request) -> Result<Response> {
        let program = self.program()?;
        let args = self.args(request)?;
        let scratch = tempfile::tempdir().map_err(|_| Error::Process {
            provider: ID,
            message: "no scratch directory".into(),
        })?;
        let output = cli::run(Spec {
            provider: ID,
            program: &program,
            args,
            stdin: request.flatten(false).into_bytes(),
            cwd: scratch.path(),
            keep_metered_env: self.settings.allow_api_key_env,
            max_stdout: self.settings.config.limits.max_response_bytes,
            timeout: request
                .timeout
                .unwrap_or(self.settings.config.timeouts.request + Duration::from_secs(5)),
        })
        .await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.success && stdout.trim().is_empty() {
            return Err(cli::classify_failure(ID, &output.stderr));
        }
        parse_output(&stdout)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::providers::cli::testing::script;
    use serde_json::json;

    #[test]
    fn prefers_structured_output_then_result_and_classifies_errors() {
        let ok = r#"{"is_error":false,"result":"{\"a\":2}","structured_output":{"a":1},"usage":{"input_tokens":3,"output_tokens":4}}"#;
        let response = parse_output(ok).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&response.text).unwrap(),
            json!({"a":1})
        );
        assert_eq!(response.usage.unwrap().total_tokens, Some(7));
        assert_eq!(
            parse_output(r#"{"is_error":false,"result":"hi"}"#)
                .unwrap()
                .text,
            "hi"
        );
        assert!(matches!(
            parse_output(r#"{"is_error":true,"result":"Not logged in · Please run /login"}"#),
            Err(Error::Auth { .. })
        ));
        assert!(matches!(
            parse_output(r#"{"is_error":true,"result":"5-hour usage limit reached"}"#),
            Err(Error::QuotaExceeded { .. })
        ));
        assert!(parse_output("nope").is_err());
    }

    fn mock(dir: &std::path::Path, reply: &str) -> Claude {
        let log = dir.join("log");
        let body = format!(
            "printf '%s\\n' \"$@\" > '{log}.args'\ncat > '{log}.stdin'\npwd > '{log}.cwd'\nenv > '{log}.env'\ncat <<'EOF'\n{reply}\nEOF",
            log = log.display()
        );
        Claude::new(ClaudeSettings {
            program: Some(script(dir, "claude", &body)),
            ..ClaudeSettings::default()
        })
    }

    #[tokio::test]
    async fn runs_restricted_in_scratch_dir_without_metered_env() {
        let dir = tempfile::tempdir().unwrap();
        let claude = mock(
            dir.path(),
            r#"{"is_error":false,"result":"pong","usage":{"input_tokens":1,"output_tokens":2}}"#,
        );
        // Safety: single-threaded access to this variable within this test only.
        unsafe { std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-should-not-leak") };
        let request = Request::conversation(vec![
            crate::provider::Message::user("one"),
            crate::provider::Message::assistant("two"),
            crate::provider::Message::user("three"),
        ])
        .system("be brief")
        .model("sonnet")
        .reasoning(ReasoningEffort::High);
        let response = claude.generate(&request).await.unwrap();
        unsafe { std::env::remove_var("ANTHROPIC_API_KEY") };
        assert_eq!(response.text, "pong");
        let args = std::fs::read_to_string(dir.path().join("log.args")).unwrap();
        for expected in [
            "-p",
            "--tools",
            "--no-session-persistence",
            "--disable-slash-commands",
            "be brief",
            "sonnet",
            "--effort",
            "high",
        ] {
            assert!(
                args.lines().any(|l| l == expected),
                "missing {expected} in {args}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("log.stdin")).unwrap(),
            "User:\none\n\nAssistant:\ntwo\n\nUser:\nthree\n\nAssistant:\n"
        );
        let cwd = std::fs::read_to_string(dir.path().join("log.cwd")).unwrap();
        assert!(
            !cwd.trim().is_empty() && !cwd.contains(dir.path().to_str().unwrap()),
            "scratch cwd expected, got {cwd}"
        );
        assert!(
            !std::fs::read_to_string(dir.path().join("log.env"))
                .unwrap()
                .contains("ANTHROPIC_API_KEY")
        );
    }

    #[tokio::test]
    async fn reports_missing_binary_failures_and_timeouts() {
        let missing = Claude::new(ClaudeSettings {
            program: Some("/nonexistent/claude".into()),
            ..Default::default()
        });
        assert!(matches!(
            missing.generate(&Request::new("x")).await,
            Err(Error::Unavailable { .. })
        ));
        assert!(!missing.availability().await.is_available());
        let dir = tempfile::tempdir().unwrap();
        let failing = Claude::new(ClaudeSettings {
            program: Some(script(
                dir.path(),
                "claude",
                "echo 'Invalid API key' >&2; exit 1",
            )),
            ..Default::default()
        });
        assert!(matches!(
            failing.generate(&Request::new("x")).await,
            Err(Error::Auth { .. })
        ));
        let slow = Claude::new(ClaudeSettings {
            program: Some(script(dir.path(), "slow", "sleep 30")),
            ..Default::default()
        });
        let request = Request::new("x").timeout(Duration::from_millis(200));
        assert!(matches!(
            slow.generate(&request).await,
            Err(Error::Timeout { .. })
        ));
    }

    #[cfg(target_os = "linux")] // inspects /proc
    #[tokio::test]
    async fn cancellation_kills_the_child_process() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let body = format!("echo $$ > '{}'\nexec sleep 60", pid_file.display());
        let program = script(dir.path(), "claude", &body);
        let client = crate::Client::builder()
            .provider(Claude::new(ClaudeSettings {
                program: Some(program),
                ..Default::default()
            }))
            .build();
        let token = crate::CancellationToken::new();
        let trigger = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            trigger.cancel();
        });
        let result = client
            .generate(ProviderId::Claude, &Request::new("x").cancel_token(token))
            .await;
        assert!(matches!(result, Err(Error::Cancelled)));
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .to_owned();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let alive = std::path::Path::new(&format!("/proc/{pid}")).exists();
        assert!(!alive, "child {pid} must be killed on cancellation");
    }

    #[tokio::test]
    async fn oversized_output_is_rejected_and_the_child_killed() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = ClaudeSettings {
            program: Some(script(dir.path(), "claude", "yes x")),
            ..Default::default()
        };
        settings.config.limits.max_response_bytes = 1024;
        assert!(matches!(
            Claude::new(settings).generate(&Request::new("x")).await,
            Err(Error::TooLarge { .. })
        ));
    }
}
