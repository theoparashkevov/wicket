# AGENTS.md

## What this is

`wicket` — an auto SSH port-forwarding TUI (VS Code Remote-style listener
autodiscovery). Single Rust binary, no workspace. The crate,
binary, and repo directory are all named `wicket`.

## Layout

- `src/main.rs` — CLI arg parsing and thread wiring only. No logic lives here.
- `src/ssh.rs` — the ONLY place that spawns `ssh` processes. Thin adapter
  over the OpenSSH CLI; transport must stay OpenSSH (ControlMaster etc.).
  Spawns every ssh with `SSH_ASKPASS=<wicket itself>` +
  `SSH_ASKPASS_REQUIRE=force` when the askpass socket env is set.
- `src/process.rs` — process attribution and icons: parses the combined
  remote scan (`ss -tlnHp` + per-pid `/proc` records) and local
  `ss -tnpH`/`lsof` + `/proc`/`ps` details into `ProcInfo`/`ProcDetails`
  (user, ppid, exe, cwd, argv, start, cgroup), and maps common runtimes to
  Nerd Font glyphs (on by default; `icons = false` opts out).
- `src/clipboard.rs` — the clipboard helper (`copy_to_clipboard`); spawns
  `wl-copy`/`xclip`/`pbcopy`. Nothing to do with SSH — it lives apart from
  `ssh.rs` for that reason.
- `src/askpass.rs` — the SSH_ASKPASS bridge (pure socket/IPC, no processes):
  `wicket --askpass` re-exec helper, per-user Unix socket, and the acceptor
  thread that turns prompts into `Event::AskPass` for the TUI popup. ssh
  execs `SSH_ASKPASS <prompt>` with NO flag, so SSH_ASKPASS must point at a
  wrapper script (`install_helper`, written next to the socket) that
  re-execs wicket with the hidden `--askpass` flag — pointing it at the
  binary directly would start a full TUI with the prompt as its host.
- `src/explorer.rs` — local/remote port explorer data: `PortEntry`,
  `scan_local` (`ss -tlnHp`/`lsof`), `scan_remote(ListenerScan)`, and
  `search_terms`. Local scanning runs on a thread spawned by `main` and emits
  `Event::Ports("local", …)` every ~5s; each watcher emits
  `Event::Ports(host, …)` after its remote listener scan.
- `src/update.rs` — self-update: pure-Rust HTTP (`ureq` + rustls) checks
  GitHub releases, verifies the `.sha256` asset with `sha2`, extracts with
  system `tar`, and replaces the executable with rollback. Thread spawning
  stays in `main`: `tui::run` receives an `spawn_update` closure used for
  the startup/manual check and installs; status travels as
  `Event::Update`. Setting: `auto_update` (default on, settings row).
- `src/sshconfig.rs` — hand-rolled parser for `~/.ssh/config` (pure file
  reading, no processes): host aliases, HostName/User/Port, and the
  ControlMaster/ControlPath/ControlPersist settings wicket validates.
  Used by the watcher (startup warnings) and the TUI (host browser).
- `src/watcher.rs` — the state machine that owns the master connection and
  the forward registry. Manual `-L` forwards (`Command::AddLocal`) live in
  `Loop::user_local` with `Forward.manual`, are re-added across master
  restarts and are never culled by listener discovery. Runs on its own
  thread; talks to the TUI only via `Event`/`Command` channels
  (`watcher::Event`, `watcher::Command`). Owns `-L` forwards and the `-R`
  forwards from the config `remote` allowlist (plus ones added live from the
  TUI); external `-R` forwards seen on the master are reported read-only.
  `watcher::Forward.owned` separates the two.
- `src/tui/` — ratatui/crossterm frontend. Renders `Event` state, sends
  `Command`s. Must not call `ssh` directly. Split into submodules:
  `mod.rs` (terminal lifecycle + main UI loop only), `actions.rs`
  (action registry, context/usage ranking, persisted usage counts),
  `app.rs` (App state, sort/filter, host-rail filter, modal state, layout
  math, watcher-`Event` handling), `input.rs` (keyboard/mouse → state +
  `Command`s), `render.rs` (all drawing). The UI is a single dashboard:
  host rail (wide terminals) | port table | inspector + actions panel, with
  the log below. The center table has three PORTS-view modes selected via
  `Focus`: `Forwards` (managed forwards), `Local`, and `Remote` port
  explorers; `/` filters and `S` cycles `ExplorerSort` in explorer modes. Render records clickable `Region`s each frame; mouse
  handling resolves regions and returns `MouseOutcome`s (an action or a
  key) so clicks go through the same guarded paths as keys.
- `gh-pages/` — Astro website source for `https://wicket.parashkevov.me`
  (root serving, `public/CNAME`). Built and deployed only by GitHub Actions
  in `.github/workflows/gh-pages.yml`. `prebuild` copies
  `contrib/install.sh` to `public/install.sh`; `.astro/`, `node_modules/`
  and `dist/` are ignored; commit `package-lock.json`.
- `docs/` — static assets referenced by `README.md` only; not a Pages source.

Dependency direction: `main → {tui, watcher} → watcher → ssh`. The TUI and
watchers communicate over mpsc: one shared `Event` channel (every event is
tagged with its host) and one `Command` channel per host (main wires one
watcher thread per host; the TUI routes commands by host).

## Conventions

- Rust 2021 edition. Rust dependencies: `ratatui 0.29`, `crossterm 0.28`,
  `libc 0.2`, `ureq` (rustls), `serde_json`, `sha2`. Website build uses
  Node ≥ 22.23.4 locally and Node 24 in CI.
- `cargo build --release` is the build; `cargo test` runs the std-only unit
  tests. Quality gate (also the CI workflow): `cargo fmt --check`,
  `cargo test --release`, `cargo clippy --all-targets -- -D warnings` —
  all three must pass before merging.
- Architecture rule: swapping the transport = rewrite `ssh.rs` only.
  Adding a feature = extend `watcher::Command`/`Event`, not new channels.
- No async runtime; threads + `mpsc` + `recv_timeout` polling loop.
- `watcher::run` takes a `watcher::Settings` (poll, opts, filters, notify,
  cli_poll) instead of loose parameters; per-loop mutable state lives in
  the private `Loop` struct.

## Branch flow

- `main` is the release branch. `development` is the integration branch.
- Every feature branches off `development` as
  `feature/<short-kebab-name>`; when done it is merged back into
  `development`. Releases merge `development` into `main`.
- Never commit features directly on `main` or `development`.

## Sync policy: Forgejo first

- Forgejo is the source of truth for history, releases, and CI. GitHub is a
  mirror/deploy target for the public website and release assets only.
- Direct GitHub interventions are allowed only when:
  - the action cannot be done in Forgejo (public GitHub Pages, GitHub
    releases for the public installer and auto-update), or
  - it is a sync action that mirrors Forgejo content to GitHub and can be
    verified (`git rev-parse` / `git ls-remote` / `gh api` commit and
    release parity).
- Order of operations: branch from `development`, merge back, push Forgejo
  first; then mirror to GitHub (via `https://github.com/theoparashkevov/wicket.git`
  or the existing mirror). Always confirm GitHub `main` equals Forgejo
  `main` before and after a sync deploy.
- Never leave content existing only on GitHub. Anything mirrored must come
  from Forgejo history or be merged back immediately.
- GitHub releases are secondary and critical-only (public installer and
  auto-update). When published, they must mirror the Forgejo release with
  the same tag, title, notes, and assets (`*.tar.gz` + `.tar.gz.sha256`) —
  never a divergent release.

## CI/CD separation (Forgejo vs GitHub Pages)

- Internal CI and releases run on Forgejo Actions from `.forgejo/workflows/`
  (`ci.yml`: Rust fmt/test/clippy; `release.yml`: tag releases) and via
  `scripts/release.sh`. `.forgejo` CI ignores `gh-pages/**` and `docs/**` so
  website edits never run Rust CI. `docs/assets/` holds README images only.
- The public website is an Astro static project in `/gh-pages/` (`site` =
  `https://wicket.parashkevov.me`, no `base` (root serving, `public/CNAME`); local link helper
  uses `import.meta.env.BASE_URL`). It builds and deploys only via GitHub
  Actions in `.github/workflows/gh-pages.yml` (`.github/` is ignored by
  Forgejo), uploading `gh-pages/dist` via `upload-pages-artifact` and
  `deploy-pages`. Pages source on GitHub must be set to **GitHub Actions**;
  custom domain is set via `gh-pages/public/CNAME` (`wicket.parashkevov.me`); there is no `gh-pages` branch. Commit `package-lock.json`, never
  `node_modules` or `dist`.

## Releases

- `scripts/release.sh <version>` (e.g. `0.2.0`) is the release flow:
  ff-merges `origin/development` into `main`, bumps `Cargo.toml`, builds,
  tests, tags `v<version>`, packages `wicket-v<version>-linux-x86_64.tar.gz`
  (binary + `contrib/install.sh` + `README.md`), generates the
  `.tar.gz.sha256` asset, and publishes a Forgejo release with both attached
  via `tea`.
- The version-bump commit on `main` is the ONLY commit allowed directly on
  `main` (a tag needs something to point at).
- `.forgejo/workflows/release.yml` optionally rebuilds/attaches on tag push;
  it needs an Actions runner + `GITEA_TOKEN` secret and is not the primary
  path. `wicket --version` prints `CARGO_PKG_VERSION`.
- Pages-only deploys may merge `development` into `main` without a version
  tag when the user explicitly asks for a website deploy; binary releases
  still go through `scripts/release.sh`.

## TUI keybinds

- `q` quit · `↑↓`/`jk` select · `Enter` open the port-details modal for the
  selected forward · `A`/`D`/`R` open the add-forward dialog (local `-L`,
  dynamic `-D` SOCKS5, reverse `-R`) · `d` drop the selected forward
  (manual/dynamic/reverse included) · `Tab`/`Shift-Tab` cycle focus:
  hosts → forwards → log · `/` filter · `S` sort · `a` retry a
  conflicted/privileged local port on a free unprivileged port (>=1024) ·
  `m` restart selected host's
  master · `p` pause selected host · `x` disconnect the targeted host
  (host browser selection → host rail → selected forward → filter → only host)
  · `c`/`y` copy ssh command (or log line
  when the log is focused) · `u` check for updates · `i` toggle inspector
  on narrow terminals · `I` toggle Nerd Font process icons (default on) ·
  right-click opens a context menu on a forward or host.
- The dashboard is a single layout: host rail (≥110 cols) | aligned port
  table | inspector + actions panel, with the resizable log below. The
  footer is a status line with up to three clickable suggested actions
  (context + usage ranked; counts persist in `<state dir>/wicket/actions`).
  `?` opens the full action sheet; `Ctrl-K` or `:` opens the searchable
  palette. Remaining prompts (add-forward, filter, drop/disconnect confirm,
  update) are centered modals.
- With the log focused: `j`/`k` move a log cursor (`g`/`G` jump to
  oldest/re-follow tail), `Enter` opens the full line in a wrapped overlay,
  `c`/`y` copy the line, `/`/`f` filter log messages.
- `+`/`-` raise/lower log verbosity (debug / info / warn)
- `PgUp`/`PgDown` scroll the log, `g`/`G` jump to oldest/newest; log
  auto-follows new lines when scrolled to the bottom
- `[`/`]` or dragging the border with the mouse resize the log panel;
  `Esc` resets the panel size and cancels prompts
- `F2`/`Ctrl-s` opens the settings panel: process icons, log level,
  auto-update, view titles, notifications (broadcast `Command::SetNotify` to
  all watchers), pause/resume all hosts
- `s` toggles the `~/.ssh/config` host browser; `Enter` on a host connects
  (spawns a watcher via the closure `main` passes to `tui::run` — thread
  spawning stays in `main`) or, when already watched, disconnects after a
  prompt (`y` also drops the host's forwards, `n` keeps them via
  ControlPersist; the watcher exits on `Command::Stop`). With no host given
  anywhere (args/config), the TUI starts in the browser instead of exiting.
  Connecting from the browser waits for `Event::Master(host, Up)` (so password
  prompts can be answered) and only then closes the browser and jumps to the
  PORTS view filtered to the new host; a failed/down master stays in the
  browser, and cancelling the askpass prompt clears the pending redirect. `view_titles` (default on) shows a padded header with
  clickable `PORTS`/`HOSTS` view tabs (active tab/`▾`/`v` opens the view
  dropdown; inactive tab switches directly) plus the focused pane
  (`hosts · forwards · log`) and the host's `x disconnect` hint. Views come
  from `app::VIEWS` / `App::view` so adding a third view is one enum entry.

## Operational notes

- The config file is watched (mtime) and hot-reloaded per watcher: poll
  (CLI `--poll` still wins), include/exclude, forward_always, per-host
  bind/map (new forwards only), the `remote` allowlist (delisted pairs
  are cancelled by the desired-set sweep in the tick loop), notify,
  askpass_max, icons (default on; `icons = false` opts out), auto_update,
  view_titles and log level (the TUI-facing ones travel in
  `Event::Config(ConfigUpdate)`), plus `host.dynamic` (like `remote`).
  host/hosts/import need a restart. `view` is accepted but ignored.
- `auto_update` checks GitHub releases at startup and on `u`; the modal
  offers Update now / Later / Skip this version. The archive is verified
  against its `.sha256` asset before the current binary is replaced; on
  failure the old binary is restored. Headless mode only logs availability.
- Forward failures are classified (`BindFailure`: port in use, permission
  denied, remote refusal, other) from ssh stderr; generic "Port forwarding
  failed" responses are re-checked against the local listener table so an
  occupied local port is not mistaken for remote refusal. In-use/permission failures
  are permanent (no 30s auto-retry) and show the full stderr plus the local
  port owner / remote listener in the inspector and port-details modal;
  `a` rebinds on an unprivileged local port, config `map` is the permanent
  mapping. The add-forward modal explains `-L`/`-R`/`-D` with a live example
  flow on the right (stacked fallback on narrow terminals).
- `contrib/install.sh` is the public installer:
  `curl -fsSL https://wicket.parashkevov.me/install.sh | sh` downloads the
  latest GitHub release, verifies its checksum, and installs to
  `~/.local/bin` by default. `gh-pages/public/install.sh` is generated from
  it at build time.
- Remote host must be in `~/.ssh/config` with ControlMaster/ControlPath/
  ControlPersist (see README).
- The host has no built-in default: pass it as an argument, `--host`, or
  `host` in the config file (see README); with none of those, the TUI opens
  the host browser on startup (headless mode still requires a host).
- Forwards survive quitting the TUI via ControlPersist.
- Every log line is mirrored to the session log file:
  `<log_dir>/wicket-YYYYMMDDHHMMSS.log` (log dir: `$XDG_STATE_HOME/wicket`,
  fallback `~/.local/state/wicket`), in both TUI and headless mode. The
  timestamp is local time, matching the line prefixes. A session
  = local calendar day: restarts resume today's file, a new day starts a
  new file.
  Best-effort: an unwritable location is silently skipped. Files are never
  rotated or cleaned up.
- Password / key-passphrase prompts are answered in a TUI popup (SSH_ASKPASS
  bridge, requires OpenSSH ≥ 8.4 for `SSH_ASKPASS_REQUIRE=force`). Headless
  mode has no popup: prompts fail fast instead of hanging. The askpass bridge
  answers at most one prompt per host at a time (ssh retries collapse into a
  single popup) and cancels excess prompts rather than stacking them. Prompts
  are capped per host at `askpass_max` attempts (config, default 3, clamped
  1–10; counted with a 2-minute quiet-spell reset) — the popup shows
  "attempt N/max" and further prompts are auto-cancelled with a warn log.
- Master connections use `StrictHostKeyChecking=accept-new`: unseen host
  keys are auto-saved; changed keys fail with a logged error. ssh must never
  prompt on /dev/tty — the TUI owns it, and an invisible prompt would eat
  keystrokes and garble the screen.
- A host with no ControlPath in the effective ssh config is refused at
  startup: the watcher logs one clear warning, marks the host Down, and
  exits — without multiplexing every `ssh -O` fails and the loop would
  restart forever.
