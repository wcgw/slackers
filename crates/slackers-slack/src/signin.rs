//! Knowledge of Slack's web client for signing in and signing out (see
//! `docs/adr/0004-a-slack-session-of-its-own.md`): the sign-in URL, where the web client keeps its tokens
//! (`localStorage.localConfig_v2`), the session cookies' names (`d` and `d-s`), verifying credentials before they
//! are stored, and ending a session.

use std::collections::HashMap;
use std::fmt;

use serde::Deserialize;

use crate::api::Api;
use crate::{Credentials, Error};

/// Slack's sign-in page, opened in a fresh browser window for `:signin`.
pub const SIGN_IN_URL: &str = "https://slack.com/signin";

/// Open this in the signed-in profile if Slack hands off to the desktop app instead of loading the web client.
pub const WEB_CLIENT_URL: &str = "https://app.slack.com/client";

/// Whether the web client is already open, even if it hasn't populated local storage yet.
pub fn is_web_client(url: &str) -> bool {
    url.strip_prefix(WEB_CLIENT_URL)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
}

/// The URL whose cookies hold the web client's session (`d` and `d-s`).
pub const COOKIE_URLS: &[&str] = &["https://slack.com/"];

/// The one JavaScript expression evaluated in a Slack tab to read the web client's stored Workspace config.
pub const READ_CONFIG_SCRIPT: &str = "window.localStorage.getItem('localConfig_v2')";

/// A Workspace found in the web client's `localStorage.localConfig_v2`.
///
/// Holds the Workspace's `xoxc-` token privately so [`Debug`] never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct FoundWorkspace {
    /// Slack's team or enterprise id.
    pub id: String,
    /// What Slack calls the Workspace (or Enterprise Grid org).
    pub name: String,
    /// Where the Workspace is on the web, if listed.
    pub url: Option<String>,
    token: String,
}

impl FoundWorkspace {
    /// Combines this Workspace's token with the session's `d` cookie (and `d-s`, when present).
    pub fn into_credentials(self, d: &str, d_s: Option<&str>) -> Credentials {
        Credentials::new(self.token, d, d_s)
    }
}

impl fmt::Debug for FoundWorkspace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FoundWorkspace")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

/// Whether `url` is an HTTPS page on `slack.com` (or a subdomain of it), and therefore a page where reading
/// Slack's `localStorage` is permitted.
pub fn is_slack_page(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "https" && parsed.host_str().is_some_and(is_slack_host)
}

/// Whether a cookie's `domain` belongs to `slack.com` (such as `.slack.com` or `app.slack.com`).
pub fn is_slack_cookie_domain(domain: &str) -> bool {
    is_slack_host(domain.trim_start_matches('.'))
}

fn is_slack_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "slack.com" || host.ends_with(".slack.com")
}

#[derive(Deserialize)]
struct LocalConfig {
    #[serde(default)]
    teams: HashMap<String, LocalTeam>,
}

#[derive(Deserialize)]
struct LocalTeam {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    enterprise_id: Option<String>,
    #[serde(default)]
    enterprise_name: Option<String>,
}

/// Parses Slack's `localStorage.localConfig_v2` JSON into the Workspaces holding an `xoxc-` token.
///
/// Entries sharing the same token (as member workspaces of an Enterprise Grid org can) are collapsed into one,
/// keeping the org's name when present.
pub fn parse_local_config(json: &str) -> Vec<FoundWorkspace> {
    let Ok(config) = serde_json::from_str::<LocalConfig>(json) else {
        return Vec::new();
    };
    let mut by_token: HashMap<String, (bool, FoundWorkspace)> = HashMap::new();
    for (key, team) in config.teams {
        if !team.token.starts_with("xoxc-") {
            continue;
        }
        let has_enterprise = team
            .enterprise_name
            .as_deref()
            .is_some_and(|name| !name.is_empty());
        let id = if team.id.is_empty() { key } else { team.id };
        let name = if !team.name.is_empty() {
            team.name
        } else if let Some(enterprise) = &team.enterprise_name
            && !enterprise.is_empty()
        {
            enterprise.clone()
        } else {
            id.clone()
        };
        let url = team.url.filter(|url| !url.is_empty());
        let name = if has_enterprise && team.enterprise_id.as_deref() == Some(name.as_str()) {
            team.enterprise_name.clone().unwrap_or(name)
        } else {
            name
        };
        let id = team
            .enterprise_id
            .filter(|eid| !eid.is_empty() && has_enterprise && id.starts_with('E'))
            .unwrap_or(id);
        let candidate = FoundWorkspace {
            id,
            name,
            url,
            token: team.token.clone(),
        };
        match by_token.get_mut(&team.token) {
            Some((existing_enterprise, existing)) => {
                // On Enterprise Grid, several member workspaces can share one org token: label it by the org.
                if let Some(enterprise_name) = team.enterprise_name.filter(|n| !n.is_empty()) {
                    existing.name = enterprise_name;
                    *existing_enterprise = true;
                } else if !*existing_enterprise && candidate.name < existing.name {
                    *existing = candidate;
                }
            }
            None => {
                by_token.insert(team.token, (has_enterprise, candidate));
            }
        }
    }
    let mut found: Vec<FoundWorkspace> = by_token.into_values().map(|(_, ws)| ws).collect();
    found.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    found
}

/// Extracts Slack's `d` cookie (and `d-s`, when present) from `(name, value, domain)` tuples.
///
/// Only cookies whose domain belongs to `slack.com` are read; returns `None` until a non-empty `d` cookie exists.
pub fn extract_cookies<'a>(
    cookies: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
) -> Option<(String, Option<String>)> {
    let mut d: Option<(bool, String)> = None;
    let mut d_s: Option<(bool, String)> = None;
    for (name, value, domain) in cookies {
        if value.is_empty() || !is_slack_cookie_domain(domain) {
            continue;
        }
        let is_root = domain
            .trim_start_matches('.')
            .eq_ignore_ascii_case("slack.com");
        match name {
            "d" if d.as_ref().is_none_or(|(root, _)| !*root && is_root) => {
                d = Some((is_root, value.to_owned()));
            }
            "d-s" if d_s.as_ref().is_none_or(|(root, _)| !*root && is_root) => {
                d_s = Some((is_root, value.to_owned()));
            }
            _ => {}
        }
    }
    let (_, d) = d?;
    Some((d, d_s.map(|(_, value)| value)))
}

/// Checks that Slack accepts `credentials` before storing them.
///
/// # Errors
///
/// If Slack refuses the credentials or couldn't be reached.
pub async fn verify(credentials: &Credentials) -> Result<(), Error> {
    Api::new(credentials.clone())?.verify().await
}

/// Ends the Slack session held by `credentials`.
///
/// An already ended session succeeds.
///
/// # Errors
///
/// If Slack couldn't be reached or refused the request for another reason.
pub async fn sign_out(credentials: &Credentials) -> Result<(), Error> {
    Api::new(credentials.clone())?.sign_out().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_the_web_client_from_the_desktop_handoff() {
        assert!(is_web_client(WEB_CLIENT_URL));
        assert!(is_web_client("https://app.slack.com/client/T1/C1"));
        assert!(is_web_client("https://app.slack.com/client?team=T1"));
        assert!(!is_web_client("https://app.slack.com/ssb/redirect"));
        assert!(!is_web_client("https://app.slack.com/client-other"));
        assert!(!is_web_client(
            "https://example.org/?next=https://app.slack.com/client"
        ));
        assert!(!is_slack_page("slack://T1/magic-login/fixture"));
    }

    #[test]
    fn only_https_slack_pages_are_inspected() {
        for url in [
            "https://slack.com/signin",
            "https://app.slack.com/client/T1/C1",
            "https://redhat.enterprise.slack.com/",
        ] {
            assert!(is_slack_page(url), "{url}");
        }
        for url in [
            "http://app.slack.com/client/T1/C1",
            "https://auth.redhat.com/auth/realms/EmployeeIDP",
            "https://evilslack.com/",
            "https://slack.com.evil.example/",
            "about:blank",
            "chrome://newtab/",
        ] {
            assert!(!is_slack_page(url), "{url}");
        }
    }

    #[test]
    fn parses_workspaces_and_hides_tokens_in_debug() {
        let json = r#"{
            "teams": {
                "T2": {
                    "id": "T2",
                    "name": "CNCF",
                    "token": "xoxc-cncf-secret",
                    "url": "https://cloud-native.slack.com/"
                },
                "T1": {
                    "id": "T1",
                    "name": "Acme",
                    "token": "xoxc-acme-secret"
                },
                "T3": {
                    "id": "T3",
                    "name": "NotSignedIn",
                    "token": ""
                }
            }
        }"#;
        let found = parse_local_config(json);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].name, "Acme");
        assert_eq!(found[1].name, "CNCF");
        assert_eq!(
            found[1].url.as_deref(),
            Some("https://cloud-native.slack.com/")
        );
        assert!(!format!("{found:?}").contains("xoxc-"));
        let creds = found[1].clone().into_credentials("xoxd-1", Some("ds-1"));
        assert_eq!(creds.token(), "xoxc-cncf-secret");
        assert_eq!(creds.d_cookie(), "xoxd-1");
        assert_eq!(creds.d_s_cookie(), Some("ds-1"));
    }

    #[test]
    fn collapses_enterprise_grid_workspaces_sharing_one_org_token() {
        let json = r#"{
            "teams": {
                "T1": {
                    "id": "T1",
                    "name": "Core",
                    "enterprise_id": "E1",
                    "enterprise_name": "Red Hat",
                    "token": "xoxc-org-secret"
                },
                "T2": {
                    "id": "T2",
                    "name": "Eng",
                    "enterprise_id": "E1",
                    "enterprise_name": "Red Hat",
                    "token": "xoxc-org-secret"
                }
            }
        }"#;
        let found = parse_local_config(json);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Red Hat");
    }

    #[test]
    fn extracts_only_slack_d_and_d_s_cookies() {
        let cookies = [
            ("session", "other", ".google.com"),
            ("d", "fake", ".evilslack.com"),
            ("d", "xoxd-sub", "app.slack.com"),
            ("d", "xoxd-root%2B1", ".slack.com"),
            ("d-s", "1700000000", ".slack.com"),
            ("b", "ignored", ".slack.com"),
        ];
        assert_eq!(
            extract_cookies(cookies),
            Some(("xoxd-root%2B1".to_owned(), Some("1700000000".to_owned())))
        );
        assert_eq!(extract_cookies([("d-s", "1", ".slack.com")]), None);
    }
}
