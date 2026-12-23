//! Codex through `codex exec`, the CLI's non-interactive mode. New implementation
//! (zamsse has no Codex integration), following the Claude CLI design.
//!
//! Restrictions applied to every call: read-only sandbox, ephemeral session, scratch
//! working directory outside any repository, stdin prompt (no shell), no metered API-key
//! environment variables. The final message is read from `--output-last-message`.

use std::{ffi::OsString, path::PathBuf, time::Duration};

use async_trait::async_trait;

use super::cli::{self, Spec};
use crate::{
    capabilities::{Billing, Capabilities, Support},
    config::Config,
    error::{Error, Result},
    provider::{Availability, Provider, ProviderId, ReasoningEffort, Request, Response},
    schema,
};

const ID: ProviderId = ProviderId::Codex;

#[derive(Clone, Debug, Default)]
pub struct CodexSettings {
    pub program: Option<PathBuf>,
    pub model: Option<String>,
    /// Keep `OPENAI_API_KEY` / `CODEX_API_KEY`. **Bills the API key.** Off by default.
    pub allow_api_key_env: bool,
    pub config: Config,
}

pub struct Codex {
    settings: CodexSettings,
}

impl Codex {
    pub fn new(settings: CodexSettings) -> Self {
        Self { settings }
    }

    fn program(&self) -> Result<PathBuf> {
        cli::locate("codex", self.settings.program.as_deref())
            .ok_or_else(|| Error::unavailable(ID, "the `codex` command was not found; install Codex CLI and sign in with `codex login`"))
    }
}

#[async_trait]
impl Provider for Codex {
    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            structured_output: Support::Native,
            // No system-prompt flag: instructions are placed at the top of the prompt.
            system_prompt: Support::Emulated,
            multi_turn: Support::Emulated,
            reasoning_effort: Support::Native,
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
        let scratch = tempfile::tempdir().map_err(|_| Error::Process {
            provider: ID,
            message: "no scratch directory".into(),
        })?;
        let last = scratch.path().join("last-message.txt");
        let mut args: Vec<OsString> = [
            "exec",
            "--sandbox",
            "read-only",
            "--skip-git-repo-check",
            "--ephemeral",
            "--color",
            "never",
            "-C",
        ]
        .map(Into::into)
        .into();
        args.push(scratch.path().into());
        args.extend(["-o".into(), last.clone().into()]);
        if let Some(schema) = &request.schema {
            let path = scratch.path().join("schema.json");
            std::fs::write(&path, schema::strict_schema(schema.clone()).to_string()).map_err(
                |_| Error::Process {
                    provider: ID,
                    message: "could not write the schema file".into(),
                },
            )?;
            args.extend(["--output-schema".into(), path.into()]);
        }
        if let Some(model) = request
            .model
            .as_ref()
            .or(self.settings.model.as_ref())
            .filter(|m| !m.is_empty())
        {
            args.extend(["-m".into(), model.into()]);
        }
        if let Some(effort) = request.reasoning {
            if matches!(effort, ReasoningEffort::None | ReasoningEffort::Max) {
                return Err(Error::Unsupported {
                    provider: ID,
                    capability: "reasoning effort `none` or `max`",
                });
            }
            args.extend([
                "-c".into(),
                format!("model_reasoning_effort=\"{}\"", effort.as_str()).into(),
            ]);
        }
        args.push("-".into());
        let limit = self.settings.config.limits.max_response_bytes;
        let output = cli::run(Spec {
            provider: ID,
            program: &program,
            args,
            stdin: request.flatten(true).into_bytes(),
            cwd: scratch.path(),
            keep_metered_env: self.settings.allow_api_key_env,
            max_stdout: limit,
            timeout: request
                .timeout
                .unwrap_or(self.settings.config.timeouts.request + Duration::from_secs(5)),
        })
        .await?;
        if !output.success {
            return Err(cli::classify_failure(ID, &output.stderr));
        }
        let metadata = tokio::fs::metadata(&last)
            .await
            .map_err(|_| Error::protocol(ID, "no final message was written"))?;
        if metadata.len() > limit as u64 {
            return Err(Error::TooLarge {
                what: "response",
                limit,
            });
        }
        let text = tokio::fs::read_to_string(&last)
            .await
            .map_err(|_| Error::protocol(ID, "final message is unreadable"))?;
        if text.trim().is_empty() {
            return Err(Error::protocol(ID, "answer is empty"));
        }
        Ok(Response::new(ID, text.trim().to_owned()))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::providers::cli::testing::script;
    use serde_json::json;

    fn mock(dir: &std::path::Path, answer: &str, exit: i32) -> Codex {
        let log = dir.join("log");
        // Find the -o argument like the real CLI would and write the answer there.
        let body = format!(
            "printf '%s\\n' \"$@\" > '{log}.args'\ncat > '{log}.stdin'\nenv > '{log}.env'\nwhile [ $# -gt 0 ]; do [ \"$1\" = \"-o\" ] && out=\"$2\"; shift; done\nprintf '%s' '{answer}' > \"$out\"\nexit {exit}",
            log = log.display()
        );
        Codex::new(CodexSettings {
            program: Some(script(dir, "codex", &body)),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn runs_exec_read_only_with_schema_and_reasoning() {
        let dir = tempfile::tempdir().unwrap();
        let codex = mock(dir.path(), r#"{"ok":true}"#, 0);
        let request = Request::new("hello")
            .system("sys")
            .model("m1")
            .reasoning(ReasoningEffort::Low)
            .schema(json!({"type":"object","properties":{"ok":{"type":"boolean"}}}));
        let response = codex.generate(&request).await.unwrap();
        assert_eq!(response.text, r#"{"ok":true}"#);
        let args = std::fs::read_to_string(dir.path().join("log.args")).unwrap();
        let args: Vec<_> = args.lines().collect();
        assert_eq!(&args[..3], ["exec", "--sandbox", "read-only"]);
        for expected in [
            "--skip-git-repo-check",
            "--ephemeral",
            "--output-schema",
            "m1",
            "model_reasoning_effort=\"low\"",
            "-",
        ] {
            assert!(args.contains(&expected), "missing {expected}: {args:?}");
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("log.stdin")).unwrap(),
            "Instructions:\nsys\n\nhello"
        );
    }

    #[tokio::test]
    async fn classifies_failures_and_rejects_unsupported_effort() {
        let dir = tempfile::tempdir().unwrap();
        let failing = Codex::new(CodexSettings {
            program: Some(script(
                dir.path(),
                "codex",
                "echo 'You have hit your usage limit' >&2; exit 1",
            )),
            ..Default::default()
        });
        assert!(matches!(
            failing.generate(&Request::new("x")).await,
            Err(Error::QuotaExceeded { .. })
        ));
        let unauth = Codex::new(CodexSettings {
            program: Some(script(
                dir.path(),
                "codex2",
                "echo 'Not logged in' >&2; exit 1",
            )),
            ..Default::default()
        });
        assert!(matches!(
            unauth.generate(&Request::new("x")).await,
            Err(Error::Auth { .. })
        ));
        let ok = mock(dir.path(), "x", 0);
        assert!(matches!(
            ok.generate(&Request::new("x").reasoning(ReasoningEffort::Max))
                .await,
            Err(Error::Unsupported { .. })
        ));
    }
}
