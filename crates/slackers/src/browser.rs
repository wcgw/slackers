//! Drives a Chromium-based browser over the Chrome DevTools Protocol's pipe (`--remote-debugging-pipe`), in a new,
//! empty profile that's deleted once done (see `docs/adr/0004-a-slack-session-of-its-own.md`).
//!
//! Knows nothing of Slack: callers decide which URL to open, which pages to inspect, which script to evaluate, and
//! which URLs' cookies to read.

use std::fmt;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::net::unix::pipe::{Receiver, Sender};
use tokio::process::{Child, Command};

/// How long [`Browser::close`] waits for the browser to exit after `Browser.close` before killing it.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Unique counter for profile directories created by this process.
static PROFILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Whether this environment has a graphical display where a browser window can open.
pub(crate) fn has_display() -> bool {
    has_display_with(|name| std::env::var(name).ok())
}

fn has_display_with(env: impl Fn(&str) -> Option<String>) -> bool {
    let set = |name| env(name).is_some_and(|value| !value.trim().is_empty());
    if cfg!(target_os = "macos") {
        !set("SSH_CONNECTION") && !set("SSH_TTY")
    } else {
        set("WAYLAND_DISPLAY") || set("DISPLAY")
    }
}

/// Finds a Chromium-based browser executable: `configured` when given, else the first installed candidate.
pub(crate) fn find(configured: Option<&str>) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH");
    let home = std::env::var_os("HOME").map(PathBuf::from);
    find_with(configured, path_env.as_deref(), home.as_deref())
}

fn find_with(
    configured: Option<&str>,
    path_env: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(name) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return resolve_executable(name, path_env, home);
    }
    #[cfg(target_os = "macos")]
    {
        const MAC_APPS: &[&str] = &[
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Vivaldi.app/Contents/MacOS/Vivaldi",
        ];
        for candidate in MAC_APPS {
            let path = Path::new(candidate);
            if is_executable(path) {
                return Some(path.to_path_buf());
            }
        }
    }
    const PATH_CANDIDATES: &[&str] = &[
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "brave-browser",
        "brave",
        "microsoft-edge",
        "microsoft-edge-stable",
        "vivaldi",
        "vivaldi-stable",
    ];
    for candidate in PATH_CANDIDATES {
        if let Some(found) = find_in_path(candidate, path_env) {
            return Some(found);
        }
    }
    None
}

fn resolve_executable(
    name: &str,
    path_env: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if name.contains('/') {
        let path = match (name.strip_prefix("~/"), home) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => PathBuf::from(name),
        };
        return is_executable(&path).then_some(path);
    }
    find_in_path(name, path_env)
}

fn find_in_path(name: &str, path_env: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let path_env = path_env?;
    std::env::split_paths(path_env)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

/// An open browser tab (CDP page target).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Page {
    pub(crate) id: String,
    pub(crate) url: String,
}

/// A cookie read from the browser. Its value is hidden in [`Debug`].
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Cookie {
    pub(crate) name: String,
    pub(crate) value: String,
    pub(crate) domain: String,
}

impl fmt::Debug for Cookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cookie")
            .field("name", &self.name)
            .field("domain", &self.domain)
            .finish_non_exhaustive()
    }
}

/// What inspecting a page returned: the script's string result (if any) and the requested URLs' cookies.
///
/// The script's value may contain tokens, so [`Debug`] hides it.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PageSnapshot {
    pub(crate) value: Option<String>,
    pub(crate) cookies: Vec<Cookie>,
}

impl fmt::Debug for PageSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageSnapshot")
            .field("has_value", &self.value.is_some())
            .field("cookies", &self.cookies)
            .finish()
    }
}

/// Why talking to the browser over CDP failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BrowserError {
    /// The browser closed the pipe (typically because the user closed its window).
    #[error("the browser was closed")]
    Closed,
    /// CDP returned an error response for a method call.
    #[error("browser protocol error: {0}")]
    Protocol(String),
    /// Reading or writing the pipe failed.
    #[error("browser pipe error: {0}")]
    Io(#[from] io::Error),
}

/// A fresh, mode `0700` browser profile directory, deleted when dropped.
#[derive(Debug)]
struct ProfileDir(PathBuf);

impl ProfileDir {
    fn create() -> Result<Self> {
        let base = profile_base_dir();
        let pid = std::process::id();
        let nanos = SystemTime::UNIX_EPOCH
            .elapsed()
            .map_or(0, |since| since.subsec_nanos());
        for _ in 0..32 {
            let seq = PROFILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("slackers-browser-{pid}-{seq}-{nanos}"));
            match DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("creating temporary browser profile at {}", path.display())
                    });
                }
            }
        }
        bail!("couldn't create a unique temporary browser profile directory");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ProfileDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Where temporary browser profiles live: `$XDG_RUNTIME_DIR` on Linux (user-private tmpfs), `$TMPDIR` on macOS.
fn profile_base_dir() -> PathBuf {
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute() && dir.is_dir())
        {
            return dir;
        }
    }
    std::env::temp_dir()
}

/// A Chromium-based browser window driven over CDP's pipe, in a fresh profile that's removed on close or drop.
pub(crate) struct Browser {
    cdp: Cdp<Receiver, Sender>,
    child: Option<Child>,
    profile: Option<ProfileDir>,
}

impl fmt::Debug for Browser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Browser")
            .field("running", &self.child.is_some())
            .finish_non_exhaustive()
    }
}

impl Browser {
    /// Launches `executable` on `url` in a fresh, empty profile with `--remote-debugging-pipe`.
    ///
    /// # Errors
    ///
    /// If the profile directory, pipes, or browser process can't be created.
    pub(crate) fn open(executable: &Path, url: &str) -> Result<Self> {
        let profile = ProfileDir::create()?;
        // Chromium reads CDP commands from FD 3 and writes responses/events to FD 4.
        let (child_read, parent_write) = make_pipe()?;
        let (parent_read, child_write) = make_pipe()?;
        set_nonblocking(&parent_write)?;
        set_nonblocking(&parent_read)?;

        let child_read_raw = child_read.as_raw_fd();
        let child_write_raw = child_write.as_raw_fd();

        let mut command = Command::new(executable);
        command
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .arg("--remote-debugging-pipe")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-sync")
            .arg("--disable-extensions")
            // Callers use the cookies they read once this browser is gone. Without this, a site can tie its session
            // to a key that only this browser holds (Device Bound Session Credentials).
            .arg("--disable-features=DeviceBoundSessions")
            .arg("--new-window")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        // SAFETY: only async-signal-safe POSIX calls (`fcntl`, `dup2`) run between `fork` and `exec`.
        // `child_read_raw` and `child_write_raw` remain open in the parent until after `spawn`.
        unsafe {
            command.pre_exec(move || {
                // Move either fd out of the way if it happens to sit on 3 or 4, so dup2 can't clobber the other.
                let mut r = child_read_raw;
                let mut w = child_write_raw;
                if r == 3 || r == 4 {
                    r = libc::fcntl(r, libc::F_DUPFD_CLOEXEC, 5);
                    if r < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if w == 3 || w == 4 {
                    w = libc::fcntl(w, libc::F_DUPFD_CLOEXEC, 5);
                    if w < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                // `dup2` clears FD_CLOEXEC on target fds 3 and 4; all other pipe fds carry FD_CLOEXEC.
                if libc::dup2(r, 3) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(w, 4) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = command
            .spawn()
            .with_context(|| format!("couldn't launch {}", executable.display()))?;
        // Close the child's pipe ends in the parent so EOF fires as soon as the browser exits.
        drop(child_read);
        drop(child_write);

        let writer =
            Sender::from_owned_fd(parent_write).context("couldn't wrap browser CDP write pipe")?;
        let reader =
            Receiver::from_owned_fd(parent_read).context("couldn't wrap browser CDP read pipe")?;

        Ok(Self {
            cdp: Cdp::new(reader, writer),
            child: Some(child),
            profile: Some(profile),
        })
    }

    /// The browser's open page tabs.
    pub(crate) async fn pages(&mut self) -> Result<Vec<Page>, BrowserError> {
        self.cdp.pages().await
    }

    /// Opens a new tab in the same temporary profile, sharing its session cookies.
    pub(crate) async fn open_tab(&mut self, url: &str) -> Result<(), BrowserError> {
        self.cdp
            .call(None, "Target.createTarget", json!({ "url": url }))
            .await?;
        Ok(())
    }

    /// Evaluates `expression` in `page_id` and reads cookies only for `cookie_urls`.
    pub(crate) async fn inspect_page(
        &mut self,
        page_id: &str,
        expression: &str,
        cookie_urls: &[&str],
    ) -> Result<PageSnapshot, BrowserError> {
        self.cdp
            .inspect_page(page_id, expression, cookie_urls)
            .await
    }

    /// Asks the browser to close, waits briefly (killing it if needed), and deletes the temporary profile.
    pub(crate) async fn close(mut self) {
        let _ = self.cdp.close_browser().await;
        if let Some(mut child) = self.child.take()
            && tokio::time::timeout(CLOSE_TIMEOUT, child.wait())
                .await
                .is_err()
        {
            let _ = child.kill().await;
        }
        drop(self.profile.take());
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let child = self.child.take();
        let profile = self.profile.take();
        if let Some(mut child) = child {
            let _ = child.start_kill();
            if let Some(profile) = profile {
                // Wait briefly for the browser to exit so it doesn't recreate files after the profile is removed.
                std::thread::spawn(move || {
                    for _ in 0..40 {
                        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    drop(profile);
                });
            }
        } else {
            drop(profile);
        }
    }
}

/// Creates a Unix pipe `(read_end, write_end)` with `FD_CLOEXEC` set on both ends.
fn make_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe(2)`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe(2)` succeeded and returned two newly owned file descriptors.
    let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_cloexec(&read)?;
    set_cloexec(&write)?;
    Ok((read, write))
}

fn set_cloexec(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: `fd` is a valid owned file descriptor.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: `fd` is a valid owned file descriptor.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is valid and we preserve existing flags while adding `O_NONBLOCK`.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Minimal Chrome DevTools Protocol client over NUL-delimited JSON pipes.
struct Cdp<R, W> {
    reader: BufReader<R>,
    writer: W,
    next_id: u64,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Cdp<R, W> {
    fn new(reader: R, writer: W) -> Self {
        Self {
            reader: BufReader::new(reader),
            writer,
            next_id: 1,
        }
    }

    async fn call(
        &mut self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, BrowserError> {
        let id = self.next_id;
        self.next_id += 1;
        let mut request = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(session_id) = session_id {
            request["sessionId"] = Value::String(session_id.to_owned());
        }
        let mut bytes =
            serde_json::to_vec(&request).map_err(|e| BrowserError::Protocol(e.to_string()))?;
        bytes.push(0);
        if let Err(error) = self.writer.write_all(&bytes).await {
            return Err(if error.kind() == io::ErrorKind::BrokenPipe {
                BrowserError::Closed
            } else {
                BrowserError::Io(error)
            });
        }
        if let Err(error) = self.writer.flush().await {
            return Err(if error.kind() == io::ErrorKind::BrokenPipe {
                BrowserError::Closed
            } else {
                BrowserError::Io(error)
            });
        }

        let mut frame = Vec::new();
        loop {
            frame.clear();
            let n = self.reader.read_until(0, &mut frame).await?;
            if n == 0 {
                return Err(BrowserError::Closed);
            }
            if frame.last() == Some(&0) {
                frame.pop();
            }
            if frame.is_empty() {
                continue;
            }
            let message: Value = match serde_json::from_slice(&frame) {
                Ok(value) => value,
                Err(_) => continue,
            };
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                // Unsolicited event or reply to another request: skip it.
                continue;
            }
            if let Some(error) = message.get("error") {
                let text = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown CDP error");
                return Err(BrowserError::Protocol(text.to_owned()));
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn pages(&mut self) -> Result<Vec<Page>, BrowserError> {
        let result = self.call(None, "Target.getTargets", json!({})).await?;
        let pages = result
            .get("targetInfos")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|info| info.get("type").and_then(Value::as_str) == Some("page"))
            .filter_map(|info| {
                Some(Page {
                    id: info.get("targetId")?.as_str()?.to_owned(),
                    url: info.get("url")?.as_str()?.to_owned(),
                })
            })
            .collect();
        Ok(pages)
    }

    async fn inspect_page(
        &mut self,
        page_id: &str,
        expression: &str,
        cookie_urls: &[&str],
    ) -> Result<PageSnapshot, BrowserError> {
        let attached = self
            .call(
                None,
                "Target.attachToTarget",
                json!({ "targetId": page_id, "flatten": true }),
            )
            .await?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("missing sessionId".to_owned()))?
            .to_owned();

        let inspected = self
            .inspect_attached(&session_id, expression, cookie_urls)
            .await;
        let _ = self
            .call(
                None,
                "Target.detachFromTarget",
                json!({ "sessionId": session_id }),
            )
            .await;
        inspected
    }

    async fn inspect_attached(
        &mut self,
        session_id: &str,
        expression: &str,
        cookie_urls: &[&str],
    ) -> Result<PageSnapshot, BrowserError> {
        let eval = self
            .call(
                Some(session_id),
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                }),
            )
            .await;
        let value = match eval {
            Ok(reply) if reply.get("exceptionDetails").is_none() => reply
                .get("result")
                .and_then(|res| {
                    (res.get("type").and_then(Value::as_str) == Some("string"))
                        .then(|| res.get("value").and_then(Value::as_str).map(str::to_owned))
                })
                .flatten(),
            Ok(_) | Err(BrowserError::Protocol(_)) => None,
            Err(error) => return Err(error),
        };

        let cookies_reply = self
            .call(
                Some(session_id),
                "Network.getCookies",
                json!({ "urls": cookie_urls }),
            )
            .await?;
        let cookies = cookies_reply
            .get("cookies")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|cookie| {
                Some(Cookie {
                    name: cookie.get("name")?.as_str()?.to_owned(),
                    value: cookie.get("value")?.as_str()?.to_owned(),
                    domain: cookie.get("domain")?.as_str()?.to_owned(),
                })
            })
            .collect();
        Ok(PageSnapshot { value, cookies })
    }

    async fn close_browser(&mut self) -> Result<(), BrowserError> {
        let _ = self.call(None, "Browser.close", json!({})).await?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn fake_browser(script: &str) -> (PathBuf, impl Drop) {
        let dir = ProfileDir::create().unwrap();
        let path = dir.path().join("fake-chromium");
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        (path, dir)
    }

    #[test]
    fn display_detection_reflects_platform_environment() {
        if cfg!(target_os = "macos") {
            assert!(has_display_with(|_| None));
            assert!(!has_display_with(|k| {
                (k == "SSH_CONNECTION").then(|| "1 2 3 4".into())
            }));
            assert!(!has_display_with(|k| {
                (k == "SSH_TTY").then(|| "/dev/ttys001".into())
            }));
        } else {
            assert!(!has_display_with(|_| None));
            assert!(has_display_with(|k| {
                (k == "DISPLAY").then(|| ":0".into())
            }));
            assert!(has_display_with(|k| {
                (k == "WAYLAND_DISPLAY").then(|| "wayland-0".into())
            }));
            assert!(!has_display_with(|k| {
                (k == "DISPLAY").then(String::new)
            }));
        }
    }

    #[test]
    fn browser_discovery_prefers_configured_executable() {
        let dir = ProfileDir::create().unwrap();
        let custom = dir.path().join("my-chrome");
        fs::write(&custom, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&custom, fs::Permissions::from_mode(0o755)).unwrap();

        let path_env = dir.path().as_os_str();
        assert_eq!(
            find_with(Some("my-chrome"), Some(path_env), None),
            Some(custom.clone())
        );
        assert_eq!(
            find_with(Some(custom.to_str().unwrap()), None, None),
            Some(custom)
        );
        assert_eq!(
            find_with(Some("does-not-exist"), Some(path_env), None),
            None
        );
    }

    #[test]
    fn profile_dir_is_private_and_deleted_on_drop() {
        let path = {
            let profile = ProfileDir::create().unwrap();
            let mode = fs::metadata(profile.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
            profile.path().to_path_buf()
        };
        assert!(!path.exists());
    }

    #[test]
    fn debug_hides_cookie_and_script_values() {
        let snapshot = PageSnapshot {
            value: Some("super-secret-token".into()),
            cookies: vec![Cookie {
                name: "sid".into(),
                value: "super-secret-cookie".into(),
                domain: ".example.com".into(),
            }],
        };
        let shown = format!("{snapshot:?}");
        assert!(!shown.contains("super-secret-token"), "{shown}");
        assert!(!shown.contains("super-secret-cookie"), "{shown}");
    }

    #[tokio::test]
    async fn cdp_client_speaks_nul_delimited_json_and_skips_events() {
        let (client_read, mut server_write) = tokio::io::duplex(4096);
        let (mut server_read, client_write) = tokio::io::duplex(4096);

        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(&mut server_read);
            let mut buf = Vec::new();
            let mut requests = Vec::new();
            while reader.read_until(0, &mut buf).await.unwrap() > 0 {
                if buf.last() == Some(&0) {
                    buf.pop();
                }
                let req: Value = serde_json::from_slice(&buf).unwrap();
                buf.clear();
                let id = req["id"].as_u64().unwrap();
                let method = req["method"].as_str().unwrap().to_owned();
                requests.push(method.clone());

                // Send an unsolicited event before the reply to ensure the client ignores it.
                let event = json!({"method": "Target.targetInfoChanged", "params": {}});
                let mut out = serde_json::to_vec(&event).unwrap();
                out.push(0);
                server_write.write_all(&out).await.unwrap();

                let result = match method.as_str() {
                    "Target.getTargets" => json!({
                        "targetInfos": [
                            {"targetId": "W1", "type": "service_worker", "url": "https://example.com/sw.js"},
                            {"targetId": "P1", "type": "page", "url": "https://example.com/app"}
                        ]
                    }),
                    "Target.attachToTarget" => json!({"sessionId": "S1"}),
                    "Runtime.evaluate" => json!({
                        "result": {"type": "string", "value": "{\"ok\":true}"}
                    }),
                    "Network.getCookies" => {
                        assert_eq!(req["params"]["urls"], json!(["https://example.com/"]));
                        json!({
                            "cookies": [
                                {"name": "c", "value": "val", "domain": ".example.com"}
                            ]
                        })
                    }
                    "Target.detachFromTarget" | "Browser.close" => json!({}),
                    other => panic!("unexpected method {other}"),
                };
                let reply = json!({"id": id, "result": result});
                let mut out = serde_json::to_vec(&reply).unwrap();
                out.push(0);
                server_write.write_all(&out).await.unwrap();
                server_write.flush().await.unwrap();
            }
            requests
        });

        let mut cdp = Cdp::new(client_read, client_write);
        let pages = cdp.pages().await.unwrap();
        assert_eq!(
            pages,
            [Page {
                id: "P1".into(),
                url: "https://example.com/app".into(),
            }]
        );
        let snapshot = cdp
            .inspect_page("P1", "window.test()", &["https://example.com/"])
            .await
            .unwrap();
        assert_eq!(snapshot.value.as_deref(), Some("{\"ok\":true}"));
        assert_eq!(
            snapshot.cookies,
            [Cookie {
                name: "c".into(),
                value: "val".into(),
                domain: ".example.com".into(),
            }]
        );
        cdp.close_browser().await.unwrap();
        drop(cdp);

        let methods = server.await.unwrap();
        assert_eq!(
            methods,
            [
                "Target.getTargets",
                "Target.attachToTarget",
                "Runtime.evaluate",
                "Network.getCookies",
                "Target.detachFromTarget",
                "Browser.close",
            ]
        );
    }

    #[tokio::test]
    async fn cdp_client_reports_closed_when_pipe_ends() {
        let (client_read, server_write) = tokio::io::duplex(64);
        let (_server_read, client_write) = tokio::io::duplex(64);
        drop(server_write);
        let mut cdp = Cdp::new(client_read, client_write);
        let err = cdp.pages().await.unwrap_err();
        assert!(matches!(err, BrowserError::Closed), "{err:?}");
    }

    #[tokio::test]
    async fn browser_open_wires_fd_3_and_4_and_deletes_profile_on_close() {
        let script_dir = ProfileDir::create().unwrap();
        let record = script_dir.path().join("args.txt");
        let script = format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > \"{}\"\n\
             # Confirm FD 3 is open and readable (contains the first CDP request).\n\
             dd bs=1 count=1 <&3 >/dev/null 2>&1 || exit 2\n\
             printf '{{\"id\":1,\"result\":{{\"targetInfos\":[{{\"targetId\":\"P1\",\"type\":\"page\",\"url\":\"https://example.com/\"}}]}}}}\\0' >&4\n\
             printf '{{\"id\":2,\"result\":{{}}}}\\0' >&4\n",
            record.display()
        );
        let (fake_browser, _dir) = fake_browser(&script);

        let mut browser = Browser::open(&fake_browser, "https://example.com/login").unwrap();
        let profile_path = browser.profile.as_ref().unwrap().path().to_path_buf();
        assert!(profile_path.exists());

        let pages = browser.pages().await.unwrap();
        assert_eq!(
            pages,
            [Page {
                id: "P1".into(),
                url: "https://example.com/".into(),
            }]
        );
        browser.close().await;

        assert!(!profile_path.exists(), "temporary profile must be removed");
        let args = fs::read_to_string(&record).unwrap();
        assert!(args.contains("--remote-debugging-pipe"), "{args}");
        assert!(
            args.contains("--disable-features=DeviceBoundSessions"),
            "{args}"
        );
        assert!(
            args.contains(&format!("--user-data-dir={}", profile_path.display())),
            "{args}"
        );
        assert!(args.contains("https://example.com/login"), "{args}");
    }
}
