//! Linux Secret Service access via libsecret's `secret-tool`.

use std::io::Write as _;
use std::process::{Command, Output, Stdio};

use anyhow::{Context as _, Result, bail};

use super::Secret;

pub(super) fn read(secret: Secret<'_>) -> Result<Option<String>> {
    let output = lookup(secret)
        .output()
        .context("couldn't run secret-tool")?;
    if !output.status.success() {
        if missing(&output) {
            return Ok(None);
        }
        bail!(
            "secret-tool failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let secret = String::from_utf8(output.stdout).context("a stored secret isn't UTF-8")?;
    Ok(Some(secret.trim_end_matches('\n').to_owned()))
}

pub(super) fn write(secret: Secret<'_>, value: &str) -> Result<()> {
    // Keep the value off the command line where ps could show it.
    let mut child = store_command(secret)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("couldn't run secret-tool")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(value.as_bytes())
            .context("couldn't write to secret-tool")?;
    }
    let output = child
        .wait_with_output()
        .context("couldn't finish secret-tool")?;
    if !output.status.success() {
        bail!(
            "secret-tool failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

pub(super) fn delete(secret: Secret<'_>) -> Result<()> {
    let output = clear(secret).output().context("couldn't run secret-tool")?;
    if !output.status.success() && !missing(&output) {
        bail!(
            "secret-tool failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn lookup(secret: Secret<'_>) -> Command {
    let mut command = Command::new("secret-tool");
    command
        .args(["lookup", "service", "slackers"])
        .args(attributes(secret));
    command
}

fn store_command(secret: Secret<'_>) -> Command {
    let mut command = Command::new("secret-tool");
    let label = format!("slackers {}", secret.describe());
    command
        .args(["store", "--label", &label, "service", "slackers"])
        .args(attributes(secret));
    command
}

fn clear(secret: Secret<'_>) -> Command {
    let mut command = Command::new("secret-tool");
    command
        .args(["clear", "service", "slackers"])
        .args(attributes(secret));
    command
}

// secret-tool exits with 1, saying nothing.
fn missing(output: &Output) -> bool {
    output.stderr.is_empty()
}

impl Secret<'_> {
    fn describe(self) -> String {
        match self {
            Secret::Token(workspace) => format!("{workspace} token"),
            Secret::WorkspaceDCookie(workspace) => format!("{workspace} d cookie"),
            Secret::WorkspaceDsCookie(workspace) => format!("{workspace} d-s cookie"),
            Secret::SharedDCookie => "d cookie".to_owned(),
            Secret::SharedDsCookie => "d-s cookie".to_owned(),
        }
    }
}

/// `secret`'s attributes in the Secret Service, besides `service slackers`.
///
/// Per-Workspace cookies use distinct `key` values from the legacy shared entries (`d-cookie`, `d-s-cookie`),
/// because libsecret matches attribute subsets: `key d-cookie` would otherwise match a Workspace's entry too.
fn attributes(secret: Secret<'_>) -> Vec<&str> {
    match secret {
        Secret::Token(workspace) => vec!["key", "token", "workspace", workspace],
        Secret::WorkspaceDCookie(workspace) => {
            vec!["key", "workspace-d-cookie", "workspace", workspace]
        }
        Secret::WorkspaceDsCookie(workspace) => {
            vec!["key", "workspace-d-s-cookie", "workspace", workspace]
        }
        Secret::SharedDCookie => vec!["key", "d-cookie"],
        Secret::SharedDsCookie => vec!["key", "d-s-cookie"],
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;

    use super::*;

    fn args(command: &Command) -> Vec<String> {
        std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn output(code: i32, stderr: &str) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn the_secret_service_keeps_per_workspace_cookies_disjoint_from_legacy_shared_ones() {
        assert_eq!(
            args(&lookup(Secret::Token("cncf"))),
            [
                "secret-tool",
                "lookup",
                "service",
                "slackers",
                "key",
                "token",
                "workspace",
                "cncf"
            ]
        );
        assert_eq!(
            args(&lookup(Secret::WorkspaceDCookie("cncf"))),
            [
                "secret-tool",
                "lookup",
                "service",
                "slackers",
                "key",
                "workspace-d-cookie",
                "workspace",
                "cncf"
            ]
        );
        assert_eq!(
            args(&lookup(Secret::SharedDsCookie)),
            [
                "secret-tool",
                "lookup",
                "service",
                "slackers",
                "key",
                "d-s-cookie"
            ]
        );
        let store = store_command(Secret::WorkspaceDCookie("cncf"));
        assert_eq!(
            args(&store),
            [
                "secret-tool",
                "store",
                "--label",
                "slackers cncf d cookie",
                "service",
                "slackers",
                "key",
                "workspace-d-cookie",
                "workspace",
                "cncf"
            ]
        );
        assert_eq!(
            args(&clear(Secret::WorkspaceDsCookie("cncf"))),
            [
                "secret-tool",
                "clear",
                "service",
                "slackers",
                "key",
                "workspace-d-s-cookie",
                "workspace",
                "cncf"
            ]
        );
        assert!(missing(&output(1, "")));
        assert!(!missing(&output(1, "the keyring is locked")));
    }
}
