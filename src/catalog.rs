use crate::{Media, Result, index_watch::DirectoryWatches, metadata};
use cap_std::{
    ambient_authority,
    fs::{Dir, Metadata, OpenOptions, ReadDir},
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    fs, io,
    path::{Component, Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub media: Media,
    pub path: PathBuf,
}

/// Return a consistent snapshot and stable positive object IDs. Paths are checked by the server.
pub trait Catalog: Send + Sync + 'static {
    fn snapshot(&self) -> Result<Vec<Entry>>;

    /// A change token that remains stable between committed updates, if available.
    fn revision(&self) -> Result<Option<i64>> {
        Ok(None)
    }
}

pub struct SqliteCatalog {
    db: Mutex<Connection>,
    details: bool,
    ignored_paths: Vec<PathBuf>,
}

#[derive(Default)]
pub(crate) struct IndexUpdate {
    pub(crate) upsert: Vec<Entry>,
    pub(crate) remove: Vec<i64>,
}

/// True means the changed path can denote a subtree, for example a directory rename.
pub(crate) type ChangedPaths = BTreeMap<PathBuf, bool>;

impl SqliteCatalog {
    /// Use `None` when another application supplies rows to the media table.
    pub fn open(path: &Path, scan_roots: Option<Vec<PathBuf>>) -> Result<Self> {
        let mut db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS media (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL UNIQUE,
                title TEXT NOT NULL,
                mime TEXT NOT NULL,
                size INTEGER NOT NULL CHECK (size >= 0),
                modified_unix INTEGER NOT NULL
            );",
        )?;
        let has_column = |name| {
            tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('media') WHERE name=?1)",
                [name],
                |row| row.get::<_, bool>(0),
            )
        };
        let mut details = has_column("details")?;
        if scan_roots.is_some() {
            if !details {
                tx.execute_batch("ALTER TABLE media ADD COLUMN details TEXT")?;
                details = true;
            }
            if !has_column("probe_stamp")? {
                tx.execute_batch("ALTER TABLE media ADD COLUMN probe_stamp TEXT")?;
            }
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS catalog_state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS catalog_directories (path TEXT PRIMARY KEY NOT NULL);",
            )?;
            // ponytail: re-probe old WebM rows during reconciliation. Keep the completed
            // scan marker so media I/O waits for a file event or a requested refresh.
            if tx.execute(
                "INSERT OR IGNORE INTO catalog_state VALUES ('ebml_doc_type', '1')",
                [],
            )? == 1
            {
                tx.execute("UPDATE media SET probe_stamp=NULL WHERE mime IN ('video/webm','audio/webm') AND probe_stamp IS NOT NULL", [])?;
            }
        }
        tx.commit()?;
        let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        let mut ignored_paths = vec![path.clone()];
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            ignored_paths.push(name.into());
        }
        Ok(Self {
            db: Mutex::new(db),
            details,
            ignored_paths,
        })
    }

    pub(crate) fn ignores(&self, path: &Path) -> bool {
        self.ignored_paths.iter().any(|other| path == other)
    }

    pub(crate) fn needs_scan(&self, shares: &Shares) -> Result<bool> {
        let db = self.db.lock().map_err(|_| "SQLite lock poisoned")?;
        let completed: Option<String> = db
            .query_row(
                "SELECT value FROM catalog_state WHERE key='completed_scan'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(completed.as_deref() != Some(&scan_identity(shares)?))
    }

    pub(crate) fn directories(&self) -> Result<Vec<PathBuf>> {
        let db = self.db.lock().map_err(|_| "SQLite lock poisoned")?;
        let mut query = db.prepare("SELECT path FROM catalog_directories ORDER BY path")?;
        Ok(query
            .query_map([], directory_path)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn reconcile(
        &self,
        shares: &Shares,
        changes: Option<&ChangedPaths>,
        files_per_second: u32,
        watches: Option<&DirectoryWatches>,
        mut stopped: impl FnMut() -> bool,
    ) -> Result<IndexUpdate> {
        let mut db = self.db.lock().map_err(|_| "SQLite lock poisoned")?;
        let tx = db.transaction()?;
        let mut unseen = HashSet::new();
        let mut old_directories = BTreeSet::new();
        let mut todo = VecDeque::new();
        let mut delta = IndexUpdate::default();
        if let Some(changes) = changes {
            let mut lookup = tx.prepare(
                "SELECT id FROM media
                 WHERE path=?1 OR (path>=?2 AND path<?3)",
            )?;
            let mut dirs = tx.prepare(
                "SELECT path FROM catalog_directories WHERE path=?1 OR (path>=?2 AND path<?3)",
            )?;
            for (path, subtree) in changes {
                if !shares.contains(path)
                    || self.ignores(path)
                    || path
                        .ancestors()
                        .skip(1)
                        .any(|parent| changes.get(parent) == Some(&true))
                {
                    continue;
                }
                let Some(name) = path.to_str() else {
                    continue;
                };
                let (low, high) = subtree.then(|| path_range(name)).unwrap_or_default();
                for row in lookup.query_map(params![name, low, high], |row| row.get::<_, i64>(0))? {
                    unseen.insert(row?);
                }
                if cfg!(target_os = "linux") {
                    for row in dirs.query_map(params![name, low, high], directory_path)? {
                        old_directories.insert(row?);
                    }
                }
                todo.push_back((path.clone(), *subtree));
            }
        } else {
            let mut all = tx.prepare("SELECT id FROM media")?;
            for row in all.query_map([], |row| row.get::<_, i64>(0))? {
                unseen.insert(row?);
            }
            if cfg!(target_os = "linux") {
                let mut dirs = tx.prepare("SELECT path FROM catalog_directories")?;
                for row in dirs.query_map([], directory_path)? {
                    old_directories.insert(row?);
                }
            }
            todo.extend(shares.roots().into_iter().map(|root| (root, true)));
        }

        {
            let mut lookup = tx.prepare("SELECT id,probe_stamp FROM media WHERE path=?1")?;
            let look_up_old_rows = changes.is_some() || !unseen.is_empty();
            let mut insert = tx.prepare(
                "INSERT INTO media (path,title,mime,size,modified_unix,details,probe_stamp) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            )?;
            let mut update = tx.prepare(
                "UPDATE media SET title=?2,mime=?3,size=?4,modified_unix=?5,details=?6,probe_stamp=?7
                 WHERE path=?1 AND (title,mime,size,modified_unix,details,probe_stamp) IS NOT (?2,?3,?4,?5,?6,?7)",
            )?;
            let mut add_dir =
                tx.prepare("INSERT OR IGNORE INTO catalog_directories VALUES (?1)")?;
            let mut rate = ScanRate::new(if changes.is_none() {
                files_per_second
            } else {
                0
            });
            // ponytail: keep old IDs for deletion and look up stamps by path. A SQL
            // temp table can hold the unmatched IDs if they ever outgrow RAM.
            let mut reading: Option<(PathBuf, ReadDir)> = None;
            loop {
                if stopped() {
                    return Err(io::Error::from(io::ErrorKind::Interrupted).into());
                }
                let (path, descend, entry) = if let Some((parent, entries)) = &mut reading {
                    let Some(entry) = entries.next().transpose()? else {
                        reading = None;
                        continue;
                    };
                    (parent.join(entry.file_name()), true, Some(entry))
                } else if let Some((path, descend)) = todo.pop_front() {
                    (path, descend, None)
                } else {
                    break;
                };
                if self.ignores(&path) {
                    continue;
                }
                let Some(name) = path.to_str() else {
                    continue;
                };
                let entry_type = match &entry {
                    Some(entry) => entry.file_type().map(|kind| (kind, None)),
                    None => shares
                        .symlink_metadata(&path)
                        .map(|info| (info.file_type(), Some(info))),
                };
                let (kind, info) = match entry_type {
                    Ok(known) => known,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                };
                if kind.is_dir() {
                    if entry.is_some() {
                        todo.push_back((path, true));
                        continue;
                    }
                    let new_directory = cfg!(target_os = "linux") && !old_directories.remove(&path);
                    if new_directory {
                        add_dir.execute([name])?;
                    }
                    if descend || new_directory {
                        if let Some(watches) = watches.filter(|_| cfg!(target_os = "linux")) {
                            watches.add(&path);
                        }
                        match shares.children(&path) {
                            Ok(children) => reading = Some((path, children)),
                            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                            Err(error) => return Err(error.into()),
                        }
                    }
                    continue;
                }
                if !kind.is_file() {
                    continue;
                }
                rate.take();
                let previous = if look_up_old_rows {
                    lookup
                        .query_row([name], |row| {
                            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
                        })
                        .optional()?
                } else {
                    None
                };
                if let Some((id, _)) = &previous {
                    unseen.remove(id);
                }
                let force_probe = changes.is_some_and(|changed| changed.contains_key(&path));
                if !force_probe && let Some((_, Some(stored))) = &previous {
                    let current = match entry {
                        Some(entry) => entry.metadata(),
                        None => Ok(info.expect("metadata for an explicit path")),
                    };
                    let current = match current {
                        Ok(info) => info,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            delta.remove.extend(previous.map(|(id, _)| id));
                            continue;
                        }
                        Err(error) => return Err(error.into()),
                    };
                    if current.is_file()
                        && *stored == file_stamp(current.modified()?.into_std(), current.len())
                    {
                        continue;
                    }
                }
                let (mut file, opened) = match shares.open_media(&path) {
                    Ok(opened) => opened,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        delta.remove.extend(previous.map(|(id, _)| id));
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                let modified = opened.modified()?;
                let size = opened.len();
                let Some(mut media) = metadata::inspect(&mut file, &path, size, modified)? else {
                    delta.remove.extend(previous.map(|(id, _)| id));
                    continue;
                };
                let after = file.metadata()?;
                if after.modified()? != modified || after.len() != size {
                    if changes.is_none() {
                        // The watch is already active and will deliver writes during a full scan.
                        continue;
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "media changed while being indexed",
                    )
                    .into());
                }
                let details = serde_json::to_string(&media.details)?;
                let size = i64::try_from(media.size)?;
                let stamp = file_stamp(modified, media.size);
                let values = params![
                    name,
                    media.title,
                    media.mime,
                    size,
                    media.modified_unix,
                    details,
                    stamp
                ];
                media.id = if let Some((id, _)) = previous {
                    if update.execute(values)? == 0 {
                        continue;
                    }
                    id
                } else {
                    insert.execute(values)?;
                    tx.last_insert_rowid()
                };
                delta.upsert.push(Entry { path, media });
            }
            delta.remove.extend(unseen);
            let mut delete = tx.prepare("DELETE FROM media WHERE id=?1")?;
            for id in &delta.remove {
                delete.execute([id])?;
            }
            let mut delete_dir = tx.prepare("DELETE FROM catalog_directories WHERE path=?1")?;
            for path in &old_directories {
                delete_dir.execute([path.to_str().expect("SQLite directory path is UTF-8")])?;
            }
        }
        if changes.is_none() {
            tx.execute(
                "INSERT INTO catalog_state VALUES ('completed_scan',?1)
                         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [scan_identity(shares)?],
            )?;
        }
        if stopped() {
            return Err(io::Error::from(io::ErrorKind::Interrupted).into());
        }
        tx.commit()?;
        if let Some(watches) = watches {
            for path in old_directories {
                watches.remove(&path);
            }
        }
        Ok(delta)
    }
}

impl Catalog for SqliteCatalog {
    fn snapshot(&self) -> Result<Vec<Entry>> {
        let db = self.db.lock().map_err(|_| "SQLite lock poisoned")?;
        let details = if self.details { "details" } else { "NULL" };
        let mut query = db.prepare(&format!(
            "SELECT id,path,title,mime,size,modified_unix,{details} FROM media ORDER BY id"
        ))?;
        Ok(query
            .query_map([], decode_entry)?
            .collect::<std::result::Result<Vec<_>, _>>()?)
    }

    fn revision(&self) -> Result<Option<i64>> {
        let db = self.db.lock().map_err(|_| "SQLite lock poisoned")?;
        Ok(Some(
            db.query_row("PRAGMA data_version", [], |row| row.get(0))?,
        ))
    }
}

fn decode_entry(row: &Row<'_>) -> rusqlite::Result<Entry> {
    let details: Option<String> = row.get(6)?;
    let details = details
        .map(|json| serde_json::from_str(&json))
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?
        .unwrap_or_default();
    Ok(Entry {
        path: PathBuf::from(row.get::<_, String>(1)?),
        media: Media {
            id: row.get(0)?,
            title: row.get(2)?,
            mime: row.get(3)?,
            modified_unix: row.get(5)?,
            details,
            size: u64::try_from(row.get::<_, i64>(4)?).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    4,
                    rusqlite::types::Type::Integer,
                    Box::new(error),
                )
            })?,
        },
    })
}

fn directory_path(row: &Row<'_>) -> rusqlite::Result<PathBuf> {
    row.get::<_, String>(0).map(PathBuf::from)
}

fn scan_identity(shares: &Shares) -> Result<String> {
    Ok(serde_json::to_string(&(
        if cfg!(target_os = "linux") { 2 } else { 1 },
        metadata::DETECTOR_VERSION,
        shares.roots(),
    ))?)
}

fn file_stamp(modified: SystemTime, size: u64) -> String {
    let nanos = modified.duration_since(UNIX_EPOCH).map_or_else(
        |e| -(e.duration().as_nanos() as i128),
        |t| t.as_nanos() as i128,
    );
    format!("{}:{nanos}:{size}", metadata::DETECTOR_VERSION)
}

fn path_range(name: &str) -> (String, String) {
    let root = name.trim_end_matches(std::path::MAIN_SEPARATOR);
    let sep = std::path::MAIN_SEPARATOR;
    let upper = char::from_u32(sep as u32 + 1).expect("ASCII separator");
    (format!("{root}{sep}"), format!("{root}{upper}"))
}

struct ScanRate {
    interval: Duration,
    next: Instant,
}

impl ScanRate {
    fn new(files_per_second: u32) -> Self {
        let interval = if files_per_second == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(1.0 / f64::from(files_per_second))
        };
        Self {
            interval,
            next: Instant::now(),
        }
    }

    fn take(&mut self) {
        if self.interval.is_zero() {
            return;
        }
        let delay = self.next.saturating_duration_since(Instant::now());
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        self.next = Instant::now() + self.interval;
    }
}

pub(crate) fn media_mime(mime: &str) -> bool {
    mime.split_once('/').is_some_and(|(kind, subtype)| {
        matches!(kind, "image" | "audio" | "video")
            && !subtype.is_empty()
            && subtype
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_'))
    })
}

pub(crate) struct Shares(Vec<(PathBuf, Dir)>);

impl Shares {
    pub(crate) fn open(paths: &[PathBuf]) -> Result<Self> {
        let mut paths = paths
            .iter()
            .map(|path| path.canonicalize())
            .collect::<io::Result<Vec<_>>>()?;
        paths.sort();
        let mut roots: Vec<(PathBuf, Dir)> = Vec::new();
        for path in paths {
            if roots.iter().any(|(root, _)| path.starts_with(root)) {
                continue;
            }
            let handle = Dir::open_ambient_dir(&path, ambient_authority())?;
            roots.push((path, handle));
        }
        Ok(Self(roots))
    }

    pub(crate) fn roots(&self) -> Vec<PathBuf> {
        self.0.iter().map(|(path, _)| path.clone()).collect()
    }
    pub(crate) fn contains(&self, path: &Path) -> bool {
        self.relative(path).is_ok()
    }

    pub(crate) fn symlink_metadata(&self, path: &Path) -> io::Result<Metadata> {
        let (dir, relative) = self.relative(path)?;
        if relative.as_os_str().is_empty() {
            return dir.dir_metadata();
        }
        // File events can name a descendant of a directory that was replaced by a link.
        let mut prefix = PathBuf::new();
        let mut components = relative.components();
        components.next_back();
        for component in components {
            prefix.push(component);
            if !dir.symlink_metadata(&prefix)?.is_dir() {
                return Err(io::ErrorKind::NotFound.into());
            }
        }
        dir.symlink_metadata(relative)
    }

    pub(crate) fn children(&self, path: &Path) -> io::Result<ReadDir> {
        let (dir, relative) = self.relative(path)?;
        if relative.as_os_str().is_empty() {
            dir.entries()
        } else {
            dir.read_dir(relative)
        }
    }

    pub(crate) fn canonical_media(&self, path: &Path) -> io::Result<PathBuf> {
        if !path.is_absolute() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let canonical = path.canonicalize()?;
        let (dir, relative) = self.relative(&canonical)?;
        if !dir.metadata(relative)?.is_file() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(canonical)
    }

    pub(crate) fn open_media(&self, path: &Path) -> io::Result<(fs::File, fs::Metadata)> {
        let (dir, relative) = self.relative(path)?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = dir.open_with(relative, &options)?.into_std();
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok((file, metadata))
    }

    fn relative<'a>(&self, path: &'a Path) -> io::Result<(&Dir, &'a Path)> {
        self.0
            .iter()
            .find_map(|(root, dir)| {
                let relative = path.strip_prefix(root).ok()?;
                relative
                    .components()
                    .all(|component| matches!(component, Component::Normal(_)))
                    .then_some((dir, relative))
            })
            .ok_or_else(|| io::ErrorKind::PermissionDenied.into())
    }
}

#[cfg(any(unix, windows))]
#[test]
fn index_skips_a_cycle_and_events_below_a_symlink() -> Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::symlink as symlink_dir;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_dir;

    let root = std::env::temp_dir().join(format!("dlna-index-{}", uuid::Uuid::new_v4()));
    let result = (|| -> Result<_> {
        let photos = root.join("photos");
        fs::create_dir_all(&photos)?;
        let file = photos.join("sample.png");
        fs::write(&file, b"\x89PNG\r\n\x1a\n")?;
        let link = symlink_dir("..", photos.join("back"));
        #[cfg(windows)]
        if link.as_ref().err().and_then(io::Error::raw_os_error) == Some(1314) {
            return Ok(None);
        }
        link?;
        let shares = Shares::open(std::slice::from_ref(&root))?;
        let index = SqliteCatalog::open(Path::new(":memory:"), Some(shares.roots()))?;
        let before = index.reconcile(&shares, None, 0, None, || false)?;
        let alias = shares.roots()[0].join("photos/back/photos/sample.png");
        let paths = ChangedPaths::from([(alias, false)]);
        let event = index.reconcile(&shares, Some(&paths), 0, None, || false)?;
        let after = index.reconcile(&shares, None, 0, None, || false)?;
        Ok(Some((before, event, after, index.snapshot()?)))
    })();
    fs::remove_dir_all(root)?;
    if let Some((before, event, after, rows)) = result? {
        assert_eq!(before.upsert.len(), 1);
        assert!(event.upsert.is_empty() && event.remove.is_empty());
        assert!(after.upsert.is_empty() && after.remove.is_empty());
        assert_eq!(rows, before.upsert);
    }
    Ok(())
}

#[cfg(feature = "postgres")]
pub struct PostgresCatalog {
    config: postgres::Config,
    tls: postgres_native_tls::MakeTlsConnector,
}

#[cfg(feature = "postgres")]
impl PostgresCatalog {
    /// The configured database account only needs SELECT on the dlna_media view.
    pub fn connect(dsn: &str, ca_file: Option<&Path>) -> Result<Self> {
        use postgres::config::SslMode;
        let mut config: postgres::Config = dsn
            .parse()
            .map_err(|_| "invalid PostgreSQL connection string")?;
        config.ssl_mode(SslMode::Require);
        config.connect_timeout(Duration::from_secs(5));
        config.options("-c statement_timeout=5000");
        let mut tls = native_tls::TlsConnector::builder();
        if let Some(path) = ca_file {
            tls.add_root_certificate(native_tls::Certificate::from_pem(&fs::read(path)?)?);
        }
        Ok(Self {
            config,
            tls: postgres_native_tls::MakeTlsConnector::new(tls.build()?),
        })
    }
}

#[cfg(feature = "postgres")]
impl Catalog for PostgresCatalog {
    fn snapshot(&self) -> Result<Vec<Entry>> {
        // ponytail: connect per snapshot. Add a pool if frequent refreshes make handshakes expensive.
        let mut client = self.config.connect(self.tls.clone())?;
        let rows = client.query(
            "SELECT id::bigint, path::text, title::text, mime::text, size::bigint, modified_unix::bigint FROM dlna_media ORDER BY id", &[],
        )?;
        rows.into_iter()
            .map(|row| {
                Ok(Entry {
                    path: PathBuf::from(row.try_get::<_, String>(1)?),
                    media: Media {
                        id: row.try_get(0)?,
                        title: row.try_get(2)?,
                        mime: row.try_get(3)?,
                        size: u64::try_from(row.try_get::<_, i64>(4)?)?,
                        modified_unix: row.try_get(5)?,
                        details: Default::default(),
                    },
                })
            })
            .collect()
    }
}
