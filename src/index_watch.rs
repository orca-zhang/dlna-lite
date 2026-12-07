use crate::{
    Result,
    catalog::{ChangedPaths, Shares, SqliteCatalog},
};
use notify::{
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode, ModifyKind},
};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{Instant, timeout_at},
};

pub(crate) struct IndexWatch {
    pub(crate) directories: Arc<DirectoryWatches>,
    events: mpsc::Receiver<notify::Result<Event>>,
    overflow: Arc<AtomicBool>,
}

pub(crate) struct DirectoryWatches {
    watcher: Mutex<RecommendedWatcher>,
    warned: AtomicBool,
}

impl DirectoryWatches {
    pub(crate) fn add(&self, path: &Path) {
        let result = self
            .watcher
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .watch(path, RecursiveMode::NonRecursive);
        if let Err(error) = result
            && !matches!(error.kind, notify::ErrorKind::PathNotFound)
            && !self.warned.swap(true, Ordering::Relaxed)
        {
            eprintln!(
                "directory watch registration failed, use the catalog refresh endpoint: {error}"
            );
        }
    }

    pub(crate) fn remove(&self, path: &Path) {
        // inotify may already have dropped the watch when delivering the removal event.
        let _ = self
            .watcher
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .unwatch(path);
    }
}

impl IndexWatch {
    pub(crate) fn open(shares: &Shares, index: Arc<SqliteCatalog>) -> Result<Self> {
        let (send, events) = mpsc::channel(1024);
        let overflow = Arc::new(AtomicBool::new(false));
        let lost = Arc::clone(&overflow);
        let filter = Arc::clone(&index);
        let on_event = move |mut event: notify::Result<Event>| {
            if let Ok(event) = &mut event {
                if matches!(event.kind, EventKind::Access(kind) if !matches!(kind, AccessKind::Close(AccessMode::Write)))
                    && !event.need_rescan()
                {
                    return;
                }
                event.paths.retain(|path| !filter.ignores(path));
                if event.paths.is_empty() && !event.need_rescan() {
                    return;
                }
            }
            if matches!(
                send.try_send(event),
                Err(mpsc::error::TrySendError::Full(_))
            ) {
                lost.store(true, Ordering::Release);
            }
        };
        let mut watcher = RecommendedWatcher::new(
            on_event,
            notify::Config::default().with_follow_symlinks(false),
        )?;
        let mode = if cfg!(target_os = "linux") {
            RecursiveMode::NonRecursive
        } else {
            RecursiveMode::Recursive
        };
        let roots = shares.roots();
        for root in &roots {
            watcher.watch(root, mode)?;
        }
        let directories = Arc::new(DirectoryWatches {
            watcher: Mutex::new(watcher),
            warned: AtomicBool::new(false),
        });
        if cfg!(target_os = "linux") {
            // inotify's recursive registration enumerates the tree. Restore only known directories.
            let mut restored: HashSet<_> = roots.into_iter().collect();
            for path in index.directories()? {
                if path
                    .parent()
                    .is_some_and(|parent| restored.contains(parent))
                    && shares
                        .symlink_metadata(&path)
                        .is_ok_and(|info| info.is_dir())
                {
                    directories.add(&path);
                    restored.insert(path);
                }
            }
        }
        Ok(Self {
            directories,
            events,
            overflow,
        })
    }

    pub(crate) async fn next_batch(&mut self) -> Option<(ChangedPaths, bool)> {
        let first = self.events.recv().await?;
        let mut paths = ChangedPaths::new();
        let mut closed = HashSet::new();
        let mut rescan = merge(&mut paths, &mut closed, first);
        let limit = Instant::now() + Duration::from_secs(1);
        loop {
            // Linux close-write events let a fully settled batch use the shorter window.
            let quiet = Duration::from_millis(if !rescan && paths.len() == closed.len() {
                25
            } else {
                250
            });
            let deadline = limit.min(Instant::now() + quiet);
            match timeout_at(deadline, self.events.recv()).await {
                Ok(Some(event)) => rescan |= merge(&mut paths, &mut closed, event),
                _ => break,
            }
            if Instant::now() >= limit {
                break;
            }
        }
        Some((paths, rescan | self.overflow.swap(false, Ordering::AcqRel)))
    }
}

fn merge(
    paths: &mut ChangedPaths,
    closed: &mut HashSet<PathBuf>,
    event: notify::Result<Event>,
) -> bool {
    let event = match event {
        Ok(event) => event,
        Err(error) => {
            eprintln!("filesystem watch lost events: {error}");
            return true;
        }
    };
    if event.need_rescan() {
        return true;
    }
    let close_write = matches!(
        event.kind,
        EventKind::Access(AccessKind::Close(AccessMode::Write))
    );
    let metadata_only = matches!(event.kind, EventKind::Modify(ModifyKind::Metadata(_)));
    let subtree = match event.kind {
        EventKind::Modify(kind) => !matches!(kind, ModifyKind::Data(_) | ModifyKind::Metadata(_)),
        EventKind::Access(_) => false,
        _ => true,
    };
    for path in event.paths {
        if close_write {
            closed.insert(path.clone());
        } else if !metadata_only {
            closed.remove(&path);
        }
        *paths.entry(path).or_insert(false) |= subtree;
    }
    false
}

#[test]
fn close_write_stays_set_for_metadata_and_resets_for_writes() {
    use notify::event::{CreateKind, DataChange, MetadataKind};

    let mut paths = ChangedPaths::new();
    let mut closed = HashSet::new();
    let create = EventKind::Create(CreateKind::File);
    let write = EventKind::Modify(ModifyKind::Data(DataChange::Content));
    let attributes = EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime));
    let close = EventKind::Access(AccessKind::Close(AccessMode::Write));
    for (kind, path, settled) in [
        (create, "a.jpg", false),
        (close, "a.jpg", true),
        (attributes, "a.jpg", true),
        (create, "b.jpg", false),
        (attributes, "b.jpg", false),
        (close, "b.jpg", true),
        (write, "a.jpg", false),
        (close, "a.jpg", true),
    ] {
        let event = Event::new(kind).add_path(path.into());
        assert!(!merge(&mut paths, &mut closed, Ok(event)));
        assert_eq!(paths.len() == closed.len(), settled, "{kind:?}: {path}");
    }
    assert_eq!(paths.len(), 2);
    assert!(paths[Path::new("a.jpg")]);
}
