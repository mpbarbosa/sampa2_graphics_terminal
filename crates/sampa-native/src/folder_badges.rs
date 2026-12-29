//! Folder badges (docs/spec-folder-badges.md): mark the git and Claude Code folders in `ls`
//! output. `ls --hyperlink` tags every name with an invisible `file://host/path` link, so the
//! exact path behind a name is known without parsing the listing. This module turns those
//! links into local paths and looks up each folder's markers on a worker thread; the renderer
//! draws the result. Nothing here ever writes to the terminal grid.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

/// How long a folder's markers are trusted before a redraw looks again.
const RECHECK: Duration = Duration::from_secs(5);
/// Links remembered at once; past this the cache starts over.
const CACHE_MAX: usize = 4096;

/// What a folder's markers say it is. A folder with neither gets no badge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Badge {
    Git,
    Claude,
    GitClaude,
}

/// Whether an OSC 8 target is a `file:` link. Sampa never opens those, so they are not drawn
/// as links either.
pub fn is_file_uri(uri: &str) -> bool {
    uri.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:"))
}

/// The local path a `file://` link names. `None` when it names another host (`ls` over SSH,
/// in a container), or this machine's name is unknown and the link gives one.
fn local_path(uri: &str, host: Option<&str>) -> Option<PathBuf> {
    let rest = uri.get(..7).filter(|s| s.eq_ignore_ascii_case("file://")).map(|_| &uri[7..])?;
    let (link_host, path) = rest.split_at(rest.find('/')?);
    let ours = link_host.is_empty()
        || link_host.eq_ignore_ascii_case("localhost")
        || host.is_some_and(|h| h.eq_ignore_ascii_case(link_host));
    let bytes = percent_decode(path)?;
    (ours && !bytes.contains(&0)).then(|| PathBuf::from(OsString::from_vec(bytes)))
}

/// Undo `%XX` escapes. File names need not be UTF-8, hence bytes. `None` if malformed.
fn percent_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len());
    let mut it = s.bytes();
    while let Some(b) = it.next() {
        if b == b'%' {
            let hi = (it.next()? as char).to_digit(16)?;
            let lo = (it.next()? as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
        } else {
            out.push(b);
        }
    }
    Some(out)
}

/// Look for the markers. `.git` may be a directory or a file (worktrees, submodules). Claude
/// Code keeps the user's own settings in `~/.claude`, so in `home` that directory says nothing
/// about a project and only `CLAUDE.md` counts.
fn inspect(dir: &Path, home: Option<&Path>) -> Option<Badge> {
    let git = dir.join(".git").exists();
    let claude = dir.join("CLAUDE.md").is_file()
        || (home != Some(dir) && dir.join(".claude").is_dir());
    match (git, claude) {
        (true, true) => Some(Badge::GitClaude),
        (true, false) => Some(Badge::Git),
        (false, true) => Some(Badge::Claude),
        (false, false) => None,
    }
}

/// The column a name's badge goes in: the blank cell after it, given the cells that follow the
/// link. `ls` may close a quoted name and add an `-F` indicator first. `None` when there is no
/// blank cell there (a name that wraps or fills the row, `ls -m`'s comma).
pub fn badge_offset(mut after: impl Iterator<Item = char>) -> Option<usize> {
    let mut c = after.next()?;
    let mut off = 0;
    for skip in [&['\'', '"'][..], &['/', '@', '*', '=', '|', '>'][..]] {
        if skip.contains(&c) {
            c = after.next()?;
            off += 1;
        }
    }
    (c == ' ').then_some(off)
}

struct Request {
    uri: String,
    path: PathBuf,
    known: Option<Badge>,
}

#[derive(Clone, Copy)]
enum Freshness {
    /// Queued on the worker.
    Pending,
    Checked(Instant),
    /// Not a local path: nothing to look up, ever.
    Foreign,
}

/// The badge of every link seen lately. [`lookup`](Self::lookup) never touches the disk: the
/// worker does, and calls `notify` when a badge changed so the window redraws.
pub struct FolderBadges {
    host: Option<String>,
    cache: HashMap<String, (Option<Badge>, Freshness)>,
    requests: Sender<Request>,
    results: Receiver<(String, Option<Badge>)>,
}

impl FolderBadges {
    pub fn new(notify: impl Fn() + Send + 'static) -> Self {
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty());
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::with(host, home, notify)
    }

    fn with(host: Option<String>, home: Option<PathBuf>, notify: impl Fn() + Send + 'static) -> Self {
        let (requests, todo) = channel::<Request>();
        let (done, results) = channel();
        std::thread::spawn(move || {
            while let Ok(first) = todo.recv() {
                // Answer everything queued, then redraw once.
                let mut changed = false;
                for r in std::iter::once(first).chain(todo.try_iter()) {
                    let badge = inspect(&r.path, home.as_deref());
                    changed |= badge != r.known;
                    if done.send((r.uri, badge)).is_err() {
                        return;
                    }
                }
                if changed {
                    notify();
                }
            }
        });
        FolderBadges { host, cache: HashMap::new(), requests, results }
    }

    /// The badge known for a link right now, queueing a check when there is none yet or the
    /// last one is old. A stale badge keeps showing until its new check is in.
    pub fn lookup(&mut self, uri: &str) -> Option<Badge> {
        let now = Instant::now();
        for (uri, badge) in self.results.try_iter() {
            self.cache.insert(uri, (badge, Freshness::Checked(now)));
        }
        let known = match self.cache.get(uri) {
            Some(&(badge, Freshness::Checked(at))) if now.duration_since(at) >= RECHECK => badge,
            Some(&(badge, _)) => return badge,
            None => None,
        };
        if self.cache.len() >= CACHE_MAX {
            self.cache.clear();
        }
        let fresh = match local_path(uri, self.host.as_deref()) {
            Some(path) => {
                let _ = self.requests.send(Request { uri: uri.to_string(), path, known });
                Freshness::Pending
            }
            None => Freshness::Foreign,
        };
        self.cache.insert(uri.to_string(), (known, fresh));
        known
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory under the system temp dir, removed on drop.
    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("sampa-badges-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
        fn dir(&self, rel: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(&p).unwrap();
            p
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn local_path_decodes_and_refuses_other_hosts() {
        let p = |u| local_path(u, Some("box"));
        assert_eq!(p("file://box/a%20b/%C3%A9"), Some(PathBuf::from("/a b/é")));
        assert_eq!(p("file:///a"), Some(PathBuf::from("/a")));
        assert_eq!(p("file://localhost/a"), Some(PathBuf::from("/a")));
        assert_eq!(p("file://BOX/a"), Some(PathBuf::from("/a")));
        // Another machine's path must never be looked up on this one.
        assert_eq!(p("file://server/a"), None);
        assert_eq!(local_path("file://box/a", None), None);
        // Not a file link, no path, a bad escape, an embedded NUL.
        for bad in ["https://box/a", "file://box", "file:///a%2", "file:///a%zz", "file:///a%00b", "é"] {
            assert_eq!(p(bad), None, "{bad}");
        }
    }

    #[test]
    fn inspect_tells_the_four_kinds_apart() {
        let t = Tmp::new("inspect");
        t.dir("git/.git");
        t.dir("claude/.claude");
        t.dir("both/.git");
        std::fs::write(t.0.join("both/CLAUDE.md"), "").unwrap();
        // A worktree's `.git` is a file.
        t.dir("worktree");
        std::fs::write(t.0.join("worktree/.git"), "gitdir: x").unwrap();
        t.dir("plain");
        std::fs::write(t.0.join("file"), "").unwrap();
        let k = |n: &str| inspect(&t.0.join(n), None);
        assert_eq!(k("git"), Some(Badge::Git));
        assert_eq!(k("claude"), Some(Badge::Claude));
        assert_eq!(k("both"), Some(Badge::GitClaude));
        assert_eq!(k("worktree"), Some(Badge::Git));
        assert_eq!(k("plain"), None);
        assert_eq!(k("file"), None);
        assert_eq!(k("missing"), None);
    }

    #[test]
    fn the_home_settings_directory_is_not_a_project_marker() {
        let t = Tmp::new("home");
        t.dir(".claude");
        assert_eq!(inspect(&t.0, None), Some(Badge::Claude));
        assert_eq!(inspect(&t.0, Some(&t.0)), None);
        std::fs::write(t.0.join("CLAUDE.md"), "").unwrap();
        assert_eq!(inspect(&t.0, Some(&t.0)), Some(Badge::Claude));
    }

    #[test]
    fn badge_goes_in_the_first_blank_after_the_name() {
        let at = |s: &str| badge_offset(s.chars());
        assert_eq!(at("  next"), Some(0));
        assert_eq!(at("/ next"), Some(1)); // ls -F
        assert_eq!(at("'  next"), Some(1)); // a quoted name
        assert_eq!(at("'/ next"), Some(2));
        assert_eq!(at(", next"), None); // ls -m
        assert_eq!(at("x"), None);
        assert_eq!(at(""), None); // the name reaches the edge
        assert_eq!(at("/"), None);
    }

    #[test]
    fn lookup_answers_from_the_worker_and_only_for_local_links() {
        let t = Tmp::new("lookup");
        t.dir("repo/.git");
        let (tx, rx) = channel();
        let mut b = FolderBadges::with(Some("box".into()), None, move || {
            let _ = tx.send(());
        });
        let here = format!("file://box{}/repo", t.0.display());
        let there = format!("file://server{}/repo", t.0.display());
        // Unknown at first; the worker reports a change, and then it is known.
        assert_eq!(b.lookup(&here), None);
        rx.recv_timeout(Duration::from_secs(10)).expect("a new badge must ask for a redraw");
        assert_eq!(b.lookup(&here), Some(Badge::Git));
        assert_eq!(b.lookup(&there), None);
        assert!(matches!(b.cache[&there].1, Freshness::Foreign));
        // An unchanged re-check stays quiet, or every redraw would cause another one.
        let old = Instant::now().checked_sub(RECHECK).unwrap();
        b.cache.insert(here.clone(), (Some(Badge::Git), Freshness::Checked(old)));
        assert_eq!(b.lookup(&here), Some(Badge::Git), "the old badge shows meanwhile");
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        // A folder that gained a marker is noticed.
        t.dir("repo/.claude");
        let _ = b.lookup(&here); // collect the quiet answer
        b.cache.insert(here.clone(), (Some(Badge::Git), Freshness::Checked(old)));
        b.lookup(&here);
        rx.recv_timeout(Duration::from_secs(10)).expect("a changed badge must ask for a redraw");
        assert_eq!(b.lookup(&here), Some(Badge::GitClaude));
    }
}
