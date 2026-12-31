# wicket

Auto SSH port-forwarding TUI — the VS Code Remote "port auto-discovery"
feature, as a standalone tool you own.

Start an app on a remote host; within seconds it is reachable on
`localhost:<port>` on your machine. Stop the app; the forward is removed.

## Why not just use VS Code / the bash script?

Same mechanism, owned locally:

- **Transport stays OpenSSH.** wicket shells out to the `ssh` CLI, so
  `~/.ssh/config`, ControlMaster multiplexing, keys and agent behaviour are
  inherited unchanged. No libssh2, no reimplemented crypto, no surprises.
- **Self-healing.** The watcher owns the master connection: on network blips
  it restarts the master and re-forwards everything, like VS Code's reconnect.
- **Clean slate on start.** Startup closes any pre-existing master for the
  host (and its forwards) before re-forwarding, so unclean exits can't leave
  orphaned local listeners behind.
- **Visible state.** Which forwards are live, since when, master up/down,
  full log — instead of a silent loop you have to `tail`.

## Requirements

- OpenSSH client on your machine
- Remote host in `~/.ssh/config` with:
  ```
  ControlMaster auto
  ControlPath ~/.ssh/cm-%r@%h:%p
  ControlPersist 30m
  ```

Linux and macOS are supported: clipboard (`wl-copy`/`xclip`/`pbcopy`),
notifications (`notify-send`/`osascript`), and connection counts
(`ss`/`lsof`) each fall back per platform. The remote side needs `ss`
for listener discovery (any normal Linux host; macOS remotes would need
`ss` from macports/coreutils — a known gap).

## Build & run

Download a packaged binary from the
[releases page](http://forgejo.internal.binary-rise/teo.parashkevov/wicket/releases),
build from source, or install with cargo:

```
cargo install --path .                 # from a checkout
cargo install --git <this repo's url>  # straight from git
cargo build --release                  # or just build it
./target/release/wicket dev-teo            # watches the "dev-teo" ssh alias
./target/release/wicket prod-box           # or any other ssh config alias
./target/release/wicket dev prod --poll 3  # watch several hosts at once
./target/release/wicket --host dev-teo --poll 3
```

## Config

Defaults can live in `$XDG_CONFIG_HOME/wicket/config.toml` (fallback
`~/.config/wicket/config.toml`). CLI flags override config values.

```toml
host = "dev-teo"   # single host (ssh config alias)
hosts = ["dev-teo", "prod"]  # or several; overrides `host`
import = "dev-*"   # also watch every ~/.ssh/config alias matching the glob
poll = 5           # seconds between listener scans
dev-teo.poll = 2   # per-host poll override (alias must not contain dots)
dev-teo.bind = "0.0.0.0"        # local bind address for forwards
dev-teo.map = "8080=80"         # local=remote port pairs
dev-teo.remote = "9090=3000"    # reverse: expose remote 9090 → local 3000 (-R);
                                # also manageable live in the TUI (R adds, d drops)
dev-teo.dynamic = "1080"        # dynamic SOCKS5 proxy (-D) on local :1080;
                                # also addable live from the TUI (D adds, d drops)
icons = true       # Nerd Font icons for process names (default on; `false` = text)
log_level = "info" # debug | info | warn
include = [3000, 8080]  # if set, forward ONLY these ports
exclude = [5432]        # otherwise forward all except these (and sshd :22)
forward_always = [3000] # pinned: forward these ports even when no remote
                        # listener exists yet — you can open localhost:3000
                        # before the dev server starts
notify = true           # desktop notification on forward add/drop (default off)
auto_update = true      # check GitHub releases for a newer wicket (default on)
askpass_max = 3         # password/passphrase popup attempts per host before
                        # auto-cancelling (1-10, default 3)
```

Unknown keys or malformed lines are skipped with a stderr warning.

The config file is watched and hot-reloaded: `poll` (unless `--poll` was
given), `include`/`exclude`, `forward_always`, per-host `bind`/`map`
(applies to new forwards), per-host `remote` (delisted reverse forwards
are cancelled live), `notify`, `askpass_max`, `view` and `log_level` all
apply without a restart. Changing `host`/`hosts`/`import` still needs one.

## Keys

| key      | action                     |
|----------|----------------------------|
| `q`      | quit (forwards survive)    |
| `↑`/`↓`/`jk` | select forward         |
| `d`      | drop selected forward      |
| `A`      | add a local forward (`-L`) from a dialog on the selected host |
| `R`      | add a reverse forward (`remote=local`) from a dialog on the selected host |
| `D`      | add a dynamic SOCKS5 proxy (`-D`) from a dialog on the selected host |
| `I`      | toggle Nerd Font process icons |
| `i`      | toggle the inspector on narrow terminals |
| `Enter`  | open the full port-details modal for the selected forward |
| right-click | context menu on a forward or host (details, copy, add, drop, disconnect) |
| `Tab`    | cycle focus: hosts → forwards → log (host rail on wide screens) |
| `a`      | retry a port-conflicted forward on a free local port |
| `o`      | open selected forward in browser |
| `m`      | restart master + re-forward|
| `u`      | check for updates / install when offered |
| `p`      | pause / resume watching    |
| `?`      | actions sheet (every action, ordered by context + usage) |
| `Ctrl-K` | searchable command palette |
| mouse    | click rows, host rail, action panels, footer suggestions and modal buttons; wheel scrolls the panel under the cursor |

The footer shows host health and up to three clickable suggested actions.
Suggestions are ranked by the current focus and by how often you use each
action (counts are kept best-effort in `<state dir>/wicket/actions`). The
right-hand Actions panel lists the current context's actions and is
scrollable/clickable; `?` shows the full list.

## How it works

```
┌──────────┐   ssh -O check/forward/cancel   ┌─────────────┐
│  wicket  │ ◄────────────────────────────►  │ ssh (local) │
│ watcher  │   ssh host "ss -tlnH …"         │  master -MNf│
└────┬─────┘                                 └──────┬──────┘
     │ Snapshot/Log                                 │ forwarded channels
     ▼                                              ▼
┌──────────┐                                 ┌─────────────┐
│  TUI     │                                 │   dev-teo   │
└──────────┘                                 └─────────────┘
```

1. Ensure a ControlMaster connection exists (`ssh -MNf`).
2. Poll remote listening sockets (`ss -tlnH`).
3. Diff against registry; `ssh -O forward` for new ports, `-O cancel` for gone ones.
4. Repeat; survive death of terminals, TUI, and network.
5. Each row also shows the remote process listening on the port (via
   `ss -tlnHp`, when your SSH user can see it) and local clients currently
   using the tunnel. `Enter` opens a port-details modal with the listener's
   user, pid, ppid, executable, cwd, start time, container/cgroup hint and
   full command line, plus each local client's command. Processes owned by
   other users show name/pid only.

## Auto-update

When `auto_update` is on, wicket checks the latest release on
<https://github.com/theoparashkevov/wicket> at startup (and on `u`). If a
newer version exists, a modal offers **Update now**, **Later**, or **Skip
this version**. The archive is verified against its `.sha256` asset before
the current binary is replaced; on failure the old binary is restored. A
manual restart runs the new version. Headless mode only logs availability.

## Headless / systemd

`wicket --headless` skips the TUI and prints log lines to stdout — useful
under tmux or as a service. A systemd **user** unit template lives in
`contrib/wicket.service` (install to `~/.config/systemd/user/`, then
`systemctl --user enable --now wicket`). Hosts come from the config file;
logs via `journalctl --user -u wicket -f`. Forwards survive even a service
stop via ControlPersist.

## Roadmap

- [x] Reverse direction (`-R`) with an explicit allowlist — `dev-teo.remote = "9090=3000"`
- [x] Config file (~/.config/wicket.toml): per-host poll interval, skip/allow lists
- [x] Throughput counters per forward (like tunnel9) — `ss -tni` byte counters, rates + history sparklines in detailed view
- [x] Pinned forwards (`forward_always`) — keep local listeners up before the remote app starts
- [x] Dashboard UI with host rail, port table, inspector, and process attribution
- [x] Dynamic forwarding (`-D` SOCKS5) on demand and via config