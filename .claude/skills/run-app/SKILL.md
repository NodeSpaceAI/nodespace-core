---
name: run-app
description: Launch the NodeSpace desktop app (dev:tauri) and drive it through the debug bridge to see a change working in the real app. Use when asked to run, start, or screenshot the app, or to confirm a change works outside the test suite.
allowed-tools: Bash, Read, Write, Edit
---

## What this skill is for

Running the real desktop app so you can look at actual rendered nodes. There is
one backend path, the Tauri command layer; no browser mode and no HTTP dev-proxy
exist (ADR-103). Use it when tests pass but you need to *see* something: a
visual change, a layout, an interaction. The app runs in the WKWebView it ships
with and is driven through the debug bridge.

## CRITICAL: never launch the daemon against the user's real database

The daemon defaults to `~/.nodespace/database/nodespace.db` — the user's actual
notes. Two traps, both of which have bitten before:

1. **A bare `nodespaced` starts a daemon against the real database.**
   `nodespaced --help` does not print help. A binary built from a current
   checkout refuses any argument other than `--tray` and `--version` with a
   one-line error and exit status 2 before anything starts, but an older one
   (the installed `/usr/local/bin` or Homebrew daemon, or a stale
   `target/debug/nodespaced`) ignores unknown flags and
   starts serving. Do not probe a binary you did not just build. The flags are
   constants in `packages/daemon/src/main.rs`; the environment variables it
   honours are resolved in `packages/daemon/src/lib.rs`.
2. **`NODESPACED_DB_PATH` alone is not isolation.** The source says so directly
   (`resolve_db_path` doc comment): setting it while inheriting the real home
   "would seed the real `~/.nodespace/databases.toml` with a throwaway path
   (ADR-053)". Observed behavior: the daemon still served the real DB.

**`NODESPACE_HOME` is the correct lever.** It relocates the whole state
directory — database, registry and embedding model — in one variable. Chat
models still load from `$HOME`. Provider settings and API keys are fields of
each database's own settings node (ADR-095), so an isolated daemon's database
starts with none; to test against a provider, add it in the isolated database
(the Settings screen, or the settings node's typed update), never by copying a
real database over it.

## Launch and inspect (debug bridge)

`bun run dev` runs `bun run dev:tauri`, which carries a development-only bridge,
so you can inspect the WKWebView the app ships with. Drive it with `tauri-mcp`.

**Launching the app cannot be isolated from the user's service registration.**
It installs the sidecars into `~/.nodespace/bin-dev`, kills a daemon on the default
socket, and registers the debug launchd label (`app.nodespace.daemon.dev`). That
label is per user, so neither `HOME` nor `NODESPACE_HOME` scopes it, and the app
re-registers it whenever it rebuilds or finds a changed sidecar. A scratch
`HOME` moves the files the app itself writes; it does **not** stop
the app replacing the user's loaded job with one pointing at the scratch install.
The daemon that job starts is run by launchd, which gives it the account's real
`HOME`, so the app writes `HOME` (and `NODESPACE_HOME`, when set) into the job's
environment whenever they differ from the account's; a daemon registered by an
older build lacks them and would create `databases.toml` and `nodespace.db` under
the real `~/.nodespace`. After a scratch launch, check that `~/.nodespace` gained no
`databases.toml`, `database/` or `.model-verify-key`.

### What a scratch launch isolates, and what it still shares

| Thing | Moved by a scratch `HOME` / `NODESPACE_HOME`? |
|---|---|
| Daemon state: `databases.toml`, database files, embedding model, logs, marker | Yes, by `NODESPACE_HOME` (the parent of `.nodespace/`, so `NODESPACE_HOME=/tmp/nsh` gives `/tmp/nsh/.nodespace/...`) |
| The socket the app dials, the sidecar install, the app's own files | Only by `HOME`. The app never reads `NODESPACE_HOME` for its socket, so `NODESPACE_HOME` alone leaves the app dialing the account's own daemon |
| launchd label `app.nodespace.daemon.dev` | No. Per user |
| Chat models | Resolved under the state directory (`NODESPACE_HOME`), unless `NODESPACE_MODELS_DIR` names the directory. A Linux daemon with `NODESPACE_HOME` set created `models/` in the scratch home; a model load was not run |
| Webview storage (`localStorage`, IndexedDB, cookies, cache) | Not moved, but kept apart by `NODESPACE_HOME` on macOS 14 and later: a store of its own, still under the account's `~/Library/WebKit/`. See below |

Use `HOME` and `NODESPACE_HOME` set to the same scratch directory (`/tmp/nsh`),
so the app's socket and the daemon's state agree: the socket is
`/tmp/nsh/.nodespace/daemon-dev.sock` for both, and the registry is
`/tmp/nsh/.nodespace/databases.toml`. A test pins this
(`default_registry_agreement_test`): with one home both sides use the same
socket and the same registry default; with `NODESPACE_HOME` apart from `HOME`
only the daemon moves, and the app does not reach it.

The webview's storage is **not** relocated by `HOME` or `NODESPACE_HOME`.
WKWebView finds the account's home from the account database, and its storage
process is started by the system, so it never sees the app's environment. The
storage lives under `~/Library/WebKit/<app>/` and `~/Library/Caches/<app>/`, where
`<app>` is `nodespace-app` for the unbundled binary `dev:tauri` runs and
`com.nodespace.desktop` for the bundled app; `localStorage` is further keyed by
origin (`http://localhost:1422` under `dev:tauri`).

With `NODESPACE_HOME` set, the app builds its windows with a data store
identifier derived from that path (`packages/desktop-app/app-lib/src/webview_store.rs`;
macOS 14 and later). The webview then uses
`~/Library/WebKit/<app>/WebsiteDataStore/<uuid>/`, a store of its own that holds
its cache too, and starts with empty storage. The same `NODESPACE_HOME` always
names the same store, so a second launch with it finds the first one's storage.
The path is taken as spelled: `/tmp/nsh`, `/tmp/nsh/` and `/private/tmp/nsh` name
three stores, so launch, and compute the uuid to delete, with one spelling. A
launch without `NODESPACE_HOME` uses the default store shared with the user's own
dev runs, and starts with their tab state, active database id and theme.

Observed on macOS 27.2.1 with `HOME=NODESPACE_HOME=/tmp/nsh`: `localStorage` held
only the theme key the page writes on load, the store was
`WebsiteDataStore/c4f331e1-c3cb-5927-ac4e-f2c0b055ab9d`, and the default store,
the shared cache and `~/.nodespace` gained nothing. The store directory stays
after the app quits: delete it when you clean up (below).

**Linux, `systemctl --user`.** Run on Ubuntu 24.04 arm64 (systemd user session,
linger on) with the released v0.3.14 `nodespaced` and `nodespace`. The desktop app
has no Linux artifact, so the unit was written by hand from `systemd_unit_text`,
and the app's own launch and its webview (WebKitGTK) were **not** run. Observed:

| Thing | Result with a scratch `HOME` and `NODESPACE_HOME` |
|---|---|
| The user manager's environment | Its own, fixed at login: `HOME` is the account's real home and `systemctl --user show-environment` has no `NODESPACE_*`. A `HOME` exported to the app or to `systemctl` does not reach a unit |
| Where the app writes the unit | `$HOME/.config/systemd/user/nodespace.service`, so under the scratch home. The user manager does not read it: `daemon-reload` returns 0, then `enable` fails with "Unit file nodespace.service does not exist", `restart` with "Unit nodespace.service not found", and `systemctl --user cat nodespace.service` prints "No files found". The scratch launch gets **no daemon from the service manager**, and the real home is untouched |
| The unit in the account's `~/.config/systemd/user` | The manager runs it, but `enable` writes `default.target.wants/nodespace.service` into the real home, and a unit of that name there is the user's own. **A scratch launch cannot use it without replacing it** |
| Unit with `Environment=HOME=` and `Environment=NODESPACE_HOME=` (what the app writes) | The daemon's environment has both. `databases.toml`, `database/`, `models/`, the socket, the lock and the logs all sit under the scratch home. The real home gained nothing but the `enable` symlink. `nodespace database list` (it asks the daemon, so the path is the daemon's) printed `/tmp/nsh/.nodespace/database/nodespace.db` when the CLI had `HOME` and `NODESPACE_HOME` set, `NODESPACE_HOME` alone, or `HOME` alone. With neither set it dialed the real `~/.nodespace/daemon.sock`. A scratch daemon is reachable only by a client that resolves the scratch home: set `HOME` or `NODESPACE_HOME`, or `NODESPACED_SOCKET`, for the CLI too |
| Unit with only `NODESPACE_HOME=` | The daemon keeps the real `HOME` but state still lands under the scratch home, and the real home gained nothing but the `enable` symlink |
| Unit with neither (a registration made by an older build) | The daemon created `~/.nodespace/databases.toml`, `database/nodespace.db` (with `-wal` and `-shm`) and `models/` under the **real** home. Only the socket, lock and logs, which the unit names outright, were scratch |
| `~/.config`, `~/.local/share`, `~/.cache` | In the runs above, the only change under them was the `systemd/user` entries named above; the headless daemon wrote nothing to `~/.local/share` or `~/.cache` |
| `.model-verify-key` | Not created: nothing verified a model, and no model was loaded |
| The `--tray` unit, as the app writes it, on a host with no display | The daemon panics with "Failed to initialize gtk backend" and `Restart=on-failure` restarts it until the journal reads "Start request repeated too quickly" and the unit is `failed`. The app now writes the unit without `--tray` when neither `DISPLAY` nor `WAYLAND_DISPLAY` is set in its environment (unit tests only; not run on a Linux host), and logs which it chose. A unit written by an older build still has `--tray` |
| Linking against GTK | The daemon needs `libgtk-3`, `libxdo` and `libgomp` even to print `--version`; on a minimal image install `libgtk-3-0t64 libxdo3 libgomp1` |
| Secret store | `keyring` is a dependency on macOS and Windows only (`packages/core/Cargo.toml`); no run was made against a Linux secret service |

How to get a scratch daemon on Linux that writes nothing to the real home: do not
use the unit file. Start the daemon as a transient unit, which the manager keeps in
`/run/user/$UID/systemd/transient/` and which writes no unit file or symlink. This
is a **headless** daemon: no `--tray` and no `NODESPACE_UI_BINARY`, unlike the
app's unit, so it also avoids the GTK panic above. `append:` does not create the
log directory, so make it first, and set `NODESPACED` to the binary under test:

```bash
SCRATCH=/tmp/nsh                       # short: the socket path has a length limit
NODESPACED=/path/to/nodespaced         # the binary you built or downloaded
mkdir -p "$SCRATCH/.nodespace/logs"
systemd-run --user --unit=nsh-daemon --collect \
  -E HOME="$SCRATCH" -E NODESPACE_HOME="$SCRATCH" \
  -E NODESPACED_SOCKET="$SCRATCH/.nodespace/daemon.sock" \
  -p StandardOutput="append:$SCRATCH/.nodespace/logs/nodespaced.log" \
  -p StandardError="append:$SCRATCH/.nodespace/logs/nodespaced-error.log" \
  "$NODESPACED"
```

That recipe, pasted as written, left a before and after listing of the real home
identical. Reach the daemon with `HOME` or `NODESPACE_HOME` set for the CLI. Stop it
with `systemctl --user stop nsh-daemon`. To exercise the app's own unit writing, set
`HOME` and `NODESPACE_HOME`, check `systemctl --user cat nodespace.service` shows
the scratch unit, and expect the manager not to see it (above). To exercise the
unit itself, put it in the real `~/.config/systemd/user` only on a machine where no
`nodespace.service` exists, and remove it and its `default.target.wants` link
afterwards (`systemctl --user disable`, then delete the file and `daemon-reload`).
Take a `find "$HOME" -printf '%y %p %T+\n' | sort` listing before and after, and
diff them: `~/.nodespace` must not appear.

On Linux a scratch launch still shares the `enable` symlink in the real config
directory and the user's own `nodespace.service` name when the unit file is used;
the transient unit avoids both. What a scratch launch on Linux shares with the real home is exactly: the `enable` symlink under the real `~/.config/systemd/user/default.target.wants/` and the name `nodespace.service`; avoid both by using the transient unit above instead of the app's unit. The app's own launch on Linux is unverified: no Linux desktop build exists yet, so that check is still to do.

Still unchecked on Linux: the app's launch, the webview's storage (WebKitGTK keeps
it under `$XDG_DATA_HOME` and `$XDG_CACHE_HOME`, which a scratch `HOME` moves only
when those are unset), and the secret store.

On macOS, get the user's go-ahead before launching it, and restore afterwards.
That one go-ahead covers the launch and the launchd steps below: run them as
written, without asking the user to approve a plan or each step.

### Before and after a launch: the launchd jobs (macOS)

Two per-user jobs exist. `app.nodespace.daemon.dev` is the user's dev job; a
scratch launch replaces it, and you put it back. `app.nodespace.daemon` is the
installed app's job (`/Library/LaunchAgents/app.nodespace.daemon.plist`, program
`/usr/local/bin/nodespaced`, serving the user's live data): **never boot it out,
bootstrap it, kickstart it or kill its daemon.** Its pid must be the same before
and after the run.

The app writes its plist to `$HOME/Library/LaunchAgents`, so a scratch `HOME`
leaves the user's file, `~/Library/LaunchAgents/app.nodespace.daemon.dev.plist`,
in place; only the loaded job changes. Restoring is booting the scratch job out
and bootstrapping that file again.

`launchctl print` also shows the pid, run counts and times, which change on any
restart, so the record and the comparison keep only the job's `path`, `program`,
`arguments` and `environment`. Keep the record outside the scratch home, which
cleanup removes; it holds the job's environment, so delete it at the end.

**Before the launch** (in the same shell you will restore from):

```bash
REC=/tmp/nsh-launchd; mkdir -p "$REC"
DEV=gui/$(id -u)/app.nodespace.daemon.dev
LIVE=gui/$(id -u)/app.nodespace.daemon
DEV_PLIST="$HOME/Library/LaunchAgents/app.nodespace.daemon.dev.plist"
job() { launchctl print "$1" | awk '/^\t(path|program) = /{print} /^\t(arguments|environment) = \{/{b=1} b{print} b&&/^\t\}/{b=0}'; }
job "$DEV" > "$REC/dev.before" 2>/dev/null
[ -s "$REC/dev.before" ] && echo "dev job loaded" || echo "no dev job loaded"
cp "$DEV_PLIST" "$REC/dev.plist" 2>/dev/null
launchctl print "$LIVE" | awk '/^\tpid = /{print $3}' > "$REC/live.pid"
ls -A ~/.nodespace > "$REC/nodespace.before"
cat "$REC/dev.before" "$REC/live.pid"
```

The `path` line in `dev.before` must be `$DEV_PLIST`. If it names another file,
restore from that file instead. If no dev job is loaded, there is nothing to
bootstrap afterwards: the after steps boot the scratch job out and stop.

**After the launch**, once the dev app has quit:

```bash
launchctl bootout "$DEV"
while launchctl print "$DEV" >/dev/null 2>&1; do sleep 1; done
[ -s "$REC/dev.before" ] && launchctl bootstrap gui/$(id -u) "$DEV_PLIST"
job "$DEV" > "$REC/dev.after" 2>/dev/null
diff "$REC/dev.before" "$REC/dev.after" && echo "dev job restored"
[ "$(launchctl print "$LIVE" | awk '/^\tpid = /{print $3}')" = "$(cat "$REC/live.pid")" ] && echo "live daemon untouched"
ls -A ~/.nodespace | diff "$REC/nodespace.before" - && echo "~/.nodespace unchanged"
```

- The wait loop matters: a bootstrap while the old job still shows `SIGTERMed`
  fails with `5: Input/output error`.
- If `$DEV_PLIST` is missing, bootstrap `$REC/dev.plist` after copying it back
  to `$DEV_PLIST`.
- All three checks must print their line. An empty `diff` with `dev job
  restored` is the evidence the job is back; a changed live pid or a new name in
  `~/.nodespace` (such as a `databases.toml`, `database/` or `.model-verify-key`
  that was not there before) means the run reached the user's state: stop and
  tell the user.
- Then `rm -rf "$REC"`.

The steps of a scratch launch:

1. Run the before steps above.
2. Pick a short scratch home (`/tmp/nsh`) and pre-seed it: copy
   `target/debug/binaries/nodespaced-<triple>` and `nodespace-<triple>` to
   `/tmp/nsh/.nodespace/bin-dev/nodespaced` and `nodespace`.
3. Start that daemon with `HOME=/tmp/nsh`,
   `NODESPACED_SOCKET=/tmp/nsh/.nodespace/daemon-dev.sock`, `NODESPACE_HOME=/tmp/nsh`.
   The log must say `/tmp/nsh/...`, never `/Users/<you>/.nodespace/`.
4. Launch with `HOME=/tmp/nsh NODESPACE_HOME=/tmp/nsh CARGO_HOME=… RUSTUP_HOME=…
   bun run dev:tauri` (literal paths for the two; a scratch HOME otherwise makes
   rustup download the toolchain `rust-toolchain.toml` pins afresh).
   `NODESPACE_HOME` gives the webview a store of its own (above).
   Do not set `NODESPACED_SOCKET` for the app: the app registers a daemon on its
   home socket, so the two must agree.
5. Afterwards run the after steps above, then stop the scratch daemon and
   remove `/tmp/nsh`. Delete the scratch webview store,
   `~/Library/WebKit/nodespace-app/WebsiteDataStore/<uuid>/`; the uuid is
   `python3 -c "import uuid; print(uuid.uuid5(uuid.UUID(int=0x6f1c2a5e8d3b4c719e0ab4d257c8e913), '/tmp/nsh'))"`.
   Leave `WebsiteData/` alone: it is the user's own store.

### Running beside the installed app (macOS)

The dev build has the installed app's identifier, `com.nodespace.desktop`. The
single-instance plugin locks on `/tmp/<identifier, with . and - as _>_si.sock`,
which is not under `HOME`, so a scratch home does not move it. While the
installed NodeSpace.app runs, the dev app hands its launch to it and exits right
after cargo's `Running target/debug/nodespace-app` line, having written nothing to
the scratch home.

Do not quit the installed app. Give the dev build its own identifier for the one
run instead, with a config override file kept outside the repository and never
committed: `{"identifier": "com.nodespace.desktop.scratch"}`. With the sidecars
already built (`bun run build:sidecars --debug`), run the last step of `dev:tauri`
with the override as a second `--config` (step 4 with this command in place of
`bun run dev:tauri`):

```bash
cd packages/desktop-app
env HOME=/tmp/nsh NODESPACE_HOME=/tmp/nsh CARGO_HOME=/Users/<you>/.cargo RUSTUP_HOME=/Users/<you>/.rustup \
  bunx tauri dev --features devtools,debug-bridge \
  --config src-tauri/tauri.debug-bridge.conf.json \
  --config <scratch dir>/tauri.scratch-id.conf.json \
  -- --bin nodespace-app
```

- **What it avoids:** quitting the installed app. The dev app locks on
  `/tmp/com_nodespace_desktop_scratch_si.sock`, beside the installed app's
  `/tmp/com_nodespace_desktop_si.sock`. Stopping the dev app with ctrl+c leaves its
  socket behind: delete that one at cleanup, never the installed app's.
- **What it does not change:** everything else above. The app still replaces the
  `app.nodespace.daemon.dev` registration, and it replaced a hand-started scratch
  daemon with that job pointing at the scratch install, so step 5 still applies.
  The webview store is still under `~/Library/WebKit/nodespace-app/`, named
  after the binary: observed on macOS 27.2, nothing named after the scratch
  identifier appeared under `~/Library/WebKit` or `~/Library/Caches`.
- **The link scheme:** the `nodespace` scheme belongs to `com.nodespace.desktop`
  (`app-lib/src/deep_link.rs`), and the scratch build does not take it. A debug
  build never registers the scheme (`registration_policy`), macOS never registers
  at runtime, and `tauri dev` runs an unbundled binary that Launch Services does
  not record. Observed: after the run, `lsregister -dump` held no `nodespace:`
  claim and no entry for the scratch identifier. The cost is that a `nodespace://`
  link opened during the run does not reach the dev app, so links cannot be tested
  this way. Never bundle with the override (`tauri build`): a bundle is recorded
  by Launch Services, and one that declares the scheme under another identifier
  competes with the installed app for it.

A session that cannot set `HOME` (a worktree-isolated agent) cannot do step 3
or 4; have the user run them in their own terminal.

```bash
bunx tauri-mcp driver-session start      # 127.0.0.1:9223; --port N for another app
bunx tauri-mcp webview-dom-snapshot --type accessibility
bunx tauri-mcp webview-execute-js --script "(() => document.title)()"
bunx tauri-mcp webview-interact --action click --selector ".node__content--view"
bunx tauri-mcp webview-keyboard --action type --selector "textarea.node__content" --text "hi"
bunx tauri-mcp read-logs --source console --lines 20
bunx tauri-mcp ipc-execute-command --command list_databases
bunx tauri-mcp webview-screenshot        # writes a .jpg into the cwd: delete it
bunx tauri-mcp driver-session stop
```

- A fresh scratch database shows a "Who are you?" modal over the page; click
  `Skip` first (`--selector Skip --strategy text`).
- Clicking `.node__content--view` enters edit mode; the textarea exists only then.
- `ipc-monitor` sees only `window.__TAURI__.core.invoke` calls, not the app's own
  traffic, and a reload resets it.
- `hover` and `right-click` dispatch synthetic events (`focus` is untested; `isTrusted:
  false`): JS handlers fire, but CSS `:hover` does not apply, so hover styles
  cannot be verified this way.
- A second app takes the next free port from 9223; target it with `--port`.

Create nodes by typing into the real textarea through the bridge
(`webview-interact` to click `.node__content--view`, then `webview-keyboard`
to type). Markdown prefixes (`# `, `[] `, `> `, `1. `) change node type, but
typing them fast races the input handler and mangles the text; do not trust the
resulting text, and do not report it as correct content.

Routes are a dead end: the root layout renders the app shell for every path.

## Toggle themes

`.dark` / `.light` live on `documentElement`; set them with `webview-execute-js`:

```js
document.documentElement.classList.remove('dark');
document.documentElement.classList.add('light');
```

Always check both — light-mode-only verification misses the case where
something inherits `--foreground` and turns near-white on dark.

## Clean up

End the driver session, restore the launchd registration and delete the scratch
webview store as above, and delete stray screenshots (and `.playwright-mcp/`)
from the repo before committing. Confirm `~/.nodespace/database/nodespace.db` has
an mtime that predates your session, and that a `find` listing of `~/.nodespace`
and `~/Library/WebKit/nodespace-app` taken before the launch matches one taken
after the cleanup.

## Reading colors accurately

Computed values beat eyeballing a screenshot. Measure on a real rendered
element:

```js
getComputedStyle(document.querySelector('.node-icon svg circle:last-of-type')).fill
```

A probe element resolves a variable without needing a rendered node:

```js
const p = document.createElement('div');
document.body.appendChild(p);
p.style.color = 'hsl(var(--node-text))';
const v = getComputedStyle(p).color;
p.remove();
```

## Quick reference

| Thing | Value |
|---|---|
| Launch | `bun run dev` (= `bun run dev:tauri`) |
| Bridge | `bunx tauri-mcp`, port 9223 |
| Launchd label (per user, not isolable) | `app.nodespace.daemon.dev` |
| Isolation lever for a standalone daemon | `NODESPACE_HOME` (**not** `NODESPACED_DB_PATH` alone) |
| Socket path | Must be short — never the scratchpad |
| Real DB (never touch) | `~/.nodespace/database/nodespace.db` |
