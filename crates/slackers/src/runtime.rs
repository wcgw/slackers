//! slackers in the kit's runtime (its D2): the terminal, the event loop and the kit's effects are the kit's;
//! slackers brings its Workspaces' Sessions, the pictures they serve, browser sign-in, the keyring, and its config
//! file.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use slackers_slack::{Credentials, Downloader, Session, signin};
use tokio::task::AbortHandle;
use wcgw_kit::runtime::{self, Bytes, Inbox, Perform};

use crate::app::{BrowserCookies, Io, Msg, Slackers, WorkspaceKey};
use crate::browser::{self, Browser, BrowserError};
use crate::config::{self, VirtualWorkspace};
use crate::credentials::{self, Loaded};

/// How often the browser sign-in task checks Slack tabs for the web client's token and cookies.
const BROWSER_POLL: Duration = Duration::from_millis(400);

/// Runs slackers until it quits, signing in to the Workspaces with these `labels` with the `credentials` at the
/// same place, listing `virtual_workspaces`, and saving changes to them in the config file at `config`.
///
/// # Errors
///
/// If the terminal can't be set up, read from or drawn to.
pub(crate) async fn run(
    labels: Vec<String>,
    virtual_workspaces: Vec<VirtualWorkspace>,
    configured_browser: Option<String>,
    credentials: Vec<anyhow::Result<Loaded>>,
    config: PathBuf,
) -> io::Result<()> {
    let (inbox, mailbox) = runtime::channel();
    let (app, kit) = Slackers::session(labels, virtual_workspaces);
    let mut performer = Performer {
        sessions: HashMap::new(),
        downloaders: HashMap::new(),
        active_credentials: HashMap::new(),
        sign_ins: HashMap::new(),
        browser: configured_browser,
        config,
        inbox: inbox.clone(),
    };
    for (key, loaded) in app.workspace_keys().zip(credentials) {
        match loaded {
            Ok(Loaded::Found {
                credentials,
                own_session,
            }) => performer.connect(key, credentials, own_session),
            Ok(Loaded::Missing) => {
                inbox.send(Msg::NeedsSignIn(key));
            }
            Err(error) => {
                inbox.send(Msg::CantSignIn {
                    workspace: key,
                    reason: format!("{error:#}"),
                });
            }
        }
    }
    runtime::run("slackers", app, kit, performer, (inbox, mailbox)).await
}

/// Carries out slackers' effects: asks the Workspaces' Sessions, fetches pictures, drives browser sign-in,
/// updates the keyring, and saves the config.
struct Performer {
    /// Each Workspace's Session, for those currently connected.
    sessions: HashMap<WorkspaceKey, Session>,
    /// What fetches each Workspace's pictures, with its credentials.
    downloaders: HashMap<WorkspaceKey, Downloader>,
    /// Active credentials and whether they belong to slackers' own session (vs. legacy shared cookie), for `:signout`.
    active_credentials: HashMap<WorkspaceKey, (Credentials, bool)>,
    /// In-flight browser sign-in tasks, aborted if superseded or on quit.
    sign_ins: HashMap<WorkspaceKey, AbortHandle>,
    /// Optional `browser = "…"` executable from `config.toml`.
    browser: Option<String>,
    /// Where the config file is.
    config: PathBuf,
    /// Where background tasks report results.
    inbox: Inbox<Msg>,
}

impl Drop for Performer {
    fn drop(&mut self) {
        for (_, handle) in self.sign_ins.drain() {
            handle.abort();
        }
    }
}

impl Performer {
    fn connect(&mut self, key: WorkspaceKey, credentials: Credentials, own_session: bool) {
        self.sessions.remove(&key);
        self.downloaders.remove(&key);
        match Downloader::new(credentials.clone()) {
            Ok(downloader) => {
                self.downloaders.insert(key, downloader);
            }
            Err(error) => tracing::warn!(%error, "can't download pictures"),
        }
        let inbox = self.inbox.clone();
        // Runs on the Session's tasks. Sending fails only once the loop has ended.
        let session = Session::start(credentials.clone(), move |update| {
            inbox.send(Msg::Slack(key, update));
        });
        self.sessions.insert(key, session);
        self.active_credentials
            .insert(key, (credentials, own_session));
    }

    fn disconnect(&mut self, key: WorkspaceKey) {
        self.sessions.remove(&key);
        self.downloaders.remove(&key);
    }

    fn start_browser_sign_in(&mut self, workspace: WorkspaceKey) {
        if let Some(previous) = self.sign_ins.remove(&workspace) {
            previous.abort();
        }
        if !browser::has_display() {
            self.inbox.send(Msg::PromptSignIn {
                workspace,
                note: None,
            });
            return;
        }
        let Some(executable) = browser::find(self.browser.as_deref()) else {
            let note = self.browser.as_ref().map(|configured| {
                format!("browser {configured:?} not found; paste credentials instead")
            });
            self.inbox.send(Msg::PromptSignIn { workspace, note });
            return;
        };
        let inbox = self.inbox.clone();
        let handle = tokio::spawn(async move {
            match browser_sign_in(&executable).await {
                Ok((workspaces, cookies)) => {
                    inbox.send(Msg::BrowserSignedIn {
                        workspace,
                        workspaces,
                        cookies,
                    });
                }
                Err(reason) => {
                    inbox.send(Msg::BrowserSignInFailed { workspace, reason });
                }
            }
        })
        .abort_handle();
        self.sign_ins.insert(workspace, handle);
    }
}

/// Opens `executable` on Slack's sign-in page, waits until a `slack.com` tab holds a Workspace token and `d` cookie,
/// then closes the browser and deletes its temporary profile.
async fn browser_sign_in(
    executable: &Path,
) -> Result<(Vec<signin::FoundWorkspace>, BrowserCookies), String> {
    let mut browser =
        Browser::open(executable, signin::SIGN_IN_URL).map_err(|error| format!("{error:#}"))?;
    let mut opened_client = false;
    loop {
        let pages = match browser.pages().await {
            Ok(pages) => pages,
            Err(BrowserError::Closed) => {
                return Err("the browser window closed before signing in finished".to_owned());
            }
            Err(error) => {
                browser.close().await;
                return Err(error.to_string());
            }
        };
        let client_loading = pages.iter().any(|page| signin::is_web_client(&page.url));
        let mut has_session = false;
        for page in pages {
            if !signin::is_slack_page(&page.url) {
                continue;
            }
            let snapshot = match browser
                .inspect_page(&page.id, signin::READ_CONFIG_SCRIPT, signin::COOKIE_URLS)
                .await
            {
                Ok(snapshot) => snapshot,
                Err(BrowserError::Closed) => {
                    return Err("the browser window closed before signing in finished".to_owned());
                }
                // A tab may be navigating or closing; try again on the next tick.
                Err(BrowserError::Protocol(_) | BrowserError::Io(_)) => continue,
            };
            let cookies = signin::extract_cookies(snapshot.cookies.iter().map(|cookie| {
                (
                    cookie.name.as_str(),
                    cookie.value.as_str(),
                    cookie.domain.as_str(),
                )
            }));
            let Some((d, d_s)) = cookies else { continue };
            has_session = true;
            let Some(json) = snapshot.value.as_deref() else {
                continue;
            };
            let workspaces = signin::parse_local_config(json);
            if !workspaces.is_empty() {
                browser.close().await;
                return Ok((workspaces, BrowserCookies { d, d_s }));
            }
        }
        // Workspace selection can leave the browser on a desktop launch page. The session cookie is
        // shared across tabs, but only the web client writes the Workspace tokens to local storage.
        if has_session && !client_loading && !opened_client {
            if let Err(error) = browser.open_tab(signin::WEB_CLIENT_URL).await {
                browser.close().await;
                return Err(format!("couldn't open Slack's web client: {error}"));
            }
            opened_client = true;
        }
        tokio::time::sleep(BROWSER_POLL).await;
    }
}

impl Perform<Slackers> for Performer {
    fn perform(&mut self, effect: Io) {
        match effect {
            Io::Slack(workspace, request) => {
                if let Some(session) = self.sessions.get(&workspace) {
                    session.request(request);
                }
            }
            Io::StartBrowserSignIn(workspace) => self.start_browser_sign_in(workspace),
            Io::VerifyAndSave {
                workspace,
                label,
                credentials,
            } => {
                let inbox = self.inbox.clone();
                tokio::spawn(async move {
                    if let Err(error) = signin::verify(&credentials).await {
                        inbox.send(Msg::SignInRejected {
                            workspace,
                            reason: error.to_string(),
                        });
                        return;
                    }
                    let creds_for_save = credentials.clone();
                    let save_result = tokio::task::spawn_blocking(move || {
                        credentials::save(&label, &creds_for_save)
                    })
                    .await;
                    let save_warning = match save_result {
                        Ok(Ok(())) => None,
                        Ok(Err(error)) => Some(format!("{error:#}")),
                        Err(error) => Some(error.to_string()),
                    };
                    inbox.send(Msg::CredentialsVerified {
                        workspace,
                        credentials,
                        save_warning,
                    });
                });
            }
            Io::Connect {
                workspace,
                credentials,
                own_session,
            } => self.connect(workspace, credentials, own_session),
            Io::Disconnect(workspace) => self.disconnect(workspace),
            Io::SignOut { workspace, label } => {
                if let Some(handle) = self.sign_ins.remove(&workspace) {
                    handle.abort();
                }
                self.disconnect(workspace);
                let active = self.active_credentials.remove(&workspace);
                let inbox = self.inbox.clone();
                tokio::spawn(async move {
                    let stored = match active {
                        Some(found) => Some(found),
                        None => {
                            let label = label.clone();
                            tokio::task::spawn_blocking(move || credentials::load(&label))
                                .await
                                .ok()
                                .and_then(Result::ok)
                                .and_then(|loaded| match loaded {
                                    Loaded::Found {
                                        credentials,
                                        own_session,
                                    } => Some((credentials, own_session)),
                                    Loaded::Missing => None,
                                })
                        }
                    };
                    let mut warnings = Vec::new();
                    if let Some((credentials, own_session)) = stored
                        && own_session
                        && let Err(error) = signin::sign_out(&credentials).await
                    {
                        tracing::warn!(%error, "couldn't end the session with slack");
                        warnings.push(format!("couldn't tell Slack: {error}"));
                    }
                    let deleted =
                        tokio::task::spawn_blocking(move || credentials::delete(&label)).await;
                    match deleted {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => warnings.push(format!("keyring: {error:#}")),
                        Err(error) => warnings.push(format!("keyring: {error}")),
                    }
                    let warning = (!warnings.is_empty()).then(|| warnings.join("; "));
                    inbox.send(Msg::SignedOut { workspace, warning });
                });
            }
            Io::SaveVirtualWorkspaces(virtual_workspaces) => {
                // A small file, rarely written: write it right away, on this thread, so that saves can't overtake
                // one another.
                let saved = tokio::task::block_in_place(|| {
                    config::save_virtual_workspaces(&self.config, &virtual_workspaces)
                });
                if let Err(error) = saved {
                    tracing::warn!(error = format!("{error:#}"), "couldn't save the config");
                    self.inbox.send(Msg::SaveFailed(format!("{error:#}")));
                }
            }
        }
    }

    /// The picture at `source`, through the Workspace it names: Slack serves a Workspace's files to its members only.
    fn picture(&mut self, source: &str) -> Bytes {
        let found = crate::app::picture_of(source)
            .and_then(|(key, url)| Some((self.downloaders.get(&key)?.clone(), url.to_owned())));
        Box::pin(async move {
            let (downloader, url) = found.ok_or("not signed in where it is")?;
            downloader
                .download(&url)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn desktop_handoff_opens_the_web_client_once_in_the_same_browser() {
        // The session cookie exists after workspace selection, but only the web client fills localStorage.
        let (executable, _dir) = browser::tests::fake_browser(
            r#"#!/bin/bash
poll=0
while IFS= read -r -d '' request <&3; do
    ((id+=1))
    result='{}'
    case "$request" in
        *Target.getTargets*)
            ((poll+=1))
            ((poll <= 4)) || exit 1
            page=https://acme.slack.com/ssb/redirect
            if ((poll == 1)); then page=https://slack.com/signin; fi
            # The new tab isn't listed immediately. Keep the launch page open alongside it.
            result='{"targetInfos":[{"targetId":"P","type":"page","url":"'"$page"'"}'
            if ((poll == 4 && opened)); then
                result+=',{"targetId":"C","type":"page","url":"https://app.slack.com/client/T1"}'
            fi
            result+=']}' ;;
        *Target.createTarget*)
            [[ $poll == 2 && $request == *'"url":"https://app.slack.com/client"'* ]] || exit 1
            opened=1
            result='{"targetId":"C"}' ;;
        *Target.attachToTarget*) target=$request; result='{"sessionId":"S"}' ;;
        *Runtime.evaluate*)
            if [[ $target == *'"targetId":"C"'* ]]; then
                result='{"result":{"type":"string","value":"{\"teams\":{\"T1\":{\"token\":\"xoxc-fixture\"}}}"}}'
            fi ;;
        *Network.getCookies*)
            if ((poll > 1)); then
                result='{"cookies":[{"name":"d","domain":".slack.com","value":"xoxd-fixture"}]}'
            fi ;;
        *Target.detachFromTarget*) ;;
        *Browser.close*) exit 0 ;;
        *) exit 1 ;;
    esac
    printf '{"id":%d,"result":%s}\0' "$id" "$result" >&4
done
"#,
        );
        let (found, cookies) = browser_sign_in(&executable).await.unwrap();
        assert_eq!(found[0].id, "T1");
        assert_eq!(cookies.d, "xoxd-fixture");
    }
}
