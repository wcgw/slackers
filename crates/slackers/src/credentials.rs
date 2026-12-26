//! Session credentials, kept in the system keyring (see `docs/adr/0001-slack-session-token-auth.md` and
//! `docs/adr/0004-a-slack-session-of-its-own.md`): the Secret Service on Linux (`secret-tool`), and the login
//! Keychain on macOS (`security`).
//!
//! Each Workspace signed in through `:signin` has its own `d` cookie (and `d-s`, when present). Legacy shared
//! `d`/`d-s` entries are still read for a Workspace without its own, until it signs in again. Secrets reach the
//! keyring's tool on stdin, never on a command line where `ps` would show them.

use std::fmt::Write as _;
use std::io::Write as _;
use std::process::{Command, Output, Stdio};

use anyhow::{Context as _, Result, bail};
use slackers_slack::Credentials;

/// What [`load`] found in the keyring for a Workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Loaded {
    /// Credentials were stored for this Workspace.
    Found {
        credentials: Credentials,
        /// `true` when the Workspace has its own per-Workspace `d` cookie (ADR 0004), `false` when it fell back to
        /// the legacy shared `d` cookie (ADR 0001).
        own_session: bool,
    },
    /// No token or `d` cookie is stored yet for this Workspace.
    Missing,
}

/// `workspace`'s credentials from the keyring. Blocks while the keyring's tool runs, which may prompt to unlock the
/// keyring.
///
/// # Errors
///
/// If the keyring's tool can't run or reports a failure other than a missing secret.
pub(crate) fn load(workspace: &str) -> Result<Loaded> {
    let keyring = Keyring::HERE;
    let Some(token) = keyring.read(Secret::Token(workspace))? else {
        return Ok(Loaded::Missing);
    };
    if let Some(d) = keyring.read(Secret::WorkspaceDCookie(workspace))? {
        let d_s = keyring.read(Secret::WorkspaceDsCookie(workspace))?;
        return Ok(Loaded::Found {
            credentials: Credentials::new(token, &d, d_s.as_deref()),
            own_session: true,
        });
    }
    let Some(d) = keyring.read(Secret::SharedDCookie)? else {
        return Ok(Loaded::Missing);
    };
    let d_s = keyring.read(Secret::SharedDsCookie)?;
    Ok(Loaded::Found {
        credentials: Credentials::new(token, &d, d_s.as_deref()),
        own_session: false,
    })
}

/// Stores `workspace`'s `credentials` in the keyring under its own session entries, clearing any stale per-Workspace
/// `d-s` cookie when `credentials` has none.
///
/// # Errors
///
/// If the keyring's tool can't run or refuses to store a secret.
pub(crate) fn save(workspace: &str, credentials: &Credentials) -> Result<()> {
    let keyring = Keyring::HERE;
    keyring.write(Secret::Token(workspace), credentials.token())?;
    keyring.write(Secret::WorkspaceDCookie(workspace), credentials.d_cookie())?;
    match credentials.d_s_cookie() {
        Some(d_s) => keyring.write(Secret::WorkspaceDsCookie(workspace), d_s)?,
        None => keyring.delete(Secret::WorkspaceDsCookie(workspace))?,
    }
    Ok(())
}

/// Deletes `workspace`'s own credentials from the keyring, leaving any legacy shared entries alone.
///
/// # Errors
///
/// If the keyring's tool can't run or fails for a reason other than a missing secret.
pub(crate) fn delete(workspace: &str) -> Result<()> {
    let keyring = Keyring::HERE;
    keyring.delete(Secret::Token(workspace))?;
    keyring.delete(Secret::WorkspaceDCookie(workspace))?;
    keyring.delete(Secret::WorkspaceDsCookie(workspace))?;
    Ok(())
}

/// A secret slackers keeps in the keyring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Secret<'a> {
    /// A Workspace's `xoxc-` token, by the label the config gives the Workspace.
    Token(&'a str),
    /// A Workspace's own `d` cookie.
    WorkspaceDCookie(&'a str),
    /// A Workspace's own `d-s` cookie, when it has one.
    WorkspaceDsCookie(&'a str),
    /// Legacy shared `d` cookie, read-only fallback for Workspaces not yet signed in with `:signin`.
    SharedDCookie,
    /// Legacy shared `d-s` cookie, read-only fallback.
    SharedDsCookie,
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

/// Where secrets are kept, and how to read, write and delete them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Keyring {
    /// The Secret Service, through `secret-tool` from libsecret: Linux.
    SecretService,
    /// The login Keychain, through `security`: macOS.
    Keychain,
}

impl Keyring {
    /// This platform's.
    const HERE: Self = if cfg!(target_os = "macos") {
        Self::Keychain
    } else {
        Self::SecretService
    };

    /// The secret stored as `secret`; `None` when there is none.
    fn read(self, secret: Secret<'_>) -> Result<Option<String>> {
        let program = self.program();
        let output = self
            .lookup(secret)
            .output()
            .with_context(|| format!("couldn't run {program}"))?;
        if !output.status.success() {
            if self.missing(&output) {
                return Ok(None);
            }
            bail!(
                "{program} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let secret = String::from_utf8(output.stdout).context("a stored secret isn't UTF-8")?;
        Ok(Some(secret.trim_end_matches('\n').to_owned()))
    }

    /// Stores `value` under `secret`, sending `value` on stdin rather than on the command line.
    fn write(self, secret: Secret<'_>, value: &str) -> Result<()> {
        let program = self.program();
        let (mut command, input) = self.store_command(secret, value);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("couldn't run {program}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(input.as_bytes())
                .with_context(|| format!("couldn't write to {program}"))?;
        }
        let output = child
            .wait_with_output()
            .with_context(|| format!("couldn't finish {program}"))?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        // `security -i` may exit 0 even when a command failed, reporting the error on stderr.
        let failed = !output.status.success() || (self == Keyring::Keychain && !stderr.is_empty());
        if failed {
            bail!("{program} failed: {stderr}");
        }
        Ok(())
    }

    /// Deletes `secret` if it exists.
    fn delete(self, secret: Secret<'_>) -> Result<()> {
        let program = self.program();
        let output = self
            .clear(secret)
            .output()
            .with_context(|| format!("couldn't run {program}"))?;
        if !output.status.success() && !self.missing(&output) {
            bail!(
                "{program} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    fn program(self) -> &'static str {
        match self {
            Keyring::SecretService => "secret-tool",
            Keyring::Keychain => "security",
        }
    }

    /// The command that prints `secret`.
    fn lookup(self, secret: Secret<'_>) -> Command {
        let mut command = Command::new(self.program());
        match self {
            Keyring::SecretService => {
                command.args(["lookup", "service", "slackers"]);
                command.args(attributes(secret));
            }
            Keyring::Keychain => {
                let account = account(secret);
                command.args([
                    "find-generic-password",
                    "-s",
                    "slackers",
                    "-a",
                    &account,
                    "-w",
                ]);
            }
        }
        command
    }

    /// The command and stdin payload that store `value` under `secret`, never putting `value` in argv.
    fn store_command(self, secret: Secret<'_>, value: &str) -> (Command, String) {
        let mut command = Command::new(self.program());
        let input = match self {
            Keyring::SecretService => {
                let label = format!("slackers {}", secret.describe());
                command.args(["store", "--label", &label, "service", "slackers"]);
                command.args(attributes(secret));
                value.to_owned()
            }
            Keyring::Keychain => {
                command.arg("-i");
                let account = quote_security(&account(secret));
                let hex = hex_encode(value.as_bytes());
                format!("add-generic-password -U -s slackers -a {account} -X {hex}\n")
            }
        };
        (command, input)
    }

    /// The command that deletes `secret`.
    fn clear(self, secret: Secret<'_>) -> Command {
        let mut command = Command::new(self.program());
        match self {
            Keyring::SecretService => {
                command.args(["clear", "service", "slackers"]);
                command.args(attributes(secret));
            }
            Keyring::Keychain => {
                let account = account(secret);
                command.args(["delete-generic-password", "-s", "slackers", "-a", &account]);
            }
        }
        command
    }

    /// Whether `output`, from [`Keyring::lookup`] or [`Keyring::clear`], says only that there's no such secret.
    fn missing(self, output: &Output) -> bool {
        match self {
            // secret-tool exits with 1, saying nothing.
            Keyring::SecretService => output.stderr.is_empty(),
            // security exits with 44, errSecItemNotFound.
            Keyring::Keychain => output.status.code() == Some(44),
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

/// `secret`'s account in the Keychain, under the service `slackers`.
fn account(secret: Secret<'_>) -> String {
    match secret {
        Secret::Token(workspace) => format!("token:{workspace}"),
        Secret::WorkspaceDCookie(workspace) => format!("d-cookie:{workspace}"),
        Secret::WorkspaceDsCookie(workspace) => format!("d-s-cookie:{workspace}"),
        Secret::SharedDCookie => "d-cookie".to_owned(),
        Secret::SharedDsCookie => "d-s-cookie".to_owned(),
    }
}

/// Quotes `value` for macOS `security -i` interactive input.
fn quote_security(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        if matches!(ch, '"' | '\\') {
            quoted.push('\\');
        }
        if !ch.is_control() {
            quoted.push(ch);
        }
    }
    quoted.push('"');
    quoted
}

/// Lowercase hex encoding, for macOS `security add-generic-password -X`.
fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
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
        let keyring = Keyring::SecretService;
        assert_eq!(
            args(&keyring.lookup(Secret::Token("cncf"))),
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
            args(&keyring.lookup(Secret::WorkspaceDCookie("cncf"))),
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
            args(&keyring.lookup(Secret::SharedDsCookie)),
            [
                "secret-tool",
                "lookup",
                "service",
                "slackers",
                "key",
                "d-s-cookie"
            ]
        );
        let (store, stdin) = keyring.store_command(Secret::WorkspaceDCookie("cncf"), "xoxd-secret");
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
        assert!(!args(&store).iter().any(|arg| arg.contains("xoxd-secret")));
        assert_eq!(stdin, "xoxd-secret");
        assert_eq!(
            args(&keyring.clear(Secret::WorkspaceDsCookie("cncf"))),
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
        assert!(keyring.missing(&output(1, "")));
        assert!(!keyring.missing(&output(1, "the keyring is locked")));
    }

    #[test]
    fn the_keychain_passes_secrets_on_stdin_via_interactive_mode() {
        let keyring = Keyring::Keychain;
        assert_eq!(
            args(&keyring.lookup(Secret::Token("cncf"))),
            [
                "security",
                "find-generic-password",
                "-s",
                "slackers",
                "-a",
                "token:cncf",
                "-w"
            ]
        );
        assert_eq!(
            args(&keyring.lookup(Secret::WorkspaceDCookie("cncf"))),
            [
                "security",
                "find-generic-password",
                "-s",
                "slackers",
                "-a",
                "d-cookie:cncf",
                "-w"
            ]
        );
        assert_eq!(
            args(&keyring.lookup(Secret::SharedDCookie)),
            [
                "security",
                "find-generic-password",
                "-s",
                "slackers",
                "-a",
                "d-cookie",
                "-w"
            ]
        );
        let (store, stdin) = keyring.store_command(Secret::WorkspaceDCookie("cncf"), "xoxd-secret");
        assert_eq!(args(&store), ["security", "-i"]);
        assert_eq!(
            stdin,
            format!(
                "add-generic-password -U -s slackers -a \"d-cookie:cncf\" -X {}\n",
                hex_encode(b"xoxd-secret")
            )
        );
        assert_eq!(
            args(&keyring.clear(Secret::WorkspaceDCookie("cncf"))),
            [
                "security",
                "delete-generic-password",
                "-s",
                "slackers",
                "-a",
                "d-cookie:cncf"
            ]
        );
        assert!(keyring.missing(&output(44, "The specified item could not be found")));
        assert!(!keyring.missing(&output(51, "user interaction is not allowed")));
    }

    #[test]
    fn this_platform_uses_its_own() {
        let expected = if cfg!(target_os = "macos") {
            Keyring::Keychain
        } else {
            Keyring::SecretService
        };
        assert_eq!(Keyring::HERE, expected);
    }
}
