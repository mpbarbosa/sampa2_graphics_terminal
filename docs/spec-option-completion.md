# Spec — Option completion for commands with no completion of their own

- **Status:** implemented — `crates/sampa-native/src/complete_options.rs`
  (`sampa2 --complete-options <command>`) plus the fallback completers in
  `shell-integration/sampa.zsh` and `shell-integration/sampa.bash`.
- **Inspired by:** [zsh-help-complete](https://github.com/tanaydin/zsh-help-complete)
  (MIT). Sampa takes its idea and its safety defaults, not its code: this is a smaller,
  man-page-first take that serves bash as well as zsh.

## 1. Purpose

Shells complete options well for the commands someone wrote a completion for, and not at
all for the rest. Nearly every command documents its options anyway, in its man page. Read
that page and every command gets option completion.

## 2. Behaviour

- **When.** `Tab` on a word that starts with `-`, for a command the shell has **no
  completion of its own** for. In zsh that is the `-default-` completer; in bash it is the
  default completion (`complete -D`). In bash with bash-completion, it is also a command that
  bash-completion's loader found nothing for and handed to its generic `_minimal` fallback.
- **What.** The options the man page documents, each with the first sentence of its
  description (zsh shows the descriptions; bash lists names only). An option written
  `--width=COLS` completes as `--width=` with no trailing space; `--color[=WHEN]` completes
  as a plain `--color`; `--[no-]color` gives both `--color` and `--no-color`.
- **Otherwise.** No options (no man page, or a word that does not start with `-`): the
  shell completes exactly as it would have, usually file names.
- **Never.** A command that has a completion of its own keeps it. An existing `-default-`
  completer (zsh) is not replaced unless it is zsh's stock `_default`; an existing bash
  default (`complete -D`, e.g. bash-completion's loader) is kept and runs first.
- **Caching.** Each command's options are read once per shell session.
- **Registration.** At the first prompt, so it sees what `~/.zshrc` / `~/.bashrc` set up
  after sourcing the integration (zsh's `compinit`, bash-completion).

## 3. Sources and safety

1. **The man page** (`man -P cat <command>`), always. Reading it runs nothing but `man`.
2. **`<command> --help`**, only with `SAMPA_COMPLETE_HELP=1` and only when the man page
   gave nothing. A program that ignores `--help` may just do its job, so this is opt-in,
   and even then: never for a path or a name with shell metacharacters (the same
   `valid_command` rule the man panel uses), never for a destructive command
   (`rm`, `dd`, `shred`, `mkfs*`, `kill`, `reboot`, … — zsh-help-complete's denylist), stdin
   closed, pagers forced to `cat`, killed after 3 s.

`SAMPA_COMPLETE_OPTIONS=0` turns the whole feature off.

## 4. Parsing

`parse_options` reads man-page and `--help` layouts alike:

- An **entry** is a line whose first non-blank character is `-` (after an optional
  bullet: `•   --ultra: …`). A line that continues a paragraph of body text — the line
  above it is text at the same indent — is not one.
- The **tag** ends at the first run of two spaces, at `: ` (jq, zstd), or — for a man
  page's short tag (`--help Print help.`) — at the page's description column, found as the
  most common indent of the line under a tag. Comma- and ` / `-separated alternatives each
  give a name.
- A tag that reads like prose (`-1 means unlimited.`) or names a placeholder (`-NUM`) is
  skipped.
- The **description** is the rest of the line plus the more-indented lines below it (or
  the paragraph after one blank line, jq's layout), cut to its first sentence and 100
  characters.
- Unicode hyphens and minus signs that groff prints in some locales are read as `-`, and
  nroff overstrike and ANSI colour are stripped first.

## 5. Plumbing

The terminal exports `SAMPA2_BIN` (its own path; the AppImage when run as one) to its
shell, and the scripts run `${SAMPA2_BIN:-sampa2} --complete-options <command>`, which prints
`NAME<TAB>DESCRIPTION` lines (a `NAME` ending in `=` takes its value after the `=`).
