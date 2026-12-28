---
status: proposed
---

# Sign in through a browser window slackers opens, to a Slack session of its own

`:signin WORKSPACE` opens a browser window on Slack's sign-in page, in a new, empty browser profile. The user signs in
there as they would anywhere: single sign-on, two-factor codes, passkeys and CAPTCHAs are the browser's to handle.
Once Slack's web client has loaded, slackers reads the Workspace's `xoxc-` token from it and the `d` cookie (and
`d-s`, when there is one) from the browser. It then closes the window, deletes the profile and signs in. The
credentials go to the system keyring, as [ADR 0001](0001-slack-session-token-auth.md) asks, only once Slack has
accepted them: a failed attempt leaves what was stored alone. When the web client holds tokens for several
Workspaces, slackers asks which one the label stands for.

That sign-in is slackers' own: a Slack session that nothing else holds. Signing in to another Workspace, or out of
Slack, in the user's browser no longer signs slackers out. Each Workspace gets a session of its own, so signing in to
one again never disturbs another. When Slack refuses a Workspace's credentials (`invalid_auth` and the like), slackers
shows it as signed out and says that `:signin` brings it back. A Workspace with nothing in the keyring starts the same
way, so a first run needs no keyring commands.

What keeps it as safe as copying the credentials by hand:

- **Nothing of the user's browser.** The profile is new and empty, in a directory only the user can read
  (`$XDG_RUNTIME_DIR` on Linux, `$TMPDIR` on macOS), and it's deleted once signing in ends, whether it worked or
  not. slackers never opens the user's own browser profile, and reads no site's cookies but Slack's.
- **No port.** slackers drives the browser with the Chrome DevTools Protocol over a pipe (`--remote-debugging-pipe`),
  not over a TCP port, which any local process could connect to while the browser holds the new session.
- **Only Slack's.** It reads the `d` and `d-s` cookies of `slack.com`, and runs its one script only in a tab on a
  `slack.com` page.
- **The keyring, as before.** On Linux, slackers sends secrets to `secret-tool` on standard input. On macOS, it
  passes the bytes directly to the Keychain through the Security framework because the interactive `security`
  tool can truncate long values. Secrets never appear in command-line arguments or logs.

Without a Chromium-based browser (Chrome, Chromium, Brave, Edge, Vivaldi; `browser = "…"` in the config names one), or
without a display, as over SSH, `:signin` asks for the token and the cookies in masked prompts and stores them itself.
The README's devtools steps stay for that case, without the keyring commands.

`:signout WORKSPACE` ends that Workspace's session with Slack and deletes its credentials. The session being slackers'
own, the browser stays signed in.

Knowledge of Slack's side (the sign-in page, where the web client keeps its tokens, the cookies' names) stays in
slackers-slack, with the rest of ADR 0001's web-client knowledge. Driving the browser is a module of its own that knows
nothing of Slack.

## Considered options

- **Copying by hand, as now.** Tokens and cookies copied from the developer tools into keyring commands, and the `d`
  cookie goes stale whenever the browser signs in elsewhere.
- **Signing in with a code Slack emails** (as mautrix-slack does: `signup.checkEmail`, `signin.confirmCode`,
  `signin.findWorkspaces`, `auth.loginMagicBulk`). It needs no browser, but doesn't cover single sign-on, which an
  Enterprise Grid such as Red Hat's likely requires. Its CAPTCHAs need a browser anyway, and it adds more undocumented
  methods. It could come later, for Workspaces without single sign-on.
- **Reading the cookies of the user's browser, or of Slack's desktop application.** That shares their session, which
  is what signs slackers out today, and means decrypting another program's whole cookie store.
- **A Slack app with OAuth.** ADR 0001's reasons stand.
- **A web view of slackers' own** (WebKitGTK, WKWebView). That puts a GUI toolkit in a terminal application, and some
  identity providers refuse embedded web views; Google's sign-in does.
- **Firefox**, which speaks WebDriver BiDi rather than CDP: a second protocol, for later if wanted.

## Consequences

- With a Chromium-based browser, signing in is one command; without one, it's the prompts.
- Where the web client keeps its tokens (`localStorage.localConfig_v2`) is undocumented and can change without
  notice, like the methods ADR 0001 lists.
- The keyring holds a `d` cookie (and `d-s`) per Workspace rather than one shared by all. The shared entries are still
  read for a Workspace without its own, until it signs in again.
- This amends ADR 0001. Signing in elsewhere in the browser no longer invalidates the stored cookie of a Workspace
  signed in this way. The notice "signed out: copy a fresh d cookie from the browser into the keyring" becomes
  "signed out: `:signin WORKSPACE`". The README's sign-in section shrinks to `:signin`, with the manual steps as the
  fallback.
- Slack ties the sessions Chrome and Edge have made since 2026-11-16 to a key the browser holds
  ([Device Bound Session Credentials](https://slack.com/help/articles/56154497058195)), and refuses their cookies
  elsewhere with `dbsc_cookie_invalid`. The profile is deleted, and the key with it, so slackers launches the browser
  with `--disable-features=DeviceBoundSessions` to get an ordinary session. That gives up the protection for slackers'
  session: credentials stolen from the keyring work on another machine. An org may not want that, and Slack or
  Chromium can end it. The user's own browser keeps the protection.
- Slack lists one more session per Workspace, and may notify the user of each new sign-in. "Sign out of all other
  sessions" in Slack signs slackers out too. An org that limits how long sessions last asks for `:signin` that often.

## To check before building

As for ADR 0001, a spike first:

- Red Hat's single sign-on in a browser slackers drives: whether it lets the sign-in through, and which token the web
  client then holds for the Grid (org-level, as the one stored today is?).
- Whether Slack needs `d-s` at all: mautrix-slack sends only `d`.
- The web client's sign-out call, for `:signout`.
- A Rust CDP client that works over the pipe. Failing one, the few methods needed (open a tab, evaluate a script, read
  cookies, close the browser) over the pipe's NUL-separated JSON.
