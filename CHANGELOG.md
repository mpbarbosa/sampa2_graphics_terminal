# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/), and this project adheres to
[Semantic Versioning](https://semver.org/). Entries are derived from
[Conventional Commits](https://www.conventionalcommits.org/).

## [0.25.0] - 2026-12-28

**`ls` now shows which folders are git repositories and Claude Code projects.** Inside Sampa,
a dot after a folder's name marks what it holds, so projects stand out in a crowded directory.

### Features

- **Folder badges in `ls`.** A small dim dot marks a git repository, a larger one in the theme's
  yellow marks git + Claude Code, and a ring marks Claude Code alone. They need the shell
  integration, which now adds `--hyperlink=auto` to a plain `ls` or your own `ls` alias. Badges
  are drawn over the text, so copying `ls` output is unchanged.
- **Two switches.** `folder_badges = false` at the top of the config turns badges off without a
  restart; `SAMPA_FOLDER_BADGES=0`, set before the integration line, leaves `ls` alone. Inside
  tmux, links need `set -as terminal-features ',*:hyperlinks'`.
- **`file:` links are no longer underlined.** Sampa never opened them, only `http` and `https`.

### Testing

- New tests cover link parsing, marker detection, badge placement and the config key, and run
  the `ls` alias change in real zsh and bash.

## [0.24.0] - 2026-12-24

**A new window shows which Sampa you're running.** The version now sits below the two help
lines at the top of each new window.

### Features

- **The version in the startup hint.** Below `sampa2 --help` and `sampa2 help`, a new window
  running your shell prints `sampa2 <version>`, worded as `sampa2 --version` prints it. New
  tabs, split panes and windows started with `-e CMD` still open without the hint.

### Testing

- The hint's test now checks the version row, and that the first prompt starts at column 0
  below the blank line that follows it.

## [0.23.0] - 2026-12-13

**`sampa2 help credits` names the software Sampa is built on.** A new help topic lists the
open-source projects behind the terminal, each with its licence and home page.

### Features

- **A credits page.** `sampa2 help credits` (or `help credits` at the prompt, with the shell
  integration on) lists the third-party projects Sampa uses, grouped by role: graphics and
  text (wgpu, winit, glyphon, cosmic-text…), terminal emulation (alacritty_terminal, vte,
  portable-pty), desktop integration (arboard, AccessKit, ureq) and the Rust foundations,
  plus the ideas and services it draws on and the command-line tools its views read. The
  guide's MORE section lists the new topic.
- **Unknown help topics are reported.** `sampa2 help <topic>` with an unknown topic now exits
  with status 2 and names the valid topics, where it used to show the guide.

### Testing

- A test fails when a crate in `[dependencies]` has no credit, so a new dependency can't go
  uncredited. Mutation-tested: with the `ureq` entry removed, the test goes red.

## [0.22.0] - 2026-12-12

**A new window points you at the help.** Sampa now opens with `sampa2 --help` and
`sampa2 help` listed above the first prompt, so the command-line options and the
how-to-use guide are one command away from the start.

### Features

- **A startup hint above the first prompt.** A new window running your shell opens with two
  lines: `sampa2 --help` for the command-line options and `sampa2 help` for the guide to
  shortcuts, views and settings. They scroll away like any other output. New tabs, split
  panes and windows started with `-e CMD` open without them.

### Testing

- The hint is checked to fill the top two rows and leave the cursor at column 0 below a
  blank line, where the shell's first prompt prints. Mutation-tested: with `\n` in place of
  `\r\n`, the test goes red.

## [0.21.0] - 2026-12-12

**`Tab` after `-` lists a command's options, for commands your shell can't complete.** With
the shell integration on, `Tab` on a word starting with `-`, for a command zsh or bash has no
completion for, offers the options that command's man page documents. Commands that already
have a completion keep it.

**`help` says how to use the terminal.** `sampa2 help`, or `help` at the prompt with the shell
integration on, prints a guide to every shortcut, view and setting, read from your own
keybindings. It first shipped in 0.20.2.

### Features

- **Option completion for commands with no completion of their own.** zsh shows each
  option's description beside it; bash lists the names. `--width=COLS` completes as
  `--width=` with no trailing space, `--color[=WHEN]` as `--color`, and `--[no-]color` as
  both. When nothing is found the shell completes files as before. It slots in as zsh's
  `-default-` completer and bash's default completion. With bash-completion, the loader
  still runs first, and a command it finds nothing for gets the options ahead of its
  generic file completion. Either way it registers at the first prompt, so it doesn't
  matter where `compinit` or bash-completion sits in your rc file. The idea comes from
  [zsh-help-complete](https://github.com/tanaydin/zsh-help-complete).

  Only `man` runs by default. `SAMPA_COMPLETE_HELP=1` also reads `<command> --help` when
  there's no man page. That runs the command, so it is opt-in: never for a path or a
  destructive command (`rm`, `dd`, `mkfs*`, `kill`, `reboot`, …), with stdin closed and a
  3-second limit. `SAMPA_COMPLETE_OPTIONS=0` turns the feature off.
- **`sampa2 help`**, and a `help` function in the bash/zsh shell integration, print a guide
  built from the live keybindings: every shortcut, the `Ctrl+Shift+D` view each command
  opens, the man-panel cheat-sheets, mouse actions, how to switch on AI and URL preview,
  shell integration, and where the config lives and how to rebind. A rebind shows up in the
  guide as it does in the `Ctrl+Shift+?` overlay. In bash, `help cd` still shows bash's own
  help; zsh has no `help` builtin, so `help <topic>` opens the man page.
- **`SAMPA2_BIN`.** Each shell Sampa starts gets the path of the running binary, so `help`
  and option completion find the right `sampa2` even when it isn't on `$PATH`. Run as an
  AppImage, it is the AppImage itself rather than its temporary inner binary.

### Testing

- Option completion: 16 new tests. The parser is checked against layouts taken from real
  grep, uutils `ls`, find, jq and zstd man pages and from GNU, argparse and clap `--help`
  output. Five guards are mutation-tested (each deleted, its named test goes red): the
  `--help` denylist, skipping wrapped paragraph text, the prose filter, the man-page column
  split and the timeout kill.
- `help`: the guide is checked to list every shortcut, enhance view and bindable action, to
  follow a rebind, to show `(unbound)` for an empty binding, and to stay within 80 columns.

## [0.20.2] - 2026-12-12

**A `help` command, and the enhance views work inside tmux.** `help` at the prompt prints a
guide to everything sampa does that you can't see by typing. The `Ctrl+Shift+D` views, the
man panel and the preview panel now read the right prompt and directory inside a tmux pane.

The `help` command is a feature in a patch release. It merged to `main` minutes before this
release was cut, and the version was chosen before it landed.

### Features

- **`help` prints a how-to-use guide.** sampa's helpers are keyboard-driven and never see
  what you type, so `help` comes in two parts. `sampa2 help` prints a plain-text guide (80
  columns at most) covering:
  - every shortcut;
  - the `Ctrl+Shift+D` view for each command;
  - the man-panel cheat-sheets and mouse actions;
  - opt-in AI and URL-preview setup, and shell integration;
  - where the config lives and how to rebind.

  Shortcuts come from the live keybindings, like the `Ctrl+Shift+?` overlay, so a rebind
  shows up here too. The bash/zsh shell integration then defines a `help` function that
  runs it. With arguments it stays bash's builtin (`help cd`); zsh has no builtin, so it
  falls back to `man`. Each shell sampa spawns gets `SAMPA2_BIN`, so `help` reaches the
  right binary even when `sampa2` isn't on `$PATH`. The README gains a "Getting help"
  section, and the man page a COMMANDS entry.

  An installed binary older than this release doesn't know `help` and opens a window
  instead, so update the binary and the shell-integration script together.

### Fixed

- **The enhance views work inside tmux.** Typing `du` in a tmux pane and pressing
  `Ctrl+Shift+D` used to open the `ps` view with *"Not available while a full-screen app
  is running"*. tmux always runs on the alternate screen, and sampa read that as "no prompt
  to read", so every view chosen from the typed command fell through. That covered `cd`,
  `du`, `free`, `df`, `ping`, `uptime`, `netstat`/`ss` and `git`, as well as the man panel
  and the preview panel. When a tmux client is in the foreground, sampa now asks its server
  (`list-clients`, read-only, 400 ms backstop) where the current pane starts. It then reads
  the command from that pane only, so a split-pane neighbour never leaks into it. A pane
  running vim or in copy mode still has no prompt, as before.
- **…and scan the pane's directory, not tmux's.** The directory came from the tmux
  *client*, which is wherever tmux was started. `du` and the `cd` picker would have walked
  `/tmp` while you sat in your repo. They now use the pane's `#{pane_current_path}`. A new
  sampa split opened over tmux starts there too.

  The `ps` decorator is still unavailable under tmux, since it needs scrollback that tmux
  keeps to itself. Other multiplexers (screen, zellij) are not detected.

### Testing

- Six unit tests cover reading from the pane's left edge (column 0 would pick up the left
  pane's prompt), refusing busy panes and the bare alternate screen, the `list-clients`
  parse, the `/proc/<pid>/stat` foreground-group field, and resolving the socket the way
  tmux does (`-S` over `-L`, clustered flags, `$TMUX_TMPDIR`).
- Two tests check that the `help` guide lists every shortcut, view and bindable action and
  stays within 80 columns, and that it follows rebinds and shows `(unbound)` for an empty
  binding.

## [0.20.1] - 2026-11-14

### Fixed

- **The `ps` `DESCRIPTION` column no longer wraps onto the next line.** 0.20.0 split the
  spare width between `COMMAND` and `DESC` and *then* drew a space between them, so the
  widest row came to one column more than the panel holds. The panel does not clip that
  column — it lays its body out as text and wraps on word boundaries — so the overrun
  threw each description's whole last word down to column 0 of the next line (`systemd
  system` on one line, `a…` on the next). It read as a collapsed layout rather than an
  off-by-one, and cost about a third of the visible rows. The split now pays for the
  separator before taking its third.

  Three derived widths shift by one column as a result: `DESC` reaches its 40-column cap,
  and clears its 14-column floor, one column later than before.

### Testing

- `a_full_width_ps_row_fits_the_panel_exactly` sweeps every width from 100 to 200 columns
  and asserts that the widest row the renderer can produce — header included — still fits.
  Deleting the fix turns it red with *"at 101 cols a full-width row came to 102 — it would
  wrap"*, and takes the budget assertion in `desc_split`'s own test with it.

## [0.20.0] - 2026-11-14

**The `ps` table says what each process is.** A `DESCRIPTION` column carries a one-line
summary per row — the gap between a screen full of paths and knowing which of them matter.
`/usr/lib/syst` on its own tells you nothing; beside "A userspace out-of-memory (OOM)
killer" it tells you everything you opened the table for.

The summaries come from `whatis`, the system's own man-db database, and from nowhere else.
One batched call per panel open: read-only, no shell, a timeout, and a cap on how many
names are asked about. On an 832-process `ps aux` that is 134 distinct names answered in
17 ms, of which 80 have a manual page. The rest — browser processes, Electron helpers,
vendor daemons — stay **blank**, which is the honest answer. There is no curated list of
hand-written descriptions to go stale, or to be wrong on a machine that is not this one.

**The name is read from `/proc/<pid>/comm`, not from the command text**, and that is what
makes the column work rather than a nicety on top of it. `ps aux` truncates `COMMAND` to
the terminal width, so `/usr/lib/systemd/systemd` arrives as `/usr/lib/syst` and its
basename is `syst` — a lookup for nothing. Read from the kernel instead, three rows whose
visible command is the same cut string resolve to `systemd-oomd`, `systemd-udevd` and
`systemd-logind`, with three different descriptions. A process that has since exited falls
back to whatever the text can give.

**A process name is not trusted input.** A process chooses its own `argv[0]`, and these
names become arguments to another program: only `[A-Za-z0-9._+-]` survives, and a leading
`-` is stripped, because a login shell prints as `-zsh` and `whatis` reads that as an
option — which fails the entire batch, so a `--` terminator alone is not enough. A pid must
be digits for the same reason: `/proc/<pid>/comm` is built by interpolation, and `..` in
that slot leaves `/proc` altogether.

**Width.** Below 100 columns the column is dropped and the table looks exactly as it did,
the same step-down rule the bars and the inspector follow. Above it the description takes a
third of the spare width, capped, and is dropped again if what remains is too narrow to say
anything in; `COMMAND` keeps the rest and is padded to the widest one actually drawn, so
the descriptions sit beside the commands rather than across a gap. The two-pane inspector
takes over at 120 columns and draws its own rows, so this column lives between the two
thresholds — or at any width with `ps = bars` under `[enhance]`.

### Features

- Show a one-line description of each process in the `ps` table, from the system's own
  `whatis` database

### Documentation

- Correct `spec-ps-output-enhancement.md` §5 and §6, which promised `Y` copies the "full
  command line" and that the detail pane shows "the untruncated command line". Both are
  bounded by `ps`'s own width truncation, and the enrich query never asked for `args`

## [0.19.0] - 2026-11-14

**The `ps` table is navigable at every width, not only the widest one.** The two-pane
inspector has had a moving selection from the start, but it needs a terminal of at least
120 columns. Below that the panel had a scroll position and nothing else — so the narrow
terminal, which is where `ps aux` is hardest to read, was the one where nothing could be
done with a row. Copying a pid or composing a `kill` meant widening the window until the
inspector appeared.

The flat table now carries a selection of its own. `↑↓` and `j` move it, `PgUp`/`PgDn` move
a page, `Home`/`End` jump to either end, `y`/`Y` copy the pid or the full command line, and
`k` composes `kill <pid>` at the prompt without running it. Those four are the same keys
the inspector binds, so a window resize that steps the level up or down never changes what
a key does. There is deliberately no `k` for "up": a key that kills should not be one a vim
reflex reaches for while scrolling.

**The selection is a caret in the first column, not a highlighted row.** The quiet level's
promise is that its output is plain text — it copies, pipes and renders on a serial console
unchanged — and a background would not survive a copy while `❯ ` does. The folded-kernel
summary keeps the same indent so the columns stay aligned, and is reachable as the table's
last stop; it selects no process, so `y` and `k` do nothing there.

**The window scrolls by the least it can** rather than recentring as the inspector does.
Recentring suits a short grouped list beside a detail pane; this table runs to hundreds of
rows and is read by scanning, where a view that jumps half a screen per arrow key loses the
reader's place. Nothing wraps at either end, either — `k` acts on whatever is selected, so
a key meaning "one further down" must never move the selection the length of the table.

**A re-sort carries the selection with its process.** The selection is a position in the
displayed order, and `c`/`m`/`p` reorder the table without re-running `ps`, so holding the
position would leave it resting on a different process — and `k` would then compose a
`kill` for one the user never chose. This is the defect 0.17.1 fixed for the disk-usage
rings, in a place where it costs more, and it has the same remedy: read what is selected
before the order changes, and find it again afterwards.

### Features

- Move, copy and signal from the flat `ps` table with the keyboard, at every width

### Documentation

- Correct `spec-ps-output-enhancement.md` §6, whose key table listed `j k` as "move
  selection" when `k` is the signal key and nothing moves the selection up but `↑`
- Qualify §4's "no interaction" as a property of the enhanced *output* — which is plain
  text at every level — rather than of the panel drawn over it, which is navigable

## [0.18.0] - 2026-11-14

**The disk-usage treemap is navigable without a mouse.** 0.17.0 gave the rings arrow keys;
the treemap — the view `du` opens in by default — still needed a pointer. The same four
keys now move a marker across it, `Space` zooms into the marked cell, and `Enter` composes
a `cd` for it, falling back to the directory in view when nothing is marked. The marked
cell is drawn lifted toward the foreground with a bright surround, and the breadcrumb strip
reads out its full path and size, so the readout and `Enter` can never disagree.

**The keys mean the four screen directions here, not what they mean in the rings.** A
sunburst has two axes to spend them on — around a ring, and across to the ring inside or
outside it — whereas a treemap shows a single level tiling a rectangle. The two layouts
therefore keep separate step types (`DuDir` beside `DuStep`) rather than sharing one, since
one set of variant names would otherwise be a lie about what the keys do. The strip names
whichever set is live.

A squarified treemap is a *tiling, not a grid*: rows run full-width or full-height, but the
cells within a row have unequal extent, so "the cell to the right" is not a column index.
A step prefers a cell that overlaps the current one across the direction of travel, then
the nearest along it — which is what keeps a sideways step inside its row when a cell in
the row above happens to have a nearer centre. At the edge of the map the marker stays put;
a rectangle has no seam to wrap around, and `Backspace` is what clears a treemap marker.

The marker is re-pointed by identity after every relayout, as 0.17.1 made the rings' do and
for the same reason: the cells are rebuilt four times a second while a scan runs. Within
one level a name is unique, so the name is the identity — paired with whether the cell is
the `(files here)` remainder, which carries the view's own path and which a real directory
could even share a name with.

### Features

- Walk the disk-usage treemap with the arrow keys, zoom with `Space`, and `cd` to the
  marked cell with `Enter`

### Documentation

- Correct `spec-du-treemap.md` §4, which claimed every box carries a hover tooltip: the
  native build labels boxes in place and has no hover state over them at all

## [0.17.1] - 2026-11-14

**The marker in the disk-usage rings no longer drifts while a scan is running.** The
keyboard marker and the hover readout are held as indices into the laid-out sectors, and
since 0.16.0 that list is rebuilt four times a second as `du` streams in. A directory
finishing its walk overtakes its siblings, every later sector shifts along, and the index
that named one directory comes to name another — in range, and quietly wrong. Left alone
for nine seconds mid-scan, a marker on `.config · 16.5G` read `Documents · 35.6G`. It was
not only cosmetic: `Enter` composes a `cd` for the marked sector, so the drift could put a
directory at the prompt that was never marked.

The marker is now re-pointed by identity after every relayout — by path, plus whether it is
the `(files here)` remainder, which carries its parent's path and is otherwise
indistinguishable from it. A sector that is genuinely gone, because a zoom moved the view,
still drops the marker.

### Bug Fixes

- Stop the rings marker drifting onto a different directory while a scan is still running

### Documentation

- Correct `spec-du-rings.md` §5, which claimed a relayout could not leave the marker stale
  — true of the stepper, which is stateless, and wrong about the index held between presses

## [0.17.0] - 2026-11-14

**The disk-usage rings are navigable without a mouse.** Most sectors in a sunburst are far
too narrow to carry a label, so the hover readout in the breadcrumb strip *is* the
labelling — and until now summoning it needed a pointer. Arrow keys move a marker: `←`/`→`
along the current ring, `↑`/`↓` across rings, inward toward the hub or outward into the
sector sitting below this one. `Space` zooms to the marker, and `Enter` composes a `cd` for
it — still inserted, never run — falling back to the directory in view when nothing is
marked, so neither key changes meaning when the marker is absent. The pointer and the
arrows share one marker rather than keeping a hover and a focus apart, so the strip never
has two things to read out.

Stepping is computed from the layout alone: a ring is the set of sectors sharing a radius,
and because one ring's sectors tile their parent's sweep exactly, the sector below any
other is the one in the next ring out whose sweep contains its mid-angle. Nothing is stored
between steps, which is what keeps the marker honest while the rings are still filling in
from a running scan. Along a ring the marker wraps rather than stopping — a ring is a
circle, and an end-stop at 12 o'clock would strand the sectors either side of the seam.

Rings only: the treemap shows one level at a time and is navigated by clicking into it.

### Features

- Walk the `du` rings with the arrow keys — along and across rings, `Space` to zoom,
  `Enter` to `cd` to the marked sector

### Documentation

- Rewrite `spec-du-rings.md` §5 with the key table, the shared marker and the three
  deliberate end-stop asymmetries; §8 now records both of its follow-ups as implemented

## [0.16.0] - 2026-11-13

**The disk-usage views fill in while `du` is still walking.** Until now the overlay was
blank for the whole scan and then appeared at once, which is why the scan budget had been
raised twice — from 6 s to 90 s — on the belief that `du` prints nothing until it has
finished. It doesn't: it prints each directory as it completes it, and measured on a 142 GB
`$HOME` the rows arrive steadily — 10 924 of them over 91 s, 11 % of those inside the first
9 s. That output was arriving all along and being discarded until the last row landed. It
is now streamed into the view and redrawn four times a second, so **a usable treemap of a
142 GB home is on screen at about 3 seconds** with the strip counting `scanning… N dirs`
while it fills. Sizes shown mid-scan are lower bounds that only rise, never figures that
jump about.

The same measurement retired the budget as a concept: the home directory that 90 s was
sized against had already grown to 91.1 s, one day later. **The timeout is now a 600 s
backstop** against a `du` wedged on a dead mount rather than the gate on the view, and if
it ever fires it keeps whatever arrived and says the picture is partial, instead of
discarding a nearly complete scan. Closing the overlay or re-scanning now **kills the
child**, so a cancelled scan stops walking a large tree unseen.

### Features

- Stream the `du` scan into the view as it arrives, with a dirs-scanned counter in the
  breadcrumb, lower-bound sizes while it runs, and cancellation that actually kills `du`

### Documentation

- Correct `spec-du-treemap.md` and `spec-du-rings.md`, which both stated that `du` prints
  nothing until the walk ends; record the progressive scan that `spec-du-rings.md` §8 had
  listed as a follow-up

## [0.15.2] - 2026-11-13

**Two dead ends in the `du` views, both of which told you nothing where they should have
said something.** In the rings, a sector's label was gated on the chord across it, and that
chord shrinks back to **zero** as a sector approaches a full turn — so the sectors with the
most room were the ones refused a label. Any directory holding one dominant child drew that
child blank while labelling its own smaller children: zoomed into `~/Documents`, the ring
carrying the entire 34.2 G view was the only unlabelled thing on screen. The sweep is now
clamped to half a turn before the chord is taken, so the width rises and then holds at the
band's diameter and no sector is labelled less generously than a narrower one beside it.
The chord remains an estimate rather than a bound — through a sector facing east a
horizontal label runs radially, where the room is the band thickness — and the code now
says so instead of implying otherwise.

Separately, the **preview panel's `✗` now points somewhere**. `du` and its neighbours are
deliberately off `sampa-preview`'s read-only allowlist *because* an enhance view supersedes
them, but the refusal never said that; it now names the chord that opens the matching view,
read from the live binding, so a `[keybindings]` rebind shows the right key and an unbound
action names none.

### Bug Fixes

- Label the sector that sweeps the whole dial — a full-turn ring reported zero room and was
  skipped by the label gate
- Point a preview refusal at the command's enhance view, using the live binding rather than
  a hardcoded chord

### Documentation

- Record the clamp in the rings spec, which had stated the chord rule that was wrong
- Add the `git status` preview to the enhance-views table

## [0.15.1] - 2026-11-13

**The `du` views are usable on a real home directory again.** The disk-usage scan had a
**6-second budget**, but `du` prints nothing until it has walked the whole subtree — so the
timeout was never a safety margin around a fast operation, it was the ceiling on what the
view could show at all, and any sizeable `$HOME` hit it and displayed only `du timed out
after 6s`. Measured here, a 132 GB home takes **67 s**, so the budget is now **90 s**. The
overlay already says `scanning <path> …` while it waits and `Esc` closes it, which is what
makes the longer wait tolerable; a progressive scan that fills the view as it goes remains
the real fix, and is recorded as a follow-up in the rings spec. The duration is now a single
named constant with the message formatted from it, rather than the number being written out
in three places. `df`'s own 6-second timeout is unchanged — a stale mount is a different
failure, and waiting longer there helps nobody.

### Bug Fixes

- Raise the `du` scan budget from 6s to 90s — a real `$HOME` never finished inside the old one

## [0.15.0] - 2026-11-13

**`du` now draws rings.** The disk-usage view gained a second layout — a **sunburst** over
the same scan, where a sector's angle is its share of its parent and each ring is one level
deeper — so the whole hierarchy is on screen at once instead of one level per zoom. **`t`
toggles** it against the existing squarified treemap; the scan, breadcrumb, zoom stack and
insert-never-run `cd` are all shared, and nothing extra is scanned to draw it. Since most
sectors are far too narrow to label, **hovering one puts its full path and size in the
breadcrumb strip**, and **clicking an outer ring descends every level between it and the
current view in one step** — so a deep chain of single large directories
(`.cache/ollama/models/blobs`) is one click away rather than four zooms. The sectors are
drawn by a new annulus-sector shader: the quad pass can only place axis-aligned rectangles,
so each one is submitted as its bounding quad and carved out per fragment, with its edges
eroded by a fixed number of pixels rather than a fixed angle so the seams stay even on
every ring.

### Features

- `du` disk-usage rings — a sunburst showing every scanned depth at once, `t` toggles

## [0.14.0] - 2026-10-17

**CJK, emoji and symbols finally render properly.** The native build gained real **font
fallback** — a glyph the primary font lacks is now drawn from a system face instead of a
tofu box — and **wide characters no longer leave a stray spacer cell**, so a CJK or emoji
run sits on the grid at its true two-cell width. The second theme is **clipboard
reliability**: **Ctrl+Shift+V works under Wayland** at last (`arboard` was being built with
the X11 backend alone), and a paste that finds nothing to paste — no clipboard backend, a
backend error, or simply an empty clipboard — now says which it was in a **transient
toast** instead of doing nothing at all. Also here: the **command palette can run a command
immediately** rather than only inserting it at the prompt.

### Features

- Font fallback for CJK / emoji / symbols — N5
- Wide-char (CJK/emoji) rendering — drop the spacer cell — N6
- Transient toast for a failed or empty paste (§13 paste safety)
- Command-palette run-immediately affordance — N4

### Bug Fixes

- Ctrl+Shift+V paste under Wayland — build `arboard` with `wayland-data-control`

### Testing

- Fix the weechat app-matrix case; full-matrix smoke pass recorded — N6

## [0.13.0] - 2026-09-30

Two themes headline this release. **Nested split layouts** — the panes are now a recursive
split tree, so splitting the focused pane the *other* way subdivides just that pane (columns
inside a row, rows inside a column, to any depth), each nested divider draggable to
re-proportion its own split. And the **kitty keyboard protocol is now complete**: on top of the
disambiguate level from 0.12.0, this adds **event types** (key release + repeat events),
**report-all-keys-as-escapes**, and **associated text** — all four enhancement flags, verified
byte-for-byte against the reference terminal. Rounding out the interaction polish: **drag a
split divider** to resize panes, **drag tabs** to reorder them, and a **✕ close button** on the
help overlay.

### Features

- Nested split layouts — a recursive split tree, splits nest to any depth — N3
- Kitty keyboard event types — report key release and repeat events — N1
- Kitty keyboard report-all-keys-as-escapes — N1
- Kitty keyboard associated text — the typed text on report-all escapes — N1
- Drag a split divider to resize the panes it separates — N3
- Drag tabs along the tab bar to reorder them — N2
- ✕ close button in the help overlay — N3

## [0.12.0] - 2026-09-29

Two headline features land. **Horizontal splits** — `Ctrl+Shift+B` stacks panes as rows,
alongside `Ctrl+Shift+R` for columns — and the **kitty keyboard protocol** (disambiguate
level), so modern TUIs like neovim get unambiguous key reporting (`Ctrl+I` ≠ Tab, `Ctrl+M` ≠
Enter, `Esc` is explicit). Also new: **opt-in shell integration** (`eval "$(sampa2
--shell-integration zsh)"`) that gives the man/preview/palette **exact** OSC-133 command
boundaries; **X11/Wayland PRIMARY selection** (select-to-copy, middle-click paste);
**block/rectangular selection** (Alt-drag); **command-palette frecency ordering**; **styled
underlines** (SGR `4:2`–`4:5` double/curly/dotted/dashed + underline colour); **Kitty graphics
z-index (`z=`) and relative placement (`P=`)**; **in-panel search** in the man/cheat-sheet
panel; mouse-wheel **preview scrolling**; a tab-bar **"+" new-tab button**; **multi-line paste
confirmation** for non-bracketed apps; keybinding-config **diagnostics**; and a non-gating
**VT-ingest perf trend in CI**.

### Features

- Horizontal splits — stack panes as rows (`Ctrl+Shift+B`) — N3
- Kitty keyboard protocol — disambiguate level — N1
- Opt-in zsh/bash shell integration (OSC 7 + OSC 133) — N4
- X11/Wayland PRIMARY selection — select-to-copy, middle-click paste — N1
- Block (rectangular) selection via Alt-drag — N1
- Command-palette frecency ordering — N3
- Styled underlines (SGR 4:2/4:3/4:4/4:5) + underline colour (SGR 58) — N5
- Kitty graphics z-index (`z=`) — stacking order + under-text placement — N5
- Kitty graphics relative placement (`P=`, `H`/`V`) — pin an image to another — N5
- In-panel search for the man / cheat-sheet panel — N4
- Scroll the command-preview panel with the mouse wheel — N4
- "+" new-tab button in the tab bar — N2
- Multi-line paste confirm for non-bracketed apps (§13 paste safety) — N1
- Diagnostics for bad `[keybindings]` config entries — N4
- Dynamic cursor shape via DECSCUSR (`CSI Ps SP q`) — N1
- Focus reporting (XTFOCUS / DECSET 1004) — N1
- Application keypad mode (DECKPAM) — N1
- Accent-underline the Ctrl-hovered hyperlink — N5
- Native URL link-preview overlay (`Ctrl+Shift+U`); git-status preview mirrored to native
- `aws` / `helm` / `kubectl` / `docker` / `npm` / `cargo` command cheat-sheets in the native build
- Wire the VT-ingest bench as a non-gating trend in CI — N6

### Bug Fixes

- Default the URL-preview keybinding to `Ctrl+Shift+L` (not `U`)

### Testing

- CJK/emoji width + Unicode snapshot render checks — N6
- Expand the real-app matrix (nvim/tmux/less + mc/emacs/weechat) — N6

### Miscellaneous Tasks

- Pin the last core path deps to git — reproducible build + CI

## [0.11.0] - 2026-08-23

A native **`netstat`/`ss` connections table** joins the enhance-view set (`Ctrl+Shift+D`):
open sockets as a **state-coloured, listening-first** table with process names and a
sockets / listening / established summary. The **`gh` cheat-sheet drills in by sub-command**
now — `gh repo` shows `gh repo`'s commands (a leaf like `gh repo view` shows its raw help) —
and **Kitty graphics honour `c=`/`r=` cell-box scaling**, so a placement sizes to the
requested columns/rows.

### Features

- netstat / ss connections table (`Ctrl+Shift+D`)
- gh cheat-sheet sub-command drill-in (`gh repo` → `gh repo`'s commands)
- Kitty graphics cell-box scaling (`c=` / `r=`) — N5 placement geometry

## [0.10.0] - 2026-08-23

A native **`gh` command cheat-sheet** — type `gh` and press `Ctrl+Shift+M` and the man panel
shows `gh`'s subcommands grouped and aligned (it has no useful `man gh`) instead of a man
page. Plus the **Kitty graphics image lifecycle** rounds out (N5): deletion (`a=d` — clear
all or by id) and the transmit-then-place workflow (`a=t` stores an image, `a=p` places it by
id), on top of the existing transmit-and-display.

### Features

- Native gh command cheat-sheet in the man panel
- Kitty graphics deletion (a=d) — clear all / by id
- Kitty graphics transmit + place by id (a=t / a=p)

## [0.9.0] - 2026-08-20

The `uptime` load gauge lands natively, **completing the seven-view enhance set** (`ps` / `cd`
/ `du` / `free` / `df` / `ping` / `uptime`) — type `uptime` and press the enhance chord for
1/5/15-minute load bars scaled to your CPU cores and banded by how close each is to capacity.
Also adds a headless **VT-ingest throughput benchmark** (`sampa2 --bench [MiB]`) that measures
the parse+grid ceiling (the `cat 50MB` path minus GPU present), establishing the N6 perf
baseline.

### Features

- Native uptime load gauge — completing the enhance-view set
- VT ingest throughput benchmark (--bench) — N6 perf baseline
- Mirror load gauge spec + wire sampa-uptimedec into the native build

## [0.8.0] - 2026-08-15

Escape-hardening for the two paths where the terminal reaches outside the sandbox — the
system clipboard and the web browser — each now gated by an in-window consent modal. An
OSC-52 clipboard write prompts before it lands (allow once / allow this session / deny), and
Ctrl+clicking a hyperlink shows the real target before it opens (the visible OSC-8 text can
differ from the URI), with a pointing-hand cursor on Ctrl+hover. Packaging also stops
shipping stale binaries — `build-deb.sh` always rebuilds and verifies the version.

### Features

- Interactive OSC-52 clipboard consent modal (N5 escape hardening)
- Hyperlink open-confirm modal + Ctrl+hover hand cursor (N5)

### Bug Fixes

- **packaging:** always rebuild + verify the binary version in build-deb.sh

## [0.7.0] - 2026-08-15

The `df` disk-free gauge and `ping` latency chart land natively — completing the six
enhance-shortcut views (`ps` / `cd` / `du` / `free` / `df` / `ping`). Type `df` for
proportional per-filesystem bars (fullest-first, banded by use%), or `ping <host>` for a
per-packet latency sparkline (with loss ticks and a min/avg/max/mdev summary), and press the
enhance chord. Both are display-only.

### Features

- Native df disk-free gauge + ping latency chart
- Mirror df gauge spec + wire sampa-dfdec into the native build
- Mirror ping chart spec + wire sampa-pingdec into the native build

### Documentation

- Consolidate the enhance-views feature set

## [0.6.0] - 2026-08-15

AI window analysis — press Ctrl+Shift+G to screenshot the terminal window and have Claude
review what's on screen.

### Features

- **native:** AI window analysis — screenshot → Claude review (Ctrl+Shift+G)

## [0.5.0] - 2026-08-15

The `free` memory gauge lands natively — completing the four enhance-shortcut views (`ps` /
`cd` / `du` / `free`). Type `free` and press the enhance chord for proportional RAM/swap
segmented bars.

### Features

- Native free memory gauge
- Mirror free gauge spec + wire sampa-freemem into the native build

## [0.4.0] - 2026-08-15

Vertical split panes land in the native build — `Ctrl+Shift+R` splits a shell to the right,
`Ctrl+Shift+O` cycles focus — built on a viewport refactor that keeps single-pane rendering
pixel-identical.

### Features

- Native vertical split panes (N2)

### Refactor

- **splits:** Render the grid through a horizontal viewport

## [0.3.0] - 2026-08-15

The `du` disk-usage treemap lands natively — a squarified layout with click-zoom,
breadcrumb navigation, and `cd`-on-select — completing the three enhance-shortcut
decorators (`cd` picker / `ps` enhancement / `du` treemap).

### Features

- Native du disk-usage treemap
- Mirror du treemap spec + wire the sampa-dumap core into the native build

### Miscellaneous Tasks

- Pin sampa-preview at the du-drop rev (ADR 0002)

## [0.2.0] - 2026-08-14

First tagged release. Consolidates all work since the `0.1.0` development baseline —
the native (Path C) terminal grew from the N0 echo spike into a config-driven,
packaged emulator with the signature overlays (palette, man, preview, ps enhancement,
cd tree picker, AI suggest/explain).

### Features

- native AI command explainer (Ctrl+Shift+X)
- native cd directory tree picker
- native ps in-place render — decorate ps output where it sits
- native ps inspector — incremental / filter
- native ps enhancement 1c — grouped inspector
- native ps enhancement 1b — signal bars + live sort
- native ps enhancement 1a — decorate the last ps output
- **preview:** OSC 133 command-start for exact grid reading
- **n3:** xdg-terminal-exec integration (freedesktop default terminal)
- **n3:** .rpm packaging (Fedora / RHEL / openSUSE)
- **n3:** AppImage packaging (single-file, no install)
- **n3:** wire the sampa-cli launcher flags into the native build
- **n3:** .deb packaging + fix stale help-overlay doc status
- wire ps-decorate core into the native build + mirror its spec
- **preview:** read the command off the grid, not keystrokes
- **ai:** render the suggester as a centered floating card
- **ai:** Phase 3 — consume context redaction from sampa-ai
- **ai:** Phase 2 overlay chrome — highlighted command + copy
- **ai:** wire opt-in Claude command suggester (Phase 0-1)
- dock right-click actions (New Window, Edit Config)
- app icon + desktop entry + WM_CLASS
- **N2:** background transparency (opacity)
- **N5:** IME preedit caret sub-range
- **N2:** ligatures toggle (font.ligatures → shaping)
- **N2:** visual bell (BEL border flash)
- **N6:** DECRQM modifiable modes via shadow state (esctest 307→318)
- **N6:** selective erase → ED/EL translation (esctest 295→307)
- **N5:** kitty graphics protocol (APC)
- **N5:** IME / compose input (preedit + commit)
- **N5:** accessibility tree via AccessKit
- **N2:** config-driven keybindings (completes help-spec §6)
- **N5:** sixel graphics (DCS)
- **N2:** keyboard-shortcut help overlay + zoom (Ctrl+Shift+?)
- **N4:** safe command preview panel (Ctrl+Shift+E)
- **N4:** man panel (Ctrl+Shift+M)
- **N4:** palette matcher to spec (tiers + highlighting)
- **N4:** command palette (Ctrl+Shift+P)
- **N2:** search overlay (Ctrl+Shift+F)
- **N2:** visual tab bar (click-to-switch)
- **N2:** tabs (multi-session)
- **N2:** cursor shape (block/bar/underline) + blink from config
- **N2:** live config reload
- **N2:** wire sampa-config — theme, font, scrollback
- word/line selection (double/triple-click)
- **conformance:** DECDSR device-status reports + DECSET ?1048
- **conformance:** DECRQM permanently-reset mode replies
- **conformance:** XTWINOPS size/state reports + pixel/DECSLPP resize
- **conformance:** DECRQSS status-string replies
- plain-URL detection for Ctrl-click (no OSC-8 needed)
- inline images (iTerm2 OSC 1337) — decode + GPU composite
- OSC 8 hyperlinks — render + Ctrl-click to open
- honor CSI 8;h;w t (XTWINOPS resize)
- **conformance:** resolve OSC 4/10/11 color queries against the live table
- native Rust terminal — N0 through N5 slices

### Bug Fixes

- **cd:** clear the whole input line before composing cd <path>
- **deb:** pin libc6 to the built glibc; N3 clean-VM exit test done
- **render:** draw control chars (tab) as blank, not a tofu box
- **N5:** image scroll-out lifecycle (ride with content)

### Documentation

- mirror the cd tree picker spec from the reference build
- mirror the explain-direction section (§7) from the reference build
- spec the native ps enhancement 1a slice
- **ai:** add AI-overlay manual sign-off checklist
- mirror AI-integration feasibility/as-built doc from reference build
- add keyboard-shortcut help-overlay spec
- add command-palette search spec (target for the native N4 palette)
- add Rust-only feasibility assessment (moved from sampa_graphics_terminal)

### Build System

- **ai:** re-pin sampa-ai to origin/main after #26 merged
- **ai:** pin sampa-ai to a git rev for CI reproducibility

### Miscellaneous Tasks

- wire the cd tree picker core (sampa-fsnav) into the native build
- bump sampa-ai pin to include the command explainer
- bump ps-decorate pin to 1b/1c (bars + inspector) + refresh spec status
- line-tables-only debuginfo for the dev profile
- rename binary to sampa2 + own config path

