<div align="center">
  <img src="docs/assets/banner.svg" alt="wicket — the port-forwarding companion your ssh config deserves" width="100%">

  <p>
    <a href="https://github.com/theoparashkevov/wicket/releases"><img src="https://img.shields.io/github/v/release/theoparashkevov/wicket" alt="latest release"></a>
    <a href="https://github.com/theoparashkevov/wicket"><img src="https://img.shields.io/github/last-commit/theoparashkevov/wicket/main" alt="last commit"></a>
    <a href="https://github.com/theoparashkevov/wicket/stargazers"><img src="https://img.shields.io/github/stars/theoparashkevov/wicket" alt="stars"></a>
  </p>

  <p><em>the port-forwarding companion your ssh config deserves.</em></p>
</div>

**wicket** is a standalone TUI that gives you the VS Code Remote “port
auto-discovery” experience on your own machine. Start an app on a remote
host; within seconds it is reachable on `localhost:<port>`. Stop the app;
the forward disappears.

- **OpenSSH all the way down** — ControlMaster multiplexing, keys, agent and
  `~/.ssh/config` are inherited unchanged. No libssh2, no reimplemented
  crypto.
- **Self-healing** — the watcher owns the master connection: on network
  blips it restarts the master and re-forwards everything.
- **Process-aware ports** — each forward shows the remote listener (icon,
  name, user, pid, full command line) and the local clients using it.
- **A real dashboard** — host rail, aligned port table, inspector, actions
  panel, context menus, searchable palette, and clickable suggestions.
- **Every forwarding direction** — local `-L`, reverse `-R`, and dynamic
  `-D` SOCKS5 proxies, with an optional verified self-update.

Docs: <https://wicket.parashkevov.me/>

## Install

Grab the latest release package from
[GitHub releases](https://github.com/theoparashkevov/wicket/releases),
unpack it, and run the bundled installer:

```sh
tar -xzf wicket-v<tag>-linux-x86_64.tar.gz
sh install.sh                 # installs into ~/.local/bin
sh install.sh --check         # download + verify only
sh install.sh --prefix /opt/wicket
```

The installer downloads `wicket-<tag>-<os>-<arch>.tar.gz`, verifies it
against the release’s `.sha256` asset, and refuses to install on a
mismatch. Prefer building it yourself?

```sh
cargo install --path .                 # from a checkout
cargo install --git <this repo's url>  # straight from git
cargo build --release                  # or just build it
```

## Requirements

- OpenSSH client on your machine.
- Remote host in `~/.ssh/config` with multiplexing enabled:
  ```
  ControlMaster auto
  ControlPath ~/.ssh/cm-%r@%h:%p
  ControlPersist 30m
  ```

Linux and macOS are supported: clipboard (`wl-copy`/`xclip`/`pbcopy`),
notifications (`notify-send`/`osascript`), and connection/process lookups
(`ss`/`lsof`) fall back per platform. The remote side needs `ss` for
listener discovery; processes owned by other users show name/pid only.

## Quick start

```sh
wicket dev-teo                    # watch the "dev-teo" ssh alias
wicket dev prod --poll 3          # watch several hosts at once
wicket --host dev-teo --poll 3    # same thing via the flag
```

1. Start a listener on the remote host — it appears as a local forward.
2. Press `Enter` on a row for the full port-details modal: listener user,
   pid, exe, cwd, complete command line, traffic, and clients.
3. Right-click a row or host for the context menu (details, copy, add,
   drop, disconnect).

## What you see

- A padded header with clickable `PORTS` / `HOSTS` tabs: click an inactive
  tab to switch, click the active tab (or `▾` / `v`) for a view dropdown that
  scales to future views; the focused pane is highlighted (`view_titles`
  setting, default on).
- Host rail with health, pause state and counts; wide terminals also get an
  inspector and a clickable Actions panel. Connecting from the host browser
  stays there (password prompts included) and jumps to that host's ports
  view once the connection is actually up.
- A port table that shows app/process icons, local port, target, connection
  count, traffic rate and age.
- Host aliases show their ssh-config details in brackets
  (`dev-box (demo@demo.internal)`).
- Local and Remote port explorers (`local` / `remote` panes): tables of every
  listening port with its app, PID, user, bind/protocol and command. `/`
  filters by app/port/pid/user/cmd and `S` sorts by port, app, or pid;
  selecting a row shows the process in the inspector; `Enter` or `A` opens
  add-forward prefilled for that host/port (remote row → `-L`, local row →
  `-R` to the selected host).
- A resizable log, filterable and scrollable, with line-level details.
- A footer with host health and up to three clickable suggested actions,
  ranked by focus and usage.

## Configuration

Defaults live in `$XDG_CONFIG_HOME/wicket/config.toml` (fallback
`~/.config/wicket/config.toml`). CLI flags override config values.

```toml
host = "dev-teo"            # single host (ssh config alias)
hosts = ["dev-teo", "prod"] # or several; overrides `host`
import = "dev-*"            # also watch matching ~/.ssh/config aliases
poll = 5                    # seconds between listener scans
dev-teo.poll = 2            # per-host poll override
dev-teo.bind = "0.0.0.0"    # local bind address for forwards
dev-teo.map = "8080=80"     # local=remote port pairs
dev-teo.remote = "9090=3000" # reverse: expose remote 9090 → local 3000 (-R)
dev-teo.dynamic = "1080"    # dynamic SOCKS5 proxy (-D) on local :1080
icons = true                # Nerd Font icons for process names (default on)
log_level = "info"          # debug | info | warn
include = [3000, 8080]      # if set, forward ONLY these ports
exclude = [5432]            # otherwise forward all except these (and :22)
forward_always = [3000]     # keep local listeners up before the app starts
notify = true               # desktop notification on forward add/drop
auto_update = true          # check GitHub releases for a newer wicket
view_titles = true          # top PORTS/HOSTS view + pane heading bar (default on)
askpass_max = 3             # password/passphrase popup attempts per host
```

Unknown keys or malformed lines are skipped with a stderr warning. The
config file is hot-reloaded: `poll`, include/exclude, `forward_always`,
per-host `bind`/`map` (new forwards), per-host `remote`/`dynamic`, `notify`,
`askpass_max`, `icons`, `auto_update` and `log_level` apply without a
restart. `host`/`hosts`/`import` still need one.

## Keys

| key | action |
|-----|--------|
| `q` | quit (forwards survive via ControlPersist) |
| `↑`/`↓`/`jk` | select forward / host / log line |
| `Enter` | port-details modal (forwards) / open add-forward for the selected explorer row |
| `local`/`remote` | switch to the local/remote port explorers (also in `Tab` cycle) |
| `A` / `R` / `D` | add local / reverse / dynamic SOCKS5 forward (addresses validated live) |
| `d` | drop selected forward |
| `Tab` | cycle focus: hosts → forwards → log |
| `a` | retry a conflicted or privileged/busy local port on a free unprivileged port (>=1024) |
| `m` | restart master + re-forward |
| `p` | pause / resume watching |
| `u` | check for updates / install when offered |
| `x` | disconnect the selected/active host (works from host rail, forward row, or host browser) |
| `i` | toggle the inspector on narrow terminals |
| `I` | toggle Nerd Font process icons |
| `s` | toggle PORTS / HOSTS views |
| `v` | open the view switcher dropdown (or click the header tabs) |
| `?` | actions sheet; `Ctrl-K` searchable palette |
| right-click | context menu on a forward or host |

The footer shows host health and suggested actions; `?` lists everything
wicket can do, ordered by context and how often you use each action.

## Auto-update

When `auto_update` is on, wicket checks the latest release on
<https://github.com/theoparashkevov/wicket> at startup (and on `u`). A
modal offers **Update now**, **Later**, or **Skip this version**. The
archive is verified against its `.sha256` asset before the current binary
is replaced; on failure the old binary is restored. Headless mode only logs
availability.

## Headless / systemd

`wicket --headless` skips the TUI and prints log lines to stdout — useful
under tmux or as a service. A systemd **user** unit template lives in
`contrib/wicket.service`:

```sh
mkdir -p ~/.config/systemd/user
cp contrib/wicket.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now wicket
journalctl --user -u wicket -f
```

Hosts come from the config file; forwards survive even a service stop via
ControlPersist.

## How it works

```
┌──────────┐   ssh -O check/forward/cancel   ┌─────────────┐
│  wicket  │ ◄────────────────────────────►  │ ssh (local) │
│ watcher  │   ssh host "ss -tlnHp …"        │  master -MNf│
└────┬─────┘                                 └──────┬──────┘
     │ Snapshot/Log                                 │ forwarded channels
     ▼                                              ▼
┌──────────┐                                 ┌─────────────┐
│  TUI     │                                 │   dev-teo   │
└──────────┘                                 └─────────────┘
```

1. Ensure a ControlMaster connection exists (`ssh -MNf`).
2. Poll remote listening sockets (`ss -tlnHp`) and listener processes.
3. Diff against the registry; `ssh -O forward` for new ports, `-O cancel`
   for gone ones. Local ports below 1024 need root: use `a` to rebind on an
   unprivileged port, or map them in config (`dev-teo.map = "8080=80"`).
   Failures keep the real `ssh` stderr, name the local port holder when known,
   and show an actionable fix in the inspector and port-details modal.
4. Repeat; survive death of terminals, TUI, and network.
5. `Enter` shows the listener’s user, pid, executable, cwd, start time,
   container/cgroup hint and full command line, plus each local client.

## Roadmap

- [x] Reverse direction (`-R`) with an explicit allowlist
- [x] Dynamic forwarding (`-D` SOCKS5) on demand and via config
- [x] Dashboard UI with host rail, table, inspector and process attribution
- [x] Modal dialogs, mouse targeting, usage-ranked action suggestions
- [x] Rich process details and icons on by default
- [x] Auto-update check and verified self-install
- [x] GitHub Pages website (`gh-pages/`, deployed via GitHub Actions)
