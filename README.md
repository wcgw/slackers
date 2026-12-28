# slackers

A terminal Slack client that groups Conversations by subject across Workspaces, rather than one Workspace at a time.

![slackers in Ghostty: CNCF's #praxis, with its newest post's Thread open beside it](docs/screenshot.png)

Channels from different Workspaces that belong to the same subject (a project, a team) go together in a **Virtual
Workspace**, which lights up when any of them has something unread. DMs stay with their Workspace. The words used
here, and in the code, are defined in [CONTEXT.md](CONTEXT.md).

## What it does

- **Every Workspace at once**: the sidebar lists your Virtual Workspaces, then each Workspace's other Channels and
  DMs, with unread and Mention badges; **Activity** merges every Workspace's Mentions, Reactions, Thread Replies and
  DMs, newest first; your Followed Threads with unread Replies have a section of their own.
- **Picks up where you left off**: a Conversation or Followed Thread opens on its first unread Message, under a "new"
  rule, and is marked read once you reach its newest.
- **Reading**: Threads open beside their Conversation; images, animated GIFs, Custom Emoji and avatars show inline;
  who's typing shows on the status line, and whether a DM's other person is active on its sidebar icon.
- **Writing**: @-mentions, `:emoji:` and slash commands complete as you type; reactions, editing your Messages,
  marking Messages unread, and pressing apps' buttons (such as Giphy's).
- **Desktop notifications** for DMs, Mentions and Replies in your Followed Threads, while the window doesn't have
  focus.

## Requirements

- A terminal; [Ghostty](https://ghostty.org) for the best of it. Pictures use the kitty graphics protocol's Unicode
  placeholders in Ghostty and kitty, and half blocks elsewhere, as in tmux.
- A [Nerd Font](https://www.nerdfonts.com) for the icons, which Ghostty, kitty and WezTerm ship; elsewhere they're
  plain characters (`:set icons=nerd` or `plain` says otherwise).
- Linux, with `secret-tool` from libsecret and a Secret Service keyring (GNOME Keyring, KeePassXC, …), or macOS.
- Rust 1.99 or newer, to build it. slackers runs in [wcgw-kit](https://github.com/wcgw/wcgw-kit) (see
  [ADR 0003](docs/adr/0003-run-in-wcgw-kit.md)), at its `v0.1.0` tag, which cargo fetches.

## Install

```sh
cargo install --path crates/slackers
```

or `cargo build --release` and run `target/release/slackers`.

## Sign in

slackers signs in to each Workspace as Slack's web client does, with a Slack session of its own (see
[ADR 0001](docs/adr/0001-slack-session-token-auth.md) and
[ADR 0004](docs/adr/0004-a-slack-session-of-its-own.md)). Credentials live in your system keyring. On macOS,
slackers uses the Keychain API directly. If an earlier version saved a truncated token or cookie, run
`:signin WORKSPACE` again to replace it.

List your Workspaces in `config.toml` (below), start slackers, and run:

```vim
:signin WORKSPACE
```

slackers opens a Chromium-based browser window (Chrome, Chromium, Brave, Edge or Vivaldi; set `browser = "…"` in
`config.toml` to name one) on Slack's sign-in page in a fresh, empty profile. Sign in there as usual (SSO, 2FA,
passkeys). If the browser asks to open the Slack desktop app, cancel that prompt. slackers opens the web client
in the same browser once Slack sets its session cookie. If you stay on the launch page, choose **Use Slack in your
browser** there.

Once the web client loads, slackers reads that Workspace's `xoxc-` token and Slack's `d` cookie (and `d-s`, when
present), closes the window, deletes the profile, checks the credentials with Slack, stores them in the keyring and
signs in. Each Workspace gets its own Slack session, so signing in or out in your regular browser doesn't disturb
slackers.

Slack ties the sessions Chrome and Edge make to the browser that made them
([Device Bound Session Credentials](https://slack.com/help/articles/56154497058195)), so slackers turns that off in the
window it opens, and only there. Its session then lacks that protection: whoever copies the token and cookie out of
your keyring can use them on another machine.

`:signout WORKSPACE` ends that Workspace's session with Slack and deletes its credentials from the keyring.

### Without a browser (or over SSH)

Without a Chromium-based browser or a display (or with `:signin! WORKSPACE`), `:signin` asks for the token and
cookies in masked prompts and stores them in the keyring itself. To copy them from another browser:

1. In Firefox, sign in to the Workspace, then open <https://app.slack.com>. Slack refuses cookies copied from Chrome
   or Edge (`dbsc_cookie_invalid`).
2. Open the developer tools.
3. **Token** (`xoxc-…`): in the console, run
   `Object.values(JSON.parse(localStorage.localConfig_v2).teams).map(t => [t.name, t.token])`.
4. **Cookies**: under the site's storage, in the cookies for `.slack.com`, copy the value of `d` (`xoxd-…`) and, if
   there is one, `d-s`.

## Configure

`~/.config/slackers/config.toml` (or under `$XDG_CONFIG_HOME`):

```toml
# Workspaces to sign in to, by their label in the keyring, in sidebar order.
workspaces = ["redhat", "cncf"]

# Optional: Chromium-based browser to open for :signin.
# browser = "chromium"

[[virtual_workspace]]
name = "Kuadrant"
channels = ["redhat#kuadrant", "cncf#kuadrant-dev"]
```

`:vw add NAME` puts the open Channel in the Virtual Workspace called NAME, creating it if need be, and `:vw rm NAME`
takes it out; slackers rewrites the file, keeping its comments and layout.

Logs go to `~/.local/state/slackers/slackers.log` (or under `$XDG_STATE_HOME`).

## Keys

slackers runs in [wcgw-kit](https://github.com/wcgw/wcgw-kit), which works as Neovim does: motions, counts, `/`
search, folds, windows (`<C-w>h`, `<C-w>l`), the jumplist (`<C-o>`, `<C-i>`), `:` commands with
completion, `:map` and `:hi`. `:help` lists every key and command, after `<Space>` which-key shows what may follow,
and `:qa` quits, once Slack has what you just sent (`:qa!` doesn't wait). Settings, maps and colours go in
`~/.config/slackers/init.vim`, after `~/.config/wcgw/init.vim`, which every wcgw app reads.

| Key | Command | Does |
|---|---|---|
| `<CR>`, a double click | `:open` | Opens what's under the cursor: a sidebar row, a Message's Thread, a link, an Activity item's Message; folds a sidebar section by its header |
| `<C-t>` | `:pop` | Back from what was opened |
| `q` | `:exit` | Closes the window, as a Thread's beside its Conversation; from the Conversation or the sidebar, quits rather than leave the sidebar alone, as `:qa` does |
| `\` | `:sidebar` | Hides the sidebar from within it, goes to it from elsewhere, and brings it back |
| `za` `zo` `zc` `zM` `zR` | | Fold the sidebar's sections |
| `<Space>ff` | `:pick conversations` | Finds a Conversation by name, fzf-style, as every app finds its own; `<Space>fb`, `fh`, `fk`, `fC`, `fj` find buffers, help, keys, commands and jumps |
| `<Space>a` | `:activity` | Activity |
| `i` | `:startinsert` | Writes in the Conversation's or Thread's composer |
| `A` | `:amend` | Edits your Message in the composer; `Enter` saves it, `Esc` gives it up |
| `+` | `:react [emoji]` | Reacts to the Message, or takes your reaction back |
| `U` | `:unread` | Marks the Message unread, and those after it |
| `K` | `:details` | Who wrote the Message and when, who reacted, its buttons and where it leads; `K` again goes into the card, where `Enter` presses a button or opens a link |
| `gx` | `:browse link` | Opens the link under the cursor, or the Message's; with several, picks one (`Ctrl-y` yanks it), or a button |
| `gX` | `:browse` | Opens the Message in Slack's web client |
| `gy` | `:yanklink` | Copies the link under the cursor, or the Message's on Slack's web client |

In the composer, `Enter` sends, `Shift-Enter` or `Alt-Enter` breaks the line, `@`, `:` and `/` complete people, emoji
and commands (`Ctrl-n`/`Ctrl-p` choose, `Enter` picks), `↑` in an empty composer edits your last Message there,
`Ctrl-x Ctrl-e` hands the Draft to `$EDITOR`, and `Esc` leaves it, or gives up an edit. What slackers tells you, such
as why a Message wasn't sent, shows in the command line until the next key; `:messages` lists it all.

The mouse works too: a click puts the cursor where it lands, a double click opens what it lands on, as in every
wcgw app, the wheel scrolls the window under it, and a click on the composer writes there. Hold Shift to select text, as most terminals let you while an app uses the mouse.

Drafts are written in Markdown: `**bold**`, `_italic_`, `~~strike~~`, `` `code` ``, code blocks, `> quotes`,
headings and `[links](https://…)` post as Slack shows them, and editing a Message brings it back in Markdown. `*bold*`
stays bold, as in Slack. Headings post as bold lines, and code blocks lose their language: Slack has neither.

A Draft starting with `/` runs that slash command, as in Slack: start it with a space to post it as text. When a
command posts for you elsewhere, as `/dm @someone hi` does, slackers follows it there.

## License

[GPL-3.0-or-later](LICENSE).
