# Spec: Folder badges for git and Claude Code folders in `ls`

- **Status:** implemented in `crates/sampa-native/src/folder_badges.rs` (links, lookup,
  cache), `main.rs` (`file_links`, `badge_shape`, the badge loop in `paint`) and
  `shell-integration/sampa.{zsh,bash}` (`__sampa_link_ls`).

## 1. Purpose

In a directory full of projects, `ls` prints every folder alike. A small dot after the name
shows which ones are git repositories and which are set up for Claude Code.

| Folder | Markers | Badge |
|---|---|---|
| plain | none | none |
| git | `.git` (a directory, or a worktree's or submodule's file) | small dim dot |
| git + Claude | `.git`, and `CLAUDE.md` or `.claude/` | larger dot in the theme's yellow |
| Claude only | `CLAUDE.md` or `.claude/` | ring in the theme's yellow |

The three differ in size and fill as well as colour. In the home directory itself `.claude/`
does not count: that is where Claude Code keeps the user's own settings.

## 2. How a name becomes a path

`ls --hyperlink=auto` wraps each name in an OSC 8 link to `file://<host>/<path>`. The VT engine
already keeps the link on each cell, so Sampa reads the exact path and never parses the
listing. Any program that prints `file:` links gets badges the same way.

The shell integration adds the flag to `ls` at the first prompt, after your rc has set its
aliases. It extends a plain `ls …` alias. It leaves `ls` alone when it is a function, runs
another program, contains a pipeline or redirection, or already has a `--hyperlink` option,
and when the installed `ls` lacks the option (BSD, busybox). With `=auto`, pipes and
redirections get no links.

## 3. Lookup

- **Off the UI thread.** Drawing only reads a cache. One worker thread checks the disk and
  asks for a redraw when a badge changed. On a hung network mount badges stop updating;
  the terminal does not.
- **Local links only.** A link naming another host (`ls` over SSH, in a container) is never
  looked up, since the same path here would be a different folder. A remote machine with the
  same host name as this one cannot be told apart.
- **Current state.** A badge describes the folder now, not when `ls` ran. Results are
  rechecked at most every 5 seconds, when the window redraws.
- **Read-only.** It only tests whether the markers exist; it reads no file and runs no `git`.

## 4. Drawing

The badge goes in the first blank cell after the name, past a closing quote and an `ls -F`
indicator. There is none where no blank follows: a name that fills the row, `ls -m`.

It is drawn over the grid, not written into it, so selection, copy, search and scrollback are
unchanged. All split panes get badges. They are hidden wherever something covers the grid.

`file:` links are no longer underlined, whether badges are on or off. Sampa has never opened
them (only `http`/`https`), and otherwise all `ls` output would be underlined.

## 5. Switches

- `folder_badges = false` in `config.toml`, at the top, before any `[section]`. Default
  `true`; applies live. It is a native-only key, like `opacity`.
- `SAMPA_FOLDER_BADGES=0`, set before the integration line: leaves `ls` alone.

## 6. tmux

tmux (3.4 or later) passes links on only when it knows the terminal supports them:

```
set -as terminal-features ',*:hyperlinks'
```
