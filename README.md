# sampa2_graphics_terminal

A graphical terminal for Linux with an in-app command palette, a live man-page panel,
and a safe "preview as you type" pane — the **native, Rust-only** build (DESIGN Path C).

This is a *renderer swap* of the origin project
[`sampa_graphics_terminal`](https://github.com/mpbarbosa/sampa_graphics_terminal)
(Tauri + xterm.js): it reuses that project's seven headless crates unchanged and
replaces the webview frontend with a native `winit` + `wgpu` + `cosmic-text` renderer
driving an `alacritty_terminal` VT engine.

## Features

Beyond being a fast, real terminal (truecolor, images, tabs, scrollback — nvim/tmux/btop
all run), Sampa adds keyboard-driven helpers. All are **read-only** and honour
**insert-never-run** — anything that produces a command composes it at the prompt for you to
run, never on its own.

- **Enhance views — `Ctrl+Shift+D`**, dispatched on the command you've typed
  ([overview](docs/spec-enhance-views.md)):
  - `cd` → a **directory tree picker** → composes `cd <path>`
  - `du` → a **disk-usage treemap** (squarify + zoom) → composes `cd <path>`, or
    **rings** (a sunburst showing every scanned depth at once — `t` toggles)
  - `free` → a **memory gauge** (RAM/swap segmented bars) — display-only
  - `df` → a **disk-free gauge** (one bar per filesystem, fullest-first) — display-only
  - `ping <host>` → a **latency chart** (per-packet RTT sparkline + loss ticks) — display-only
  - `uptime` → a **load gauge** (1/5/15-min load bars scaled to CPU cores) — display-only
  - `netstat` / `ss` → a **connections table** (open sockets, state-coloured, listening-first) — display-only
  - `git` → a **status preview** (working tree grouped staged/unstaged/untracked/conflicted, colour-coded) — display-only
  - *anything else* → the **`ps` output enhancement** (quiet columns / bars + sort / grouped
    inspector, by width). `Ctrl+Shift+I` decorates `ps` output **in place** in the scrollback.
- **AI (opt-in, one network surface):** `Ctrl+Shift+A` suggest a command · `Ctrl+Shift+X`
  explain the typed command · `Ctrl+Shift+G` screenshot the window and ask Claude to review it.
- **URL preview (opt-in, second network surface):** `Ctrl+Shift+L` unfurl an `http(s)` URL on the
  line into a title/description card — guarded fetch (http(s)-only, SSRF-vetted, size/timeout
  bounded); off by default (`[url_preview] enabled`).
- **Split panes:** `Ctrl+Shift+R` split into columns · `Ctrl+Shift+B` split into rows ·
  `Ctrl+Shift+O` cycle focus. Splits nest — subdivide a pane the other way for columns inside a
  row (or vice versa), to any depth — and dividers drag to re-proportion.
- **Option completion for every command:** with the [shell integration](#shell-integration-optional)
  on, `Tab` after `-` on a command your shell has no completion for offers the options its
  man page documents, with their descriptions ([spec](docs/spec-option-completion.md)).
- **Folder badges in `ls`:** with the shell integration on, a dot after each folder name marks
  git repositories (small, dim), git + Claude Code projects (larger, coloured) and Claude-only
  folders (a ring). `folder_badges = false` at the top of the config turns it off
  ([spec](docs/spec-folder-badges.md)).
- **Also:** command palette (`Ctrl+Shift+P`), live man-page panel (`Ctrl+Shift+M`, which
  shows a **`gh`, `cargo`, `npm`, `docker`, `kubectl`, `helm`, or `aws` command cheat-sheet** when
  the typed command is `gh`/`cargo`/`npm`/`docker`/`kubectl`/`helm`/`aws`),
  preview-as-you-type (`Ctrl+Shift+E`), search (`Ctrl+Shift+F`), tabs, and a help overlay
  (`Ctrl+Shift+?`) that lists every binding.

## Getting help

Run `sampa2 help` (or just `help` at the prompt, with the shell integration below enabled)
for a guide to using the terminal: every shortcut — read from your config, so rebinds
show — plus the enhance views, mouse actions, opt-in features and configuration. Inside
the window, `Ctrl+Shift+?` shows the shortcut overlay. In bash, `help <builtin>` still
shows bash's own help.

`sampa2 help credits` (or `help credits`) lists the third-party software Sampa is built
on — wgpu, winit, alacritty_terminal, cosmic-text and the rest — with each project's
licence and home page.

A new window opens with both commands, `sampa2 --help` and `sampa2 help`, listed above the
first prompt. A window started with `-e CMD`, a new tab and a split pane open without it.

## Status

**N0–N4 shipped & verified**, packaged (`.deb`/AppImage/`.rpm`), and released (see the
[GitHub releases](https://github.com/mpbarbosa/sampa2_graphics_terminal/releases)). The
native window is a real terminal — truecolor, cell backgrounds, cursors, keyboard/mouse,
selection + clipboard, 10k-line scrollback, inline images, tabs, and split panes — verified
against nvim/tmux/btop and the `esctest` conformance suite. The signature helpers above
(palette, man, preview, the enhance views, AI overlays) are all built. Remaining: the N5/N6
long tail (graphics/links/i18n/a11y edges, VT conformance, perf) — see
[docs/PLAN.md](docs/PLAN.md).

```bash
cargo run                       # native window running your $SHELL
cargo run -- --smoke            # headless cross-repo wiring + PTY round-trip check
cargo run -- --capture out.png  # offscreen render of a color demo (no display needed)
cargo run --release -- --bench  # VT ingest throughput benchmark (docs/perf.md)
cargo test                      # unit tests (VT seam, colors, keyboard, mouse, selection, scrollback)
cargo test -- --ignored         # app-matrix + ^C/resize smokes against real programs (PTY→VT)
```

## Install

Build a self-contained `.deb` and install it as a normal terminal (on `$PATH`, in the app
menu, registered as an `x-terminal-emulator` alternative):

```bash
./packaging/build-deb.sh
sudo apt install ./target/sampa2_*.deb
```

Or grab a single-file, no-install **AppImage**:

```bash
./packaging/build-appimage.sh
./target/sampa2-*-x86_64.AppImage
```

An `.rpm` (`./packaging/build-rpm.sh`) is available too. See
[packaging/README.md](packaging/README.md) for details (icons, man page, deps).

## Shell integration (optional)

For **exact** command boundaries and the working directory — so the command palette, man
panel, and preview know precisely what you've typed — enable the OSC 7 / OSC 133 shell hooks.
Add one line to your shell rc:

```bash
# ~/.zshrc
eval "$(sampa2 --shell-integration zsh)"
# ~/.bashrc
eval "$(sampa2 --shell-integration bash)"
```

Or source the packaged file (`.deb`/`.rpm` install it to `/usr/share/sampa/`), e.g.
`source /usr/share/sampa/sampa.zsh`. The hooks are gated to Sampa (`TERM_PROGRAM`), so the
same rc line is a no-op in any other terminal. Everything still works without them — Sampa
falls back to reading the command off the grid.

The integration also adds **option completion for commands that have no completion of their
own**: `Tab` on a word starting with `-` lists the options the command's man page documents,
with descriptions (`--width=` completes without a trailing space). Commands your shell already
completes keep their own completion; when nothing is found the shell completes files as usual.
Two switches, set in your rc before the integration line:

```bash
export SAMPA_COMPLETE_OPTIONS=0   # turn option completion off
export SAMPA_COMPLETE_HELP=1      # no man page? also read `<command> --help` (runs the command)
```

See [docs/spec-option-completion.md](docs/spec-option-completion.md).

It also adds `--hyperlink=auto` to `ls`, on top of a plain `ls` alias of yours, which is how the
folder badges learn each name's path. `export SAMPA_FOLDER_BADGES=0` before the integration
line leaves `ls` alone. See [docs/spec-folder-badges.md](docs/spec-folder-badges.md).

## Docs

- [docs/spec-enhance-views.md](docs/spec-enhance-views.md) — the `Ctrl+Shift+D` command
  visualisers (`ps` / `cd` / `du` / `free` / `df` / `ping` / `uptime`), with links to each view's spec.
- [docs/PLAN.md](docs/PLAN.md) — the phased development plan (N0–N6, v1).
- [docs/perf.md](docs/perf.md) — the VT ingest throughput benchmark (`--bench`) + baseline.
- [docs/rust-only-feasibility.md](docs/rust-only-feasibility.md) — why Path C is a
  renderer swap, not a rewrite.
- [docs/adr/](docs/adr/) — decisions: [0002](docs/adr/0002-core-code-sharing.md)
  (core code sharing), [0003](docs/adr/0003-native-stack.md) (native stack).
