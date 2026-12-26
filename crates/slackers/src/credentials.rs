//! Session credentials, kept in the system keyring (see `docs/adr/0001-slack-session-token-auth.md` and
//! `docs/adr/0004-a-slack-session-of-its-own.md`): the Secret Service on Linux (`secret-tool`), and the login
//! Keychain on macOS (Security framework).
//!
//! Each Workspace signed in through `:signin` has its own `d` cookie (and `d-s`, when present). Legacy shared
//! `d`/`d-s` entries are still read for a Workspace without its own, until it signs in again.

use anyhow::Result;
use slackers_slack::Credentials;

#[cfg(target_os = "macos")]
mod keychain;
#[cfg(not(target_os = "macos"))]
mod secret_service;

#[cfg(target_os = "macos")]
use keychain as keyring;
#[cfg(not(target_os = "macos"))]
use secret_service as keyring;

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

/// `workspace`'s credentials from the keyring. May block while the user unlocks the keyring.
///
/// # Errors
///
/// If the keyring fails for a reason other than a missing secret.
pub(crate) fn load(workspace: &str) -> Result<Loaded> {
    let Some(token) = keyring::read(Secret::Token(workspace))? else {
        return Ok(Loaded::Missing);
    };
    if let Some(d) = keyring::read(Secret::WorkspaceDCookie(workspace))? {
        let d_s = keyring::read(Secret::WorkspaceDsCookie(workspace))?;
        return Ok(Loaded::Found {
            credentials: Credentials::new(token, &d, d_s.as_deref()),
            own_session: true,
        });
    }
    let Some(d) = keyring::read(Secret::SharedDCookie)? else {
        return Ok(Loaded::Missing);
    };
    let d_s = keyring::read(Secret::SharedDsCookie)?;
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
/// If the keyring refuses to store or clear a secret.
pub(crate) fn save(workspace: &str, credentials: &Credentials) -> Result<()> {
    keyring::write(Secret::Token(workspace), credentials.token())?;
    keyring::write(Secret::WorkspaceDCookie(workspace), credentials.d_cookie())?;
    match credentials.d_s_cookie() {
        Some(d_s) => keyring::write(Secret::WorkspaceDsCookie(workspace), d_s)?,
        None => keyring::delete(Secret::WorkspaceDsCookie(workspace))?,
    }
    Ok(())
}

/// Deletes `workspace`'s own credentials from the keyring, leaving any legacy shared entries alone.
///
/// # Errors
///
/// If the keyring fails for a reason other than a missing secret.
pub(crate) fn delete(workspace: &str) -> Result<()> {
    keyring::delete(Secret::Token(workspace))?;
    keyring::delete(Secret::WorkspaceDCookie(workspace))?;
    keyring::delete(Secret::WorkspaceDsCookie(workspace))?;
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
