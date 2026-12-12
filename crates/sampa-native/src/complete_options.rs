//! Option completion for commands that have no completion of their own
//! (`sampa2 --complete-options <command>`).
//!
//! The shell integration (`shell-integration/sampa.{zsh,bash}`) installs a fallback
//! completer that only runs for a command its shell has no completion for, and only when
//! the word being completed starts with `-`. It asks this subcommand for the command's
//! options and offers them, with their descriptions. The idea follows
//! [zsh-help-complete](https://github.com/tanaydin/zsh-help-complete) (MIT): read the
//! documentation the command already ships rather than hand-writing a completion for it.
//!
//! **Where the options come from.** The man page, by default: reading it runs nothing but
//! `man`. Running the command itself (`<command> --help`) is opt-in, because a program that
//! does not understand `--help` may simply do its job instead — set
//! `SAMPA_COMPLETE_HELP=1` to allow it. Even then it is only tried when the man page gave
//! nothing, never for a destructive command on [`DENY`], never for a path, with stdin
//! closed, and killed after [`RUN_TIMEOUT`].
//!
//! **Output.** One option per line, `NAME<TAB>DESCRIPTION`. A `NAME` ending in `=` takes
//! its value after the `=` (`--width=`), so the shells add no space after it.
//!
//! Parsing is pure and unit-tested ([`parse_options`]); only [`options_for`] runs anything.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long `man` or `<command> --help` may take before it is killed.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(3);

/// The opt-in for running `<command> --help` when the man page has no options.
pub const HELP_ENV: &str = "SAMPA_COMPLETE_HELP";

/// Commands that are never run to read their help, whatever [`HELP_ENV`] says: a version
/// that ignored `--help` would destroy data or stop the machine. (zsh-help-complete's list.)
pub const DENY: &[&str] = &[
    "rm", "rmdir", "dd", "mkfs", "shred", "shutdown", "reboot", "poweroff", "halt", "init",
    "telinit", "kill", "killall", "pkill", "wipefs", "fdisk", "sfdisk", "parted", "mkswap",
    "swapoff", "swapon",
];

/// Longest description kept, in characters; shells cut it to the window anyway.
const MAX_DESC: usize = 100;

/// Most bytes read from either output stream of a helper process.
const MAX_OUTPUT: u64 = 2 << 20;

/// One completable option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opt {
    /// The option as typed: `-l`, `--long`, `-name`.
    pub name: String,
    /// Takes a required value after `=` (`--width=COLS`): completed as `--width=` with no
    /// trailing space.
    pub eq_value: bool,
    /// The first sentence of its description, or empty.
    pub desc: String,
}

impl Opt {
    /// The `NAME<TAB>DESCRIPTION` line the shell integration reads.
    pub fn line(&self) -> String {
        let eq = if self.eq_value { "=" } else { "" };
        format!("{}{eq}\t{}", self.name, self.desc)
    }
}

/// `sampa2 --complete-options <command>`: print the command's options, one per line.
/// Prints nothing (and still exits 0) when there are none, so the shell falls back to its
/// ordinary completion.
pub fn run(args: &[String]) -> i32 {
    let Some(cmd) = args.first() else {
        eprintln!("usage: sampa2 --complete-options <command>");
        return 2;
    };
    let allow_help = std::env::var(HELP_ENV).is_ok_and(|v| v == "1");
    for opt in options_for(cmd, allow_help) {
        println!("{}", opt.line());
    }
    0
}

/// The options of `cmd`, read from its man page, else (when `allow_help` and
/// [`help_runnable`]) from `cmd --help`. Empty for a name that is not a plain command.
pub fn options_for(cmd: &str, allow_help: bool) -> Vec<Opt> {
    if !sampa_man::valid_command(cmd) {
        return Vec::new();
    }
    let mut man = Command::new("man");
    man.args(["-P", "cat", cmd]).env("MANWIDTH", "160");
    let opts = run_with_timeout(man).map(|t| parse_options(&t)).unwrap_or_default();
    if !opts.is_empty() || !allow_help || !help_runnable(cmd) {
        return opts;
    }
    let mut help = Command::new(cmd);
    help.arg("--help")
        .env("PAGER", "cat")
        .env("MANPAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("NO_COLOR", "1");
    run_with_timeout(help).map(|t| parse_options(&t)).unwrap_or_default()
}

/// Whether `cmd --help` may be run at all: a plain command name (no path, no shell
/// metacharacters) that is not on [`DENY`] (nor a `mkfs.*` variant).
pub fn help_runnable(cmd: &str) -> bool {
    sampa_man::valid_command(cmd) && !DENY.contains(&cmd) && !cmd.starts_with("mkfs.")
}

/// Run `cmd` with stdin closed, returning its stdout and stderr together, or `None` when
/// it could not start or outlived [`RUN_TIMEOUT`] (it is killed then).
fn run_with_timeout(mut cmd: Command) -> Option<String> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let (tx, rx) = mpsc::channel();
    let readers: [Box<dyn Read + Send>; 2] = [
        Box::new(child.stdout.take()?),
        Box::new(child.stderr.take()?),
    ];
    for (i, stream) in readers.into_iter().enumerate() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stream.take(MAX_OUTPUT).read_to_end(&mut buf);
            let _ = tx.send((i, buf));
        });
    }
    drop(tx);
    let deadline = Instant::now() + RUN_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    // The child has exited; a grandchild it left behind could still hold the pipes open,
    // so the reads get only what time is left rather than blocking for good.
    let mut out = [Vec::new(), Vec::new()];
    for _ in 0..2 {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left.max(Duration::from_millis(50))) {
            Ok((i, buf)) => out[i] = buf,
            Err(_) => break,
        }
    }
    let [stdout, stderr] = out;
    let mut text = String::from_utf8_lossy(&stdout).into_owned();
    text.push('\n');
    text.push_str(&String::from_utf8_lossy(&stderr));
    Some(text)
}

/// Extract the options a man page or `--help` text documents, in order of appearance,
/// each name once.
///
/// An option entry is a line whose first non-blank character is `-`. Its *option part*
/// (`-e PATTERNS, --regexp=PATTERNS`) ends at the first run of two spaces or, in a man page,
/// at the page's description column (`--help Print help.` puts the description one space
/// after a short tag); what follows, plus the more-indented lines after it, is the
/// description (when the line has none, the paragraph after one blank line is). Skipped:
/// an option part that reads like prose (`-1 means unlimited.`), and a line that merely
/// continues a paragraph of body text (the line above it is text at the same indent).
pub fn parse_options(text: &str) -> Vec<Opt> {
    let clean = sampa_man::sanitize(text);
    let lines: Vec<Vec<char>> = clean.lines().map(normalize_line).collect();
    let desc_col = description_column(&lines);
    let is_entry = |l: &[char]| {
        let ind = indent(l);
        l.get(ind) == Some(&'-') && desc_col.is_none_or(|d| ind < d)
    };

    let mut opts: Vec<Opt> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if !is_entry(line) {
            continue;
        }
        let ind = indent(line);
        let prev = i.checked_sub(1).map(|p| &lines[p]);
        if prev.is_some_and(|p| !blank(p) && indent(p) == ind && !is_entry(p)) {
            continue; // wrapped body text that happens to start with an option name
        }
        // `--ultra: unlocks …` (zstd): the tag ends at a colon — if what precedes it parses.
        let (part, rest) = match colon_split(line, ind) {
            Some((tag, desc)) if parse_option_part(&tag).is_some() => (tag, desc),
            _ => split_entry(line, ind, desc_col),
        };
        let Some(names) = parse_option_part(&part) else {
            continue;
        };
        let mut desc = rest;
        let mut below = &lines[i + 1..];
        // `--args:` ⏎ (blank) ⏎ `      Remaining arguments are …` (jq's layout).
        if desc.trim().is_empty()
            && below.len() > 1
            && blank(&below[0])
            && indent(&below[1]) > ind
            && !blank(&below[1])
            && !is_entry(&below[1])
        {
            below = &below[1..];
        }
        for next in below {
            if blank(next) || indent(next) <= ind || is_entry(next) {
                break;
            }
            desc.push(' ');
            desc.extend(next.iter());
        }
        let desc = clean_desc(&desc);
        for (name, eq_value) in names {
            if !opts.iter().any(|o| o.name == name) {
                opts.push(Opt { name, eq_value, desc: desc.clone() });
            }
        }
    }
    opts
}

/// Expand tabs (8-column stops), fold the Unicode dashes groff prints for `-` in some
/// locales (‐ ‑ ‒ – −) back to ASCII, so columns and option names read true, and blank out
/// drop a bullet that leads an option (`•   --ultra: …`), so the option starts the line
/// at the bullet's column, left of its wrapped description.
fn normalize_line(line: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(line.len());
    let lead = line.trim_start();
    let line = match lead.strip_prefix(['•', '·', '*']) {
        Some(after) if after.starts_with(' ') && after.trim_start().starts_with('-') => {
            format!("{}{}", &line[..line.len() - lead.len()], after.trim_start())
        }
        _ => line.to_string(),
    };
    for c in line.chars() {
        match c {
            '\t' => {
                let pad = 8 - out.len() % 8;
                out.extend(std::iter::repeat_n(' ', pad));
            }
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2212}' => out.push('-'),
            '\u{a0}' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn indent(l: &[char]) -> usize {
    l.iter().take_while(|c| **c == ' ').count()
}

fn blank(l: &[char]) -> bool {
    l.iter().all(|c| c.is_whitespace())
}

/// The column a man page starts descriptions at, found as the most common indent of the
/// line under an option entry that has its description below it (`-a, --all` ⏎
/// `              do not ignore …` → 14). `None` when no entry is laid out that way.
fn description_column(lines: &[Vec<char>]) -> Option<usize> {
    let mut counts: std::collections::BTreeMap<usize, usize> = Default::default();
    for pair in lines.windows(2) {
        let (opt, next) = (&pair[0], &pair[1]);
        let (oi, ni) = (indent(opt), indent(next));
        if opt.get(oi) == Some(&'-') && !blank(next) && ni > oi && next.get(ni) != Some(&'-') {
            *counts.entry(ni).or_default() += 1;
        }
    }
    counts.into_iter().max_by_key(|&(col, n)| (n, std::cmp::Reverse(col))).map(|(c, _)| c)
}

/// Split `--name[=X]: description` at its first `: ` outside brackets.
fn colon_split(l: &[char], ind: usize) -> Option<(String, String)> {
    let mut depth = 0i32;
    for k in ind..l.len().saturating_sub(1) {
        match l[k] {
            '[' | '<' | '{' | '(' => depth += 1,
            ']' | '>' | '}' | ')' => depth -= 1,
            ':' if depth == 0 && l[k + 1] == ' ' => {
                return Some((l[ind..k].iter().collect(), l[k + 1..].iter().collect()));
            }
            _ => {}
        }
    }
    None
}

/// Split an entry line into its option part and the description on the same line.
fn split_entry(l: &[char], ind: usize, desc_col: Option<usize>) -> (String, String) {
    let text = |a: usize, b: usize| l[a..b].iter().collect::<String>();
    if let Some(k) = (ind..l.len().saturating_sub(1)).find(|&k| l[k] == ' ' && l[k + 1] == ' ') {
        return (text(ind, k), text(k, l.len()));
    }
    // A short tag one space before the description column (`--help Print help.`). Not
    // when what sits there is another name (`-warn, -nowarn`) or a lone value word
    // (`-atime n`): those are all tag.
    if let Some(d) = desc_col {
        if d > ind + 1 && l.len() > d && l[d - 1] == ' ' && l[d] != ' ' {
            let (tag, desc) = (text(ind, d - 1), text(d, l.len()));
            let more_tag = desc.starts_with(['-', '<', '[', '{', '=']);
            if !tag.trim_end().ends_with(',') && !more_tag && desc.trim().contains(' ') {
                return (tag, desc);
            }
        }
    }
    (text(ind, l.len()), String::new())
}

/// Parse an option part (`-e PATTERNS, --regexp=PATTERNS`, `--[no-]color`,
/// `--hyperlink[=<WHEN>]`, `--raw-input / -R:`) into `(name, eq_value)` pairs. `None`
/// when it is not one.
fn parse_option_part(part: &str) -> Option<Vec<(String, bool)>> {
    let mut names = Vec::new();
    let part = part.trim().trim_end_matches(':').replace(" / ", ", ");
    for alt in split_top_level(&part, ',') {
        let alt = alt.trim();
        if alt.is_empty() {
            continue;
        }
        let chars: Vec<char> = alt.chars().collect();
        let dashes = chars.iter().take_while(|c| **c == '-').count();
        if !(1..=2).contains(&dashes) {
            return None;
        }
        let mut i = dashes;
        let negatable = chars[i..].starts_with(&['[', 'n', 'o', '-', ']']);
        if negatable {
            i += 5;
        }
        let start = i;
        if !chars.get(i).is_some_and(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        while chars.get(i).is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-') {
            i += 1;
        }
        let base: String = chars[start..i].iter().collect();
        // `-NUM` (grep, head) stands for a number, not an option called NUM.
        if dashes == 1 && base.len() > 1 && base.chars().all(|c| c.is_ascii_uppercase()) {
            return None;
        }
        let rest: String = chars[i..].iter().collect();
        let eq_value = rest.starts_with('=');
        // `#` is zstd's number placeholder (`-T#`, `-b#`).
        let attached_ok = rest.is_empty() || rest.starts_with([' ', '=', '[', '<', '{', '#']);
        if !attached_ok || !value_looks_like_placeholder(rest.trim_start_matches('=')) {
            return None;
        }
        let dash = &alt[..dashes];
        names.push((format!("{dash}{base}"), eq_value));
        if negatable {
            names.push((format!("{dash}no-{base}"), eq_value));
        }
    }
    (!names.is_empty()).then_some(names)
}

/// Whether what follows an option name is a value placeholder (`FILE`, `<file>`,
/// `[=WHEN]`, `{a,b}`, `command ;`) rather than the start of a sentence. Bracketed groups
/// are always fine; the first bare word is too (`-name pattern`), but a further one may not
/// carry lowercase letters (`-1 means unlimited` is prose).
fn value_looks_like_placeholder(rest: &str) -> bool {
    let mut words = 0;
    let mut depth = 0i32;
    let mut word = String::new();
    let check = |word: &mut String, words: &mut usize| -> bool {
        let w = std::mem::take(word);
        let bare = !w.is_empty() && !w.starts_with(['[', '<', '{', '(']);
        if !bare {
            return true;
        }
        *words += 1;
        *words == 1 && !w.ends_with(['.', ':']) || !w.chars().any(|c| c.is_lowercase())
    };
    for c in rest.chars() {
        match c {
            '[' | '<' | '{' | '(' => depth += 1,
            ']' | '>' | '}' | ')' => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            return false;
        }
        if c == ' ' && depth == 0 {
            if !check(&mut word, &mut words) {
                return false;
            }
        } else {
            word.push(c);
        }
    }
    depth == 0 && check(&mut word, &mut words)
}

/// Split `s` on `sep` outside brackets, so `--env={a,b}` stays whole.
fn split_top_level(s: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0i32, 0);
    for (i, c) in s.char_indices() {
        match c {
            '[' | '<' | '{' | '(' => depth += 1,
            ']' | '>' | '}' | ')' => depth -= 1,
            c if c == sep && depth == 0 => {
                parts.push(&s[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

/// The first sentence of a description, whitespace collapsed, at most [`MAX_DESC`] chars.
fn clean_desc(desc: &str) -> String {
    let flat = desc.split_whitespace().collect::<Vec<_>>().join(" ");
    let first = match flat.find(". ") {
        Some(i) => &flat[..i],
        None => flat.trim_end_matches('.').trim_end(),
    };
    if first.chars().count() <= MAX_DESC {
        return first.to_string();
    }
    let cut: String = first.chars().take(MAX_DESC - 1).collect();
    format!("{}…", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str) -> Vec<String> {
        parse_options(text).iter().map(Opt::line).map(|l| l.split('\t').next().unwrap().to_string()).collect()
    }

    fn desc_of(text: &str, name: &str) -> String {
        parse_options(text).into_iter().find(|o| o.name == name).expect(name).desc
    }

    /// GNU man-page layout: the tag on its own line, the description below at column 14;
    /// a short tag shares its line with the description, one space apart.
    const GREP_MAN: &str = "\
OPTIONS
   Generic Program Information
       --help Output a usage message and exit.

       -V, --version
              Output the version number of grep and exit.

   Matching Control
       -e PATTERNS, --regexp=PATTERNS
              Use PATTERNS as the patterns.  If this option is used multiple times or is combined with the -f (--file) option, search for all  patterns  given.
              This option can be used to protect a pattern beginning with “-”.

       -i, --ignore-case
              Ignore case distinctions in patterns and input data, so that characters that differ only in case match each other.

       --color[=WHEN], --colour[=WHEN]
              Surround the matched strings with escape sequences.
";

    #[test]
    fn man_page_entries_with_descriptions_below() {
        assert_eq!(
            names(GREP_MAN),
            ["--help", "-V", "--version", "-e", "--regexp=", "-i", "--ignore-case", "--color", "--colour"]
        );
        assert_eq!(desc_of(GREP_MAN, "--help"), "Output a usage message and exit");
        assert_eq!(desc_of(GREP_MAN, "-e"), "Use PATTERNS as the patterns");
        // An optional value (`[=WHEN]`) completes as a plain flag, not `--color=`.
        assert!(!parse_options(GREP_MAN).iter().any(|o| o.name == "--color" && o.eq_value));
    }

    /// uutils-style man page: a short tag padded to the description column, with
    /// bracketed trailers and bullet lists under it.
    #[test]
    fn padded_short_tags_and_bracketed_trailers() {
        let page = "\
OPTIONS
       -C     Display the files in columns.

       -T, --tabsize <COLS>
              Assume tab stops at each COLS instead of 8

       --zero List entries separated by ASCII NUL characters.

       --hyperlink[=<WHEN>] [default: never]
              hyperlink file names WHEN

              Possible values:

                     • always
";
        assert_eq!(names(page), ["-C", "-T", "--tabsize", "--zero", "--hyperlink"]);
        assert_eq!(desc_of(page, "-C"), "Display the files in columns");
        assert_eq!(desc_of(page, "--zero"), "List entries separated by ASCII NUL characters");
        assert_eq!(desc_of(page, "--hyperlink"), "hyperlink file names WHEN");
    }

    /// `--help` output (GNU, argparse, clap): description after two or more spaces, or on
    /// the next line when the tag is long.
    #[test]
    fn help_output_layouts() {
        let help = "\
Usage: ls [OPTION]... [FILE]...
  -a, --all                  do not ignore entries starting with .
  -w, --width=COLS           set output width to COLS.  0 means no limit
      --[no-]color           colorize the output
  --system-site-packages
                        Give the virtual environment access to the system
                        site-packages dir.
  -h, --help     Print help
";
        assert_eq!(
            names(help),
            ["-a", "--all", "-w", "--width=", "--color", "--no-color", "--system-site-packages", "-h", "--help"]
        );
        assert_eq!(desc_of(help, "--all"), "do not ignore entries starting with");
        assert_eq!(
            desc_of(help, "--system-site-packages"),
            "Give the virtual environment access to the system site-packages dir"
        );
    }

    /// find(1): single-dash long options with bare-word values, and a continuation line
    /// that starts with an option name is part of a description, not an entry.
    #[test]
    fn single_dash_long_options_and_continuations() {
        let page = "\
EXPRESSION
       -L     Follow symbolic links.  When find examines or prints information about files,
              -newer  predicate; any files listed as the argument of -newer will be dereferenced.

       -name pattern
              Base of file name matches shell pattern pattern.

       -exec command ;
              Execute command; true if 0 status is returned.
";
        assert_eq!(names(page), ["-L", "-name", "-exec"]);
    }

    /// find(1)'s tags that are only tag, though text reaches the description column.
    #[test]
    fn tags_reaching_the_description_column() {
        let page = "\
OPTIONS
       -warn, -nowarn
              Turn warning messages on or off.

       -atime n
              File was last accessed n*24 hours ago.

       --zero List entries separated by NUL.
";
        assert_eq!(names(page), ["-warn", "-nowarn", "-atime", "--zero"]);
        assert_eq!(desc_of(page, "-atime"), "File was last accessed n*24 hours ago");
    }

    /// zstd(1)'s bulleted `--name: description` entries, and uutils' value placeholder
    /// sitting at the description column.
    #[test]
    fn bulleted_colon_entries_and_placeholders_at_the_column() {
        let page = "\
OPTIONS
       •   --ultra: unlocks high compression levels 20+ (maximum 22).
           these levels.

       •   --fast[=#]: switch to ultra-fast compression levels.

       •   -T#, --threads=#: Compress using # working threads (default: 1).

       --from <UNIT> [default: none]
              auto-scale input numbers to UNITs; see UNIT below

       * not an option: just a bullet
";
        assert_eq!(names(page), ["--ultra", "--fast", "-T", "--threads=", "--from"]);
        assert_eq!(desc_of(page, "--ultra"), "unlocks high compression levels 20+ (maximum 22)");
        assert_eq!(desc_of(page, "--from"), "auto-scale input numbers to UNITs; see UNIT below");
    }

    /// jq(1): `--long / -s:` tags with the description one blank line below.
    #[test]
    fn slash_alternatives_and_a_description_after_a_blank() {
        let page = "\
INVOKING JQ
       --raw-input / -R:

              Don't parse the input as JSON.

       --args:

              Remaining arguments are positional string arguments.
";
        assert_eq!(names(page), ["--raw-input", "-R", "--args"]);
        assert_eq!(desc_of(page, "-R"), "Don't parse the input as JSON");
    }

    /// Body text whose wrapped line happens to start with an option is not an entry.
    #[test]
    fn wrapped_body_text_is_not_an_entry() {
        let page = "\
DESCRIPTION
       If no expression is given, the expression
       -print is used (but you should consider using -print0 instead).

       -print0
              True; print the full file name.
";
        assert_eq!(names(page), ["-print0"]);
    }

    #[test]
    fn prose_and_junk_are_not_options() {
        let text = "\
OPTIONS
       -1 means unlimited.
       - a bullet point
       --  end of options
       -NUM   same as --context=NUM
       ---- a rule
";
        assert!(parse_options(text).is_empty(), "{:?}", parse_options(text));
    }

    #[test]
    fn unicode_dashes_overstrike_and_tabs_are_normalised() {
        // groff's U+2010 hyphen and U+2212 minus, bold overstrike, and a tab separator.
        let text = "       \u{2010}a, \u{2212}\u{2212}all\tshow all\n       -\u{8}--\u{8}-b\u{8}bo\u{8}ol\u{8}ld\u{8}d\n              bold option\n";
        assert_eq!(names(text), ["-a", "--all", "--bold"]);
        assert_eq!(desc_of(text, "--bold"), "bold option");
    }

    #[test]
    fn duplicates_keep_their_first_description() {
        let text = "  -v, --verbose   be chatty\n\nEXAMPLES\n  -v, --verbose   something else\n";
        let opts = parse_options(text);
        assert_eq!(opts.len(), 2);
        assert_eq!(opts[0].desc, "be chatty");
    }

    #[test]
    fn long_descriptions_are_cut() {
        let text = format!("  --x   {}\n", "word ".repeat(60));
        let d = desc_of(&text, "--x");
        assert_eq!(d.chars().count(), MAX_DESC);
        assert!(d.ends_with('…'));
    }

    #[test]
    fn output_lines_mark_eq_values() {
        let o = Opt { name: "--width".into(), eq_value: true, desc: "set width".into() };
        assert_eq!(o.line(), "--width=\tset width");
        let o = Opt { name: "-a".into(), eq_value: false, desc: String::new() };
        assert_eq!(o.line(), "-a\t");
    }

    #[test]
    fn help_is_never_run_for_destructive_commands_or_paths() {
        for bad in ["rm", "dd", "shred", "mkfs", "mkfs.ext4", "reboot", "./tool", "/bin/ls", "a;b", "-x"] {
            assert!(!help_runnable(bad), "{bad} must not be run");
        }
        for ok in ["mytool", "rg", "fd", "python3"] {
            assert!(help_runnable(ok), "{ok} may be run");
        }
        // A path or junk never reaches `man` or the command either.
        assert!(options_for("../../bin/rm", true).is_empty());
        assert!(options_for("x; rm -rf ~", true).is_empty());
    }

    #[test]
    fn run_with_timeout_kills_a_hung_process() {
        let mut c = Command::new("sleep");
        c.arg("30");
        let t = Instant::now();
        assert!(run_with_timeout(c).is_none());
        assert!(t.elapsed() < RUN_TIMEOUT + Duration::from_secs(2));
        let mut c = Command::new("sh");
        c.args(["-c", "echo out; echo err >&2"]);
        let text = run_with_timeout(c).expect("ran");
        assert!(text.contains("out") && text.contains("err"));
    }
}
