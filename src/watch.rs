//! Applying `.dropboxignore` rules as files appear, using inotify.
//!
//! Only folders Dropbox syncs are watched. Ignored folders (`target/`,
//! `node_modules/`) get no watches, so a build inside one never wakes us up.
//!
//! inotify isn't recursive, so every folder has its own watch, labelled with the
//! path it had when it was added. A folder is always watched *before* it is
//! listed: anything created in between shows up in the listing, as an event, or
//! both, and handling an entry twice is harmless.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::OsStr,
    mem::MaybeUninit,
    os::{fd::OwnedFd, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
    io::Errno,
};

use crate::{
    dropbox,
    rules::{FILE_NAME, Rules},
    ui::{self, Mark},
};

/// How long a changed `.dropboxignore` must be left alone before it is applied.
/// Ignoring deletes the online copy, so never act on a half-written file.
const RULES_SETTLE: Duration = Duration::from_secs(1);

/// What a watch descriptor stands for.
enum Watch {
    /// A synced folder and the rules for its children
    Folder(PathBuf, Rules),
    /// The `.dropboxignore` file of this folder
    RulesOf(PathBuf),
}

impl Watch {
    /// Where the watch sits in the tree, unique per watch.
    fn key(&self) -> PathBuf {
        match self {
            Watch::Folder(path, _) => path.clone(),
            Watch::RulesOf(dir) => dir.join(FILE_NAME),
        }
    }
}

/// An inotify event detached from the read buffer.
struct Event {
    wd: i32,
    flags: ReadFlags,
    name: Option<PathBuf>,
}

pub struct Watcher {
    inotify: OwnedFd,
    root: PathBuf,
    /// Where to start looking for rules: `root` or a folder above it
    top: PathBuf,
    watches: HashMap<i32, Watch>,
    /// Sorted by path component, so a folder's descendants directly follow it
    paths: BTreeMap<PathBuf, i32>,
    /// Folders whose `.dropboxignore` changed, and when that is to be applied
    stale: BTreeSet<PathBuf>,
    apply_at: Option<Instant>,
}

impl Watcher {
    /// Apply the rules to everything in `root` and start watching it. Rules from
    /// `top` (usually the Dropbox folder) down to `root` apply too, but only edits
    /// inside `root` are noticed.
    pub fn new(root: PathBuf, top: PathBuf) -> Result<Self> {
        let mut watcher = Self {
            inotify: inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)
                .context("could not start inotify")?,
            root,
            top,
            watches: HashMap::new(),
            paths: BTreeMap::new(),
            stale: BTreeSet::new(),
            apply_at: None,
        };
        watcher.scan_all()?;
        Ok(watcher)
    }

    /// Number of folders being watched.
    pub fn folders(&self) -> usize {
        self.watches
            .values()
            .filter(|w| matches!(w, Watch::Folder(..)))
            .count()
    }

    /// Sleep until something happens (or `timeout` passes) and deal with it.
    pub fn step(&mut self, timeout: Option<Duration>) -> Result<()> {
        let settle = self
            .apply_at
            .map(|at| at.saturating_duration_since(Instant::now()));
        let wait = match (settle, timeout) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
        .map(|d| Timespec::try_from(d).expect("short timeout"));
        match poll(
            &mut [PollFd::new(&self.inotify, PollFlags::IN)],
            wait.as_ref(),
        ) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(err) => return Err(err).context("could not wait for changes"),
        }
        for event in self.read_events()? {
            self.handle(event)?;
        }
        if self.apply_at.is_some_and(|at| at <= Instant::now()) {
            self.apply_at = None;
            for dir in std::mem::take(&mut self.stale) {
                self.reload_rules(&dir)?;
            }
        }
        Ok(())
    }

    fn read_events(&self) -> Result<Vec<Event>> {
        let mut buf = [MaybeUninit::uninit(); 64 * 1024];
        let mut reader = inotify::Reader::new(&self.inotify, &mut buf);
        let mut events = Vec::new();
        loop {
            match reader.next() {
                Ok(event) => events.push(Event {
                    wd: event.wd(),
                    flags: event.events(),
                    name: event
                        .file_name()
                        .map(|n| PathBuf::from(OsStr::from_bytes(n.to_bytes()))),
                }),
                Err(Errno::WOULDBLOCK) => return Ok(events),
                Err(Errno::INTR) => {}
                Err(err) => return Err(err).context("could not read inotify events"),
            }
            // a busy tree could keep us reading forever; handle what we have
            if reader.is_buffer_empty() && events.len() >= 4096 {
                return Ok(events);
            }
        }
    }

    fn handle(&mut self, event: Event) -> Result<()> {
        if event.flags.contains(ReadFlags::QUEUE_OVERFLOW) {
            ui::warn("too many changes at once; rescanning everything");
            self.unwatch(&self.root.clone());
            return self.scan_all();
        }
        if event.flags.contains(ReadFlags::IGNORED) {
            // the kernel dropped the watch: its folder or file is gone
            if let Some(watch) = self.watches.remove(&event.wd) {
                let key = watch.key();
                if self.paths.get(&key) == Some(&event.wd) {
                    self.paths.remove(&key);
                }
                if key == self.root {
                    bail!("{} is gone", ui::tilde(&self.root));
                }
            }
            return Ok(());
        }
        // events can outlive a watch we removed; whatever they reported was
        // covered by the scan that replaced it
        let (dir, rules) = match self.watches.get(&event.wd) {
            None => return Ok(()),
            Some(Watch::RulesOf(dir)) => {
                let dir = dir.clone();
                self.rules_changed(dir);
                return Ok(());
            }
            Some(Watch::Folder(dir, rules)) => (dir.clone(), rules.clone()),
        };
        let Some(name) = event.name else {
            return Ok(()); // the folder's own attributes; its parent reports those too
        };
        let path = dir.join(&name);
        let is_dir = event.flags.contains(ReadFlags::ISDIR);

        if event.flags.contains(ReadFlags::MOVED_FROM) {
            if is_dir {
                self.unwatch(&path);
            }
            return Ok(());
        }
        if name == Path::new(FILE_NAME) && !event.flags.contains(ReadFlags::ATTRIB) {
            self.watch_rules(&dir)?;
            self.rules_changed(dir);
        }
        // a watched folder's attributes changed: only its ignore flag matters
        let known = event.flags.contains(ReadFlags::ATTRIB) && self.paths.contains_key(&path);
        self.visit(path, is_dir, &rules, known)
    }

    fn rules_changed(&mut self, dir: PathBuf) {
        self.stale.insert(dir);
        self.apply_at = Some(Instant::now() + RULES_SETTLE);
    }

    fn reload_rules(&mut self, dir: &Path) -> Result<()> {
        if *dir == self.root {
            return self.scan_all();
        }
        let parent = dir.parent().and_then(|p| self.paths.get(p));
        let Some(Watch::Folder(_, rules)) = parent.and_then(|wd| self.watches.get(wd)) else {
            return Ok(()); // moved or ignored in the meantime
        };
        if !self.paths.contains_key(dir) {
            return Ok(());
        }
        let rules = rules.descend(dir);
        self.scan(dir.to_path_buf(), rules)
    }

    fn scan_all(&mut self) -> Result<()> {
        let rules = Rules::for_dir(&self.root, Some(&self.top));
        self.scan(self.root.clone(), rules)?;
        if !self.paths.contains_key(&self.root) {
            bail!("could not watch {}", ui::tilde(&self.root));
        }
        Ok(())
    }

    /// Bring one entry in line with the rules, and watch it if it is a synced
    /// folder. `known` folders are already being watched.
    fn visit(&mut self, path: PathBuf, is_dir: bool, rules: &Rules, known: bool) -> Result<()> {
        if self.settle(&path, is_dir, rules) {
            if is_dir && !known {
                let rules = rules.descend(&path);
                self.scan(path, rules)?;
            }
        } else if is_dir {
            self.unwatch(&path);
        }
        Ok(())
    }

    /// Ignore `path` if a rule asks for it. Returns whether Dropbox syncs it.
    fn settle(&self, path: &Path, is_dir: bool, rules: &Rules) -> bool {
        let verdict = rules.check(path, is_dir);
        // a file without a rule needs nothing, so don't even look at its attributes
        if !is_dir && !verdict.should_ignore() {
            return true;
        }
        if dropbox::is_ignored(path) {
            return false;
        }
        let Some(rule) = verdict.rule().filter(|_| verdict.should_ignore()) else {
            return true;
        };
        // symlinks can't carry the attribute, and temporary files may be gone already
        match std::fs::symlink_metadata(path) {
            Ok(meta) if !meta.is_symlink() => {}
            _ => return true,
        }
        match dropbox::set_ignored(path, true) {
            Ok(()) => {
                println!(
                    "{} {}  {}",
                    Mark::Ignored.icon(),
                    ui::tilde(path),
                    rule.describe(Some(&self.root))
                );
                false
            }
            Err(_) if !path.exists() => true,
            Err(err) => {
                ui::error(&err);
                true
            }
        }
    }

    /// Watch `dir` and every synced folder below it, applying rules on the way.
    fn scan(&mut self, dir: PathBuf, rules: Rules) -> Result<()> {
        let mut stack = vec![(dir, rules)];
        while let Some((dir, rules)) = stack.pop() {
            if !self.watch(Watch::Folder(dir.clone(), rules.clone()))? {
                continue;
            }
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    ui::warn(format!("skipping {}: {err}", ui::tilde(&dir)));
                    continue;
                }
            };
            for entry in entries.flatten() {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let path = entry.path();
                if entry.file_name() == FILE_NAME {
                    self.watch_rules(&dir)?;
                }
                if !self.settle(&path, kind.is_dir(), &rules) {
                    if kind.is_dir() {
                        self.unwatch(&path);
                    }
                } else if kind.is_dir() {
                    let rules = rules.descend(&path);
                    stack.push((path, rules));
                }
            }
        }
        Ok(())
    }

    fn watch_rules(&mut self, dir: &Path) -> Result<()> {
        self.watch(Watch::RulesOf(dir.to_path_buf())).map(|_| ())
    }

    /// Add or relabel a watch. False when the path vanished or can't be read.
    fn watch(&mut self, watch: Watch) -> Result<bool> {
        let path = watch.key();
        let flags = match watch {
            // no write events: Dropbox's flag and the rules only depend on names
            Watch::Folder(..) => {
                WatchFlags::CREATE
                    | WatchFlags::MOVED_TO
                    | WatchFlags::MOVED_FROM
                    | WatchFlags::ATTRIB
                    | WatchFlags::ONLYDIR
                    | WatchFlags::DONT_FOLLOW
                    | WatchFlags::EXCL_UNLINK
            }
            Watch::RulesOf(_) => {
                WatchFlags::CLOSE_WRITE | WatchFlags::DELETE_SELF | WatchFlags::MOVE_SELF
            }
        };
        let wd = match inotify::add_watch(&self.inotify, &path, flags) {
            Ok(wd) => wd,
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(false),
            Err(Errno::ACCESS) => {
                ui::warn(format!("can't watch {}: no permission", ui::tilde(&path)));
                return Ok(false);
            }
            Err(Errno::NOSPC) => bail!(
                "out of inotify watches after {}; raise fs.inotify.max_user_watches",
                ui::plural(self.watches.len() as u64, "watch", "watches")
            ),
            Err(err) => {
                return Err(err).with_context(|| format!("could not watch {}", ui::tilde(&path)));
            }
        };
        // the same descriptor comes back for an inode we already watch
        if let Some(old) = self.watches.insert(wd, watch) {
            let old = old.key();
            if old != path && self.paths.get(&old) == Some(&wd) {
                self.paths.remove(&old);
            }
        }
        if let Some(old) = self.paths.insert(path, wd)
            && old != wd
            && self.watches.remove(&old).is_some()
        {
            // fails if the old inode is gone, which removes its watch anyway
            let _ = inotify::remove_watch(&self.inotify, old);
        }
        Ok(true)
    }

    /// Stop watching `path` and everything below it.
    fn unwatch(&mut self, path: &Path) {
        let below: Vec<PathBuf> = self
            .paths
            .range(path.to_path_buf()..)
            .take_while(|(p, _)| p.starts_with(path))
            .map(|(p, _)| p.clone())
            .collect();
        for path in below {
            if let Some(wd) = self.paths.remove(&path) {
                self.watches.remove(&wd);
                let _ = inotify::remove_watch(&self.inotify, wd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A scratch tree in `target/`, since tmpfs may not support user xattrs.
    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str, rules: &str) -> Self {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target/watch-tests")
                .join(format!("{name}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(FILE_NAME), rules).unwrap();
            Tree(dir)
        }

        fn mkdir(&self, path: &str) {
            fs::create_dir_all(self.0.join(path)).unwrap();
        }

        fn ignored(&self, path: &str) -> bool {
            dropbox::is_ignored(&self.0.join(path))
        }

        fn watch(&self) -> Watcher {
            Watcher::new(self.0.clone(), self.0.clone()).unwrap()
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    impl Watcher {
        /// Handle everything pending, including settling rule changes.
        fn catch_up(&mut self) {
            loop {
                self.step(Some(Duration::from_millis(50))).unwrap();
                let mut fds = [PollFd::new(&self.inotify, PollFlags::IN)];
                let idle = poll(&mut fds, Some(&Timespec::default())).unwrap() == 0;
                if idle && self.apply_at.is_none() {
                    return;
                }
            }
        }

        fn watches(&self, tree: &Tree, path: &str) -> bool {
            self.paths.contains_key(&tree.0.join(path))
        }
    }

    #[test]
    fn ignores_new_folders_and_never_watches_inside() {
        let tree = Tree::new("new", "target/\n*.log\n");
        tree.mkdir("old/target/debug");
        let mut watcher = tree.watch();
        assert!(tree.ignored("old/target"));
        assert!(!watcher.watches(&tree, "old/target"));
        assert!(!watcher.watches(&tree, "old/target/debug"));

        // created in one go, so the inner folders can't all be seen as events
        tree.mkdir("app/crates/core/target/debug/deps");
        fs::write(tree.0.join("app/x.log"), "").unwrap();
        fs::write(tree.0.join("app/x.txt"), "").unwrap();
        watcher.catch_up();
        assert!(tree.ignored("app/crates/core/target"));
        assert!(tree.ignored("app/x.log"));
        assert!(!tree.ignored("app/x.txt"));
        assert!(watcher.watches(&tree, "app/crates/core"));
        assert!(!watcher.watches(&tree, "app/crates/core/target"));

        // activity inside an ignored folder causes no events at all
        tree.mkdir("app/crates/core/target/release");
        fs::write(tree.0.join("app/crates/core/target/release/a.log"), "").unwrap();
        assert!(watcher.read_events().unwrap().is_empty());
    }

    #[test]
    fn follows_moved_folders() {
        let tree = Tree::new("moves", "target/\n");
        tree.mkdir("a/deep");
        tree.mkdir("a-sibling");
        let mut watcher = tree.watch();
        fs::rename(tree.0.join("a"), tree.0.join("b")).unwrap();
        watcher.catch_up();
        assert!(!watcher.watches(&tree, "a"));
        assert!(!watcher.watches(&tree, "a/deep"));
        assert!(watcher.watches(&tree, "a-sibling"));
        tree.mkdir("b/deep/target");
        watcher.catch_up();
        assert!(tree.ignored("b/deep/target"));

        // renaming onto an ignored name
        fs::rename(tree.0.join("b/deep"), tree.0.join("target")).unwrap();
        watcher.catch_up();
        assert!(tree.ignored("target"));
        assert!(!watcher.watches(&tree, "target"));
    }

    #[test]
    fn applies_changed_rules() {
        let tree = Tree::new("rules", "target/\n");
        tree.mkdir("web/dist");
        tree.mkdir("web/out");
        let mut watcher = tree.watch();
        assert!(!tree.ignored("web/dist"));

        // a new file, then an edit in place, then a replacement by rename
        fs::write(tree.0.join("web/.dropboxignore"), "dist/\n").unwrap();
        watcher.catch_up();
        assert!(tree.ignored("web/dist"));
        assert!(!watcher.watches(&tree, "web/dist"));

        fs::write(tree.0.join("web/.dropboxignore"), "dist/\nout/\n").unwrap();
        watcher.catch_up();
        assert!(tree.ignored("web/out"));

        fs::write(tree.0.join("new-rules"), "target/\nlate/\n").unwrap();
        fs::rename(tree.0.join("new-rules"), tree.0.join(FILE_NAME)).unwrap();
        watcher.catch_up();
        tree.mkdir("web/late");
        watcher.catch_up();
        assert!(tree.ignored("web/late"));

        // removing the rules file removes its rules
        fs::remove_file(tree.0.join("web/.dropboxignore")).unwrap();
        watcher.catch_up();
        tree.mkdir("web/src/dist");
        watcher.catch_up();
        assert!(!tree.ignored("web/src/dist"));
    }

    #[test]
    fn follows_the_ignore_flag() {
        let tree = Tree::new("flag", "target/\n");
        tree.mkdir("videos/raw");
        let mut watcher = tree.watch();
        dropbox::set_ignored(&tree.0.join("videos"), true).unwrap();
        watcher.catch_up();
        assert!(!watcher.watches(&tree, "videos"));
        assert!(!watcher.watches(&tree, "videos/raw"));

        dropbox::set_ignored(&tree.0.join("videos"), false).unwrap();
        watcher.catch_up();
        assert!(watcher.watches(&tree, "videos/raw"));
    }

    #[test]
    fn forgets_deleted_folders() {
        let tree = Tree::new("deleted", "target/\n");
        tree.mkdir("a/b/c");
        let mut watcher = tree.watch();
        let before = watcher.folders();
        fs::remove_dir_all(tree.0.join("a")).unwrap();
        watcher.catch_up();
        assert_eq!(watcher.folders(), before - 3);
        assert_eq!(watcher.watches.len(), watcher.paths.len());
    }
}
