//! `--watch`: waiting for a source to change, so a copy can run again for
//! as long as mza is left running. The source's end runs the watcher:
//! this process for a local source, `mza serve` for one on a host.
//!
//! The native watcher (inotify, FSEvents) is used where it can cover the
//! tree. Where it cannot (a watch limit reached, a file system without
//! change notification, an error from the platform), the tree is rescanned
//! every [`POLL`] instead, and the watcher says so once.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use muzamana_backend::{Kind, RelPath};
use notify::{EventKind, RecursiveMode, Watcher as _};
use tokio::sync::mpsc;

use crate::filter::Filter;

/// Changes closer together than this are taken as one.
const SETTLE: Duration = Duration::from_millis(300);

/// How often the watched directory is checked for having been removed or
/// made again: not every platform reports it.
const REAPPEAR: Duration = Duration::from_secs(1);

/// How often a tree the native watcher cannot cover is rescanned.
/// `MZA_WATCH_POLL` (seconds) forces rescanning at that interval, for
/// tests.
const POLL: Duration = Duration::from_secs(10);

enum Msg {
    Path(PathBuf),
    /// The platform dropped events: anything may have changed.
    Rescan,
    /// The native watcher failed, and can no longer be relied on.
    Failed(notify::Error),
}

pub struct Watcher {
    _inner: Box<dyn notify::Watcher + Send>,
    tx: mpsc::UnboundedSender<Msg>,
    rx: mpsc::UnboundedReceiver<Msg>,
    /// The source directory, or for one file the directory holding it, as
    /// named: through a symbolic link, say, which may later lead elsewhere.
    given: PathBuf,
    /// Where `given` led when it was last watched.
    root: PathBuf,
    /// For one file, its name.
    file: Option<std::ffi::OsString>,
    /// For one file, its path as named, which may be a link to a file in
    /// another directory.
    named: Option<PathBuf>,
    mode: RecursiveMode,
    filter: Filter,
    /// The directory watched, as first found: when the path names another
    /// one (removed and made again), the watch is on the wrong directory.
    found: Option<Identity>,
    /// The rescan interval `MZA_WATCH_POLL` forces.
    forced: Option<Duration>,
    /// Rescanning rather than notified of changes.
    polling: bool,
    /// Why rescanning started, until it has been said.
    notice: Option<String>,
}

impl Watcher {
    /// Watches `src`, a directory (and everything below it) or one file,
    /// ignoring what `filter` leaves out of a copy. It may take a while on
    /// a large tree.
    pub fn new(src: &Path, filter: Filter) -> anyhow::Result<Watcher> {
        let forced = std::env::var("MZA_WATCH_POLL")
            .ok()
            .and_then(|s| s.parse().ok())
            .map(Duration::from_secs);
        Watcher::with(src, filter, forced)
    }

    fn with(src: &Path, filter: Filter, forced: Option<Duration>) -> anyhow::Result<Watcher> {
        let canonical = src
            .canonicalize()
            .with_context(|| format!("{}: cannot watch", src.display()))?;
        let (given, root, file, mode) = if canonical.is_dir() {
            (src.to_path_buf(), canonical, None, RecursiveMode::Recursive)
        } else {
            // A file is watched through its directory: editors replace a
            // file rather than write to it, which ends a watch on the file.
            let parent = canonical
                .parent()
                .context("watching a file with no directory")?
                .to_path_buf();
            let given = match src.parent() {
                Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
                _ => PathBuf::from("."),
            };
            (
                given,
                parent,
                canonical.file_name().map(|n| n.to_owned()),
                RecursiveMode::NonRecursive,
            )
        };
        let named = file.is_some().then(|| src.to_path_buf());
        let (tx, rx) = mpsc::unbounded_channel();
        let found = identity(&given);
        let (inner, notice) = start(&root, mode, &tx, forced)?;
        Ok(Watcher {
            _inner: inner,
            tx,
            rx,
            given,
            root,
            file,
            named,
            mode,
            filter,
            found,
            forced,
            polling: notice.is_some(),
            notice,
        })
    }

    /// Why the watcher is rescanning rather than notified of changes, once.
    pub fn notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    /// Waits for a change a copy would carry, then for changes to stop
    /// arriving for a moment, so a burst of them is one copy.
    pub async fn changed(&mut self) -> anyhow::Result<()> {
        let now = identity(&self.given);
        if self.found.is_none() || (now.is_some() && now != self.found) {
            return self.rewatch().await;
        }
        // Removed since the last wait: that is the change.
        if now.is_none() {
            self.found = None;
            return Ok(());
        }
        let mut look = tokio::time::interval(REAPPEAR);
        look.tick().await;
        loop {
            tokio::select! {
                m = self.rx.recv() => {
                    if self.counts(m.context("watching for changes stopped")?).await? {
                        break;
                    }
                }
                _ = look.tick() => {
                    if identity(&self.given) != self.found {
                        self.found = None;
                        return Ok(());
                    }
                }
            }
        }
        self.settle().await?;
        // The watched directory was removed, and perhaps made again: the
        // next wait watches the path afresh.
        if identity(&self.given) != self.found {
            self.found = None;
        }
        Ok(())
    }

    /// Waits for changes to stop arriving for a moment.
    async fn settle(&mut self) -> anyhow::Result<()> {
        loop {
            match tokio::time::timeout(SETTLE, self.rx.recv()).await {
                Ok(Some(m)) => {
                    self.counts(m).await?;
                }
                Ok(None) => anyhow::bail!("watching for changes stopped"),
                Err(_) => return Ok(()),
            }
        }
    }

    /// Waits for the watched directory to exist again, then watches it
    /// afresh. What is in it now is a change, taken once it settles: it
    /// may still be being filled.
    async fn rewatch(&mut self) -> anyhow::Result<()> {
        let found = loop {
            if let (Some(id), Ok(root)) = (identity(&self.given), self.given.canonicalize()) {
                let Some(named) = &self.named else {
                    self.root = root;
                    break id;
                };
                // A file is watched where it leads, through a link perhaps,
                // so it waits for the file as well as its directory.
                if let Ok(target) = named.canonicalize()
                    && let (Some(parent), Some(name)) = (target.parent(), target.file_name())
                {
                    self.root = parent.to_path_buf();
                    self.file = Some(name.to_owned());
                    break id;
                }
            }
            tokio::time::sleep(REAPPEAR).await;
        };
        let (root, mode, tx, forced) = (self.root.clone(), self.mode, self.tx.clone(), self.forced);
        let (inner, notice) = tokio::task::spawn_blocking(move || start(&root, mode, &tx, forced)).await??;
        self._inner = inner;
        self.found = Some(found);
        self.polling = notice.is_some();
        if notice.is_some() {
            self.notice = notice;
        }
        // Events from the old directory's watcher say nothing more.
        while self.rx.try_recv().is_ok() {}
        self.settle().await
    }

    /// Whether `m` is a change worth a copy, falling back to rescanning
    /// when the native watcher fails.
    async fn counts(&mut self, m: Msg) -> anyhow::Result<bool> {
        Ok(match m {
            Msg::Path(p) => self.wanted(&p),
            Msg::Rescan => true,
            // A rescan that cannot read part of the tree says so each time.
            Msg::Failed(_) if self.polling => false,
            // About one path (a directory gone before it could be watched,
            // say): the watcher still covers the rest, but that path may
            // have changed.
            Msg::Failed(e) if !coverage_lost(&e) => true,
            Msg::Failed(e) => {
                let (root, mode, tx) = (self.root.clone(), self.mode, self.tx.clone());
                let w = tokio::task::spawn_blocking(move || poller(&root, mode, &tx, POLL)).await??;
                self._inner = Box::new(w);
                self.polling = true;
                self.notice = Some(notice(&self.root, &why(&e), POLL));
                // What changed while the watcher was failing is unknown.
                true
            }
        })
    }

    fn wanted(&self, p: &Path) -> bool {
        let Ok(rel) = p.strip_prefix(&self.root) else {
            // Some platforms report the root itself under another name.
            return self.file.is_none();
        };
        if let Some(name) = &self.file {
            return rel.as_os_str() == name.as_os_str();
        }
        let Some(rel) = rel.to_str() else {
            return true;
        };
        if rel.is_empty() {
            return true;
        }
        !excluded(&self.filter, rel, p.is_dir())
    }
}

/// The native watcher on `root`, or rescanning it when that cannot cover
/// it, with why.
fn start(
    root: &Path,
    mode: RecursiveMode,
    tx: &mpsc::UnboundedSender<Msg>,
    forced: Option<Duration>,
) -> anyhow::Result<(Box<dyn notify::Watcher + Send>, Option<String>)> {
    let native = match forced {
        Some(_) => Err("MZA_WATCH_POLL is set".to_string()),
        None => native(root, mode, tx).map_err(|e| why(&e)),
    };
    Ok(match native {
        Ok(w) => (Box::new(w), None),
        Err(why) => {
            let every = forced.unwrap_or(POLL);
            let w = poller(root, mode, tx, every)?;
            (Box::new(w), Some(notice(root, &why, every)))
        }
    })
}

#[cfg(unix)]
type Identity = (u64, u64);
#[cfg(not(unix))]
type Identity = ();

/// Which directory `root` names now, if any.
fn identity(root: &Path) -> Option<Identity> {
    let m = std::fs::metadata(root).ok().filter(|m| m.is_dir())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        Some(())
    }
}

fn handler(tx: &mpsc::UnboundedSender<Msg>) -> impl Fn(notify::Result<notify::Event>) + Send + 'static {
    let tx = tx.clone();
    move |res| match res {
        // Dropped events with no path say nothing about where; those with
        // one (FSEvents coalescing below a directory) are filtered by it.
        Ok(e) if e.need_rescan() && e.paths.is_empty() => {
            let _ = tx.send(Msg::Rescan);
        }
        Ok(e) if e.need_rescan() || !matches!(e.kind, EventKind::Access(_)) => {
            for p in e.paths {
                let _ = tx.send(Msg::Path(p));
            }
        }
        Ok(_) => {}
        Err(e) => {
            let _ = tx.send(Msg::Failed(e));
        }
    }
}

fn native(
    root: &Path,
    mode: RecursiveMode,
    tx: &mpsc::UnboundedSender<Msg>,
) -> notify::Result<notify::RecommendedWatcher> {
    let mut w = notify::recommended_watcher(handler(tx))?;
    w.watch(root, mode)?;
    Ok(w)
}

fn poller(
    root: &Path,
    mode: RecursiveMode,
    tx: &mpsc::UnboundedSender<Msg>,
    every: Duration,
) -> anyhow::Result<notify::PollWatcher> {
    let mut w = notify::PollWatcher::new(handler(tx), notify::Config::default().with_poll_interval(every))
        .context("starting to rescan for changes")?;
    w.watch(root, mode)
        .with_context(|| format!("{}: cannot watch", root.display()))?;
    Ok(w)
}

/// Whether `e` means the native watcher no longer covers the tree, rather
/// than that one path could not be watched.
fn coverage_lost(e: &notify::Error) -> bool {
    match &e.kind {
        notify::ErrorKind::MaxFilesWatch | notify::ErrorKind::Generic(_) => true,
        notify::ErrorKind::Io(io) => io.kind() != std::io::ErrorKind::NotFound,
        _ => false,
    }
}

fn why(e: &notify::Error) -> String {
    match e.kind {
        notify::ErrorKind::MaxFilesWatch => {
            "the limit on watches is reached; raising fs.inotify.max_user_watches lifts it".into()
        }
        _ => e.to_string(),
    }
}

fn notice(root: &Path, why: &str, every: Duration) -> String {
    format!(
        "{}: cannot be watched for changes ({why}); rescanning every {}s instead",
        root.display(),
        every.as_secs()
    )
}

/// Whether `rel` lies in, or is, something `filter` leaves out.
fn excluded(filter: &Filter, rel: &str, is_dir: bool) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    for i in 1..=parts.len() {
        let Ok(path) = RelPath::new(&parts[..i].join("/")) else {
            return false;
        };
        let kind = if i < parts.len() || is_dir {
            Kind::Dir
        } else {
            Kind::File
        };
        if filter.excludes(&path, kind) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::FilterSpec;

    fn filter(patterns: &[&str]) -> Filter {
        Filter::new(&FilterSpec {
            exclude: patterns.iter().map(|p| p.to_string()).collect(),
        })
        .unwrap()
    }

    #[test]
    fn ignores_what_a_copy_leaves_out() {
        let f = filter(&["node_modules", "*.tmp", "/build"]);
        assert!(excluded(&f, "node_modules/x/y.js", false));
        assert!(excluded(&f, "a/b.tmp", false));
        assert!(excluded(&f, "build/out", false));
        assert!(excluded(&f, "dir/.photo.jpg.mza.part", false));
        assert!(!excluded(&f, "src/build/out", false));
        assert!(!excluded(&f, "src/main.rs", false));
    }

    #[tokio::test]
    async fn sees_a_new_file_and_settles() {
        let t = tempfile::tempdir().unwrap();
        let mut w = Watcher::with(t.path(), filter(&["*.tmp"]), None).unwrap();
        assert!(w.notice().is_none());
        // FSEvents can report the directory's own creation, made just
        // before watching began.
        let _ = tokio::time::timeout(Duration::from_millis(800), w.changed()).await;
        std::fs::write(t.path().join("skip.tmp"), b"x").unwrap();
        let quiet = tokio::time::timeout(Duration::from_millis(800), w.changed()).await;
        assert!(quiet.is_err(), "an excluded file counted as a change");
        std::fs::write(t.path().join("new.txt"), b"x").unwrap();
        tokio::time::timeout(Duration::from_secs(5), w.changed())
            .await
            .expect("no change seen")
            .unwrap();
    }

    #[tokio::test]
    async fn a_burst_of_changes_is_one() {
        let t = tempfile::tempdir().unwrap();
        let mut w = Watcher::with(t.path(), filter(&[]), None).unwrap();
        let root = t.path().canonicalize().unwrap();
        let _ = tokio::time::timeout(Duration::from_millis(800), w.changed()).await;
        for i in 0..5 {
            w.tx.send(Msg::Path(root.join(format!("f{i}")))).unwrap();
        }
        tokio::time::timeout(Duration::from_secs(2), w.changed())
            .await
            .expect("no change seen")
            .unwrap();
        let again = tokio::time::timeout(Duration::from_millis(600), w.changed()).await;
        assert!(again.is_err(), "one burst counted twice");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn watches_a_root_made_again() {
        let t = tempfile::tempdir().unwrap();
        let out = t.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let mut w = Watcher::with(&out, filter(&[]), None).unwrap();
        let _ = tokio::time::timeout(Duration::from_millis(800), w.changed()).await;
        std::fs::remove_dir_all(&out).unwrap();
        tokio::time::timeout(Duration::from_secs(5), w.changed())
            .await
            .expect("the removal was not a change")
            .unwrap();
        // Made again and filled for a while, as a build does: one change.
        let filling = {
            let out = out.clone();
            std::thread::spawn(move || {
                std::fs::create_dir(&out).unwrap();
                for i in 0..8 {
                    std::fs::write(out.join(format!("f{i}")), b"x").unwrap();
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
        };
        tokio::time::timeout(Duration::from_secs(8), w.changed())
            .await
            .expect("the directory made again was not a change")
            .unwrap();
        filling.join().unwrap();
        let quiet = tokio::time::timeout(Duration::from_millis(800), w.changed()).await;
        assert!(quiet.is_err(), "filling the directory made again counted twice");
        std::fs::write(out.join("new.txt"), b"x").unwrap();
        tokio::time::timeout(Duration::from_secs(5), w.changed())
            .await
            .expect("no change seen in the directory made again")
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn follows_a_link_to_the_root_when_it_moves() {
        let t = tempfile::tempdir().unwrap();
        let (v1, v2, current) = (t.path().join("v1"), t.path().join("v2"), t.path().join("current"));
        std::fs::create_dir(&v1).unwrap();
        std::os::unix::fs::symlink(&v1, &current).unwrap();
        let mut w = Watcher::with(&current, filter(&[]), None).unwrap();
        let _ = tokio::time::timeout(Duration::from_millis(800), w.changed()).await;
        std::fs::create_dir(&v2).unwrap();
        let next = t.path().join("next");
        std::os::unix::fs::symlink(&v2, &next).unwrap();
        std::fs::rename(&next, &current).unwrap();
        std::fs::remove_dir_all(&v1).unwrap();
        while tokio::time::timeout(Duration::from_secs(3), w.changed()).await.is_ok() {}
        std::fs::write(v2.join("new.txt"), b"x").unwrap();
        tokio::time::timeout(Duration::from_secs(5), w.changed())
            .await
            .expect("no change seen where the link leads now")
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn follows_a_linked_file_when_its_directory_is_made_again() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        std::fs::write(b.join("f"), b"x").unwrap();
        std::os::unix::fs::symlink(b.join("f"), a.join("f")).unwrap();
        let mut w = Watcher::with(&a.join("f"), filter(&[]), None).unwrap();
        let _ = tokio::time::timeout(Duration::from_millis(800), w.changed()).await;
        std::fs::remove_dir_all(&a).unwrap();
        std::fs::create_dir(&a).unwrap();
        // Long enough for a rewatch to look while the link is missing.
        let _ = tokio::time::timeout(Duration::from_millis(1500), w.changed()).await;
        std::os::unix::fs::symlink(b.join("f"), a.join("f")).unwrap();
        while tokio::time::timeout(Duration::from_secs(3), w.changed()).await.is_ok() {}
        std::fs::write(b.join("f"), b"y").unwrap();
        tokio::time::timeout(Duration::from_secs(5), w.changed())
            .await
            .expect("no change seen in the file the link leads to")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rescans_when_it_cannot_watch() {
        let t = tempfile::tempdir().unwrap();
        let mut w = Watcher::with(t.path(), filter(&[]), Some(Duration::from_secs(1))).unwrap();
        assert!(w.notice().is_some_and(|n| n.contains("rescanning every 1s")));
        assert!(w.notice().is_none(), "said twice");
        std::fs::write(t.path().join("new.txt"), b"x").unwrap();
        tokio::time::timeout(Duration::from_secs(5), w.changed())
            .await
            .expect("no change seen")
            .unwrap();
    }

    #[tokio::test]
    async fn a_path_that_cannot_be_watched_is_a_change_not_a_fallback() {
        let t = tempfile::tempdir().unwrap();
        let mut w = Watcher::with(t.path(), filter(&[]), None).unwrap();
        let _ = tokio::time::timeout(Duration::from_millis(800), w.changed()).await;
        w.tx.send(Msg::Failed(
            notify::Error::new(notify::ErrorKind::PathNotFound).add_path(t.path().join("gone")),
        ))
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), w.changed())
            .await
            .expect("the failure was not a change")
            .unwrap();
        assert!(!w.polling);
        assert!(w.notice().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failing_watcher_gives_way_to_rescanning() {
        let t = tempfile::tempdir().unwrap();
        let mut w = Watcher::with(t.path(), filter(&[]), None).unwrap();
        w.tx.send(Msg::Failed(notify::Error::new(notify::ErrorKind::MaxFilesWatch)))
            .unwrap();
        // What happened while it failed is unknown, so it counts as a change.
        tokio::time::timeout(Duration::from_secs(2), w.changed())
            .await
            .expect("the failure was not a change")
            .unwrap();
        assert!(w.notice().is_some_and(|n| n.contains("max_user_watches")));
        w.tx.send(Msg::Failed(notify::Error::generic("again"))).unwrap();
        let quiet = tokio::time::timeout(Duration::from_millis(600), w.changed()).await;
        assert!(quiet.is_err(), "a failure while rescanning counted");
        assert!(w.notice().is_none());
    }
}
