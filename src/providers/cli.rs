//! Shared, shell-free subprocess runner for the Claude Code and Codex CLI providers.
//!
//! Safety properties: arguments are passed as an argv vector (never a shell string),
//! the child runs in an empty scratch directory, API-key variables that would silently
//! switch a subscription login to metered billing are removed, stdout/stderr are
//! bounded, and the child is killed when the future is dropped (cancellation/timeout).

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
};

use crate::{
    error::{Error, Result, clip},
    provider::ProviderId,
};

/// Variables that make a CLI bill an API key instead of using its subscription login.
pub(crate) const METERED_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
];

pub(crate) struct Spec<'a> {
    pub provider: ProviderId,
    pub program: &'a Path,
    pub args: Vec<OsString>,
    pub stdin: Vec<u8>,
    pub cwd: &'a Path,
    pub keep_metered_env: bool,
    pub max_stdout: usize,
    pub timeout: Duration,
}

pub(crate) struct Output {
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub success: bool,
}

/// Find `binary` at `explicit`, in `PATH`, or in common per-user install directories
/// (desktop launchers often lack `~/.local/bin` on `PATH`).
pub(crate) fn locate(binary: &str, explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return path.is_file().then(|| path.to_owned());
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".cargo/bin"));
    }
    dirs.into_iter()
        .map(|d| d.join(binary))
        .find(|candidate| candidate.is_file())
}

fn command(spec_program: &Path, cwd: &Path, keep_metered_env: bool) -> Command {
    let mut command = Command::new(spec_program);
    command
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("NO_COLOR", "1");
    if !keep_metered_env {
        for name in METERED_ENV {
            command.env_remove(name);
        }
    }
    command
}

async fn read_capped(
    reader: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut data = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut data).await?;
    Ok((data.len() <= limit).then_some(data))
}

pub(crate) async fn run(spec: Spec<'_>) -> Result<Output> {
    let provider = spec.provider;
    let fail = |message: &str| Error::Process {
        provider,
        message: message.into(),
    };
    let mut child = command(spec.program, spec.cwd, spec.keep_metered_env)
        .args(&spec.args)
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Error::unavailable(provider, "executable not found")
            } else {
                fail("could not start the process")
            }
        })?;
    let mut stdin = child.stdin.take().ok_or_else(|| fail("no stdin"))?;
    let mut stdout = child.stdout.take().ok_or_else(|| fail("no stdout"))?;
    let mut stderr = child.stderr.take().ok_or_else(|| fail("no stderr"))?;
    let input = spec.stdin;
    let limit = spec.max_stdout;
    // Everything runs in this one future: dropping it (timeout, cancel) kills the child.
    let io = async {
        let write = async move {
            // A child that exits early closes the pipe; that is reported through its status.
            let _ = stdin.write_all(&input).await;
            let _ = stdin.shutdown().await;
            Ok::<(), Error>(())
        };
        let out = async {
            read_capped(&mut stdout, limit)
                .await
                .map_err(|_| fail("could not read output"))?
                .ok_or(Error::TooLarge {
                    what: "process output",
                    limit,
                })
        };
        let err = async {
            Ok::<_, Error>(
                read_capped(&mut stderr, 64 * 1024)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
            )
        };
        tokio::try_join!(write, out, err)
    };
    let joined = tokio::time::timeout(spec.timeout, async {
        let (_, out, err) = io.await?;
        let status = child
            .wait()
            .await
            .map_err(|_| fail("could not wait for the process"))?;
        Ok::<_, Error>((out, err, status))
    })
    .await
    .map_err(|_| Error::Timeout { provider })??;
    let (stdout, stderr, status) = joined;
    Ok(Output {
        stdout,
        stderr: clip(String::from_utf8_lossy(&stderr).trim(), 400),
        success: status.success(),
    })
}

/// `<program> --version`, bounded, in a scratch directory.
pub(crate) async fn version(provider: ProviderId, program: &Path) -> Result<String> {
    let scratch = tempfile::tempdir().map_err(|_| Error::Process {
        provider,
        message: "no scratch directory".into(),
    })?;
    let output = run(Spec {
        provider,
        program,
        args: vec!["--version".into()],
        stdin: Vec::new(),
        cwd: scratch.path(),
        keep_metered_env: false,
        max_stdout: 16 * 1024,
        timeout: Duration::from_secs(10),
    })
    .await?;
    if !output.success {
        return Err(Error::Process {
            provider,
            message: "`--version` failed".into(),
        });
    }
    Ok(clip(String::from_utf8_lossy(&output.stdout).trim(), 100))
}

/// Turn CLI failure text into a typed error. Authentication and quota problems are
/// distinguished because callers react to them differently.
pub(crate) fn classify_failure(provider: ProviderId, text: &str) -> Error {
    let lower = text.to_ascii_lowercase();
    if [
        "not logged in",
        "please run /login",
        "log in",
        "login required",
        "unauthorized",
        "invalid api key",
        "authentication",
        "not authenticated",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        Error::auth(
            provider,
            "the CLI is not signed in; sign in with its own login command",
        )
    } else if [
        "usage limit",
        "limit reached",
        "rate limit",
        "quota",
        "too many requests",
        "credit balance",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        Error::QuotaExceeded {
            provider,
            message: "the CLI reported a usage or rate limit".into(),
        }
    } else {
        Error::Process {
            provider,
            message: clip(text, 200),
        }
    }
}

#[cfg(all(test, unix))]
pub(crate) mod testing {
    use std::{
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
    };

    /// Write an executable shell script and return its path.
    pub fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}
