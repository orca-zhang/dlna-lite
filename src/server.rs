use crate::{
    Result,
    catalog::{Catalog, ChangedPaths, Entry, Shares, SqliteCatalog, media_mime},
    config::{Auth, Config, Database, Icon, secret},
    discovery::Discovery,
    eventing::Eventing,
    index_watch::{DirectoryWatches, IndexWatch},
    protocol::{self, Call, Protocol, Service},
};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::{net::TcpListener, sync::watch, time::MissedTickBehavior};
use tokio_util::io::ReaderStream;

#[cfg(target_os = "linux")]
mod sendfile;
#[cfg(target_os = "linux")]
use sendfile::HttpPeer;
#[cfg(not(target_os = "linux"))]
type HttpPeer = std::net::SocketAddr;

const MAX_SOAP_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Change {
    pub revision: u32,
    pub media_count: usize,
}

/// Observers see published snapshots. A slow observer can skip intermediate revisions.
pub type Observer = Box<dyn Fn(Change) + Send + Sync + 'static>;

struct Snapshot {
    change: Change,
    protocol: Protocol,
    external_revision: Option<i64>,
}

enum CatalogMode {
    Managed(Arc<SqliteCatalog>),
    External(Arc<dyn Catalog>),
}

impl CatalogMode {
    fn catalog(&self) -> &dyn Catalog {
        match self {
            Self::Managed(catalog) => catalog.as_ref(),
            Self::External(catalog) => catalog.as_ref(),
        }
    }
}

struct Credentials {
    admin: Option<String>,
    media: Option<String>,
}

impl Credentials {
    fn load(auth: &Auth) -> Result<Self> {
        let admin = auth.admin_token_env.as_deref().map(secret).transpose()?;
        if admin
            .as_ref()
            .is_some_and(|value| value.len() < 24 || !value.bytes().all(|b| b.is_ascii_graphic()))
        {
            return Err(
                "admin token must have at least 24 printable ASCII characters without spaces"
                    .into(),
            );
        }
        let media = match (&auth.media_user, &auth.media_password_env) {
            (None, None) => None,
            (Some(user), Some(env)) if !user.is_empty() && !user.contains([':', '\r', '\n']) => {
                let password = secret(env)?;
                Some(STANDARD.encode(format!("{user}:{password}")))
            }
            _ => return Err("set both auth.media_user and auth.media_password_env".into()),
        };
        Ok(Self { admin, media })
    }
}

struct DeviceIcon {
    mime: &'static str,
    body: Bytes,
    description: String,
}

impl DeviceIcon {
    fn load(icon: &Icon) -> Result<Self> {
        use std::io::Read;
        if icon.width == 0 || icon.height == 0 || icon.depth == 0 {
            return Err("invalid device icon dimensions".into());
        }
        let mut data = Vec::new();
        std::fs::File::open(&icon.path)?
            .take(1024 * 1024 + 1)
            .read_to_end(&mut data)?;
        if data.len() > 1024 * 1024 {
            return Err("device icon exceeds 1 MiB".into());
        }
        let mime = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png"
        } else if data.starts_with(b"\xff\xd8\xff") {
            "image/jpeg"
        } else {
            return Err("device icon must be PNG or JPEG".into());
        };
        let description = format!(
            "<iconList><icon><mimetype>{mime}</mimetype><width>{}</width><height>{}</height><depth>{}</depth><url>/icon</url></icon></iconList>",
            icon.width, icon.height, icon.depth
        );
        Ok(Self {
            mime,
            body: Bytes::from(data),
            description,
        })
    }
}

struct App {
    origin: String,
    device_xml: String,
    icon: Option<DeviceIcon>,
    shares: Shares,
    catalog: CatalogMode,
    refreshing: Mutex<()>,
    snapshot: Mutex<Snapshot>,
    entries: RwLock<BTreeMap<i64, Entry>>,
    changes: watch::Sender<Change>,
    credentials: Credentials,
    events: Eventing,
    directory_watches: Option<Arc<DirectoryWatches>>,
    scan_files_per_second: u32,
    stopping: AtomicBool,
}

impl App {
    fn refresh(&self, force: bool) -> Result<Change> {
        let _exclusive = self
            .refreshing
            .lock()
            .map_err(|_| "refresh lock poisoned")?;
        let revision = self.catalog.catalog().revision()?;
        if !force && revision.is_some() {
            let snapshot = self.snapshot.lock().map_err(|_| "snapshot lock poisoned")?;
            if snapshot.external_revision == revision {
                return Ok(snapshot.change);
            }
        }
        let entries = self.read_entries()?;
        let mut snapshot = self.snapshot.lock().map_err(|_| "snapshot lock poisoned")?;
        let change = self.replace_entries(&mut snapshot, entries)?;
        snapshot.external_revision = revision;
        Ok(change)
    }

    fn read_entries(&self) -> Result<BTreeMap<i64, Entry>> {
        let mut entries = BTreeMap::new();
        for mut entry in self.catalog.catalog().snapshot()? {
            if entry.media.id <= 0 {
                return Err("database returned a non-positive media ID".into());
            }
            if !media_mime(&entry.media.mime) {
                continue;
            }
            if matches!(self.catalog, CatalogMode::Managed(_)) {
                // Managed rows were inspected at ingestion. Playback opens them through Shares.
                if !self.shares.contains(&entry.path) {
                    continue;
                }
            } else {
                let Ok(path) = self.shares.canonical_media(&entry.path) else {
                    continue;
                };
                entry.path = path;
            }
            if entries.insert(entry.media.id, entry).is_some() {
                return Err("database returned duplicate media IDs".into());
            }
        }

        Ok(entries)
    }

    fn replace_entries(
        &self,
        snapshot: &mut Snapshot,
        entries: BTreeMap<i64, Entry>,
    ) -> Result<Change> {
        if entries
            == *self
                .entries
                .read()
                .map_err(|_| "media index lock poisoned")?
        {
            return Ok(snapshot.change);
        }
        let change = Change {
            revision: snapshot.change.revision.wrapping_add(1),
            media_count: entries.len(),
        };
        let media = entries.values().map(|entry| entry.media.clone()).collect();
        snapshot.protocol.call(Call::Load {
            revision: change.revision,
            media,
        });
        // Keep the path lock separate so playback can continue during catalog or SOAP work.
        let previous = std::mem::replace(
            &mut *self
                .entries
                .write()
                .map_err(|_| "media index lock poisoned")?,
            entries,
        );
        drop(previous);
        snapshot.change = change;
        self.changes.send_replace(change);
        Ok(change)
    }

    fn index(&self, index: &SqliteCatalog, paths: Option<&ChangedPaths>) -> Result<Change> {
        let _exclusive = self
            .refreshing
            .lock()
            .map_err(|_| "refresh lock poisoned")?;
        let delta = index.reconcile(
            &self.shares,
            paths,
            self.scan_files_per_second,
            self.directory_watches.as_deref(),
            || self.stopping.load(Ordering::Relaxed),
        )?;
        let mut snapshot = self.snapshot.lock().map_err(|_| "snapshot lock poisoned")?;
        if delta.upsert.is_empty() && delta.remove.is_empty() {
            return Ok(snapshot.change);
        }
        let revision = snapshot.change.revision.wrapping_add(1);
        let upsert = delta
            .upsert
            .iter()
            .map(|entry| entry.media.clone())
            .collect();
        snapshot.protocol.call(Call::Patch {
            revision,
            upsert,
            remove: delta.remove.clone(),
        });
        let media_count = {
            let mut entries = self
                .entries
                .write()
                .map_err(|_| "media index lock poisoned")?;
            for id in delta.remove {
                entries.remove(&id);
            }
            entries.extend(
                delta
                    .upsert
                    .into_iter()
                    .map(|entry| (entry.media.id, entry)),
            );
            entries.len()
        };
        let change = Change {
            revision,
            media_count,
        };
        snapshot.change = change;
        self.changes.send_replace(change);
        Ok(change)
    }
}

/// Run an HTTP/SSDP host with an optional injected database adapter and catalog observers.
pub async fn serve(
    config: Config,
    catalog: Option<Arc<dyn Catalog>>,
    observers: Vec<Observer>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    serve_with_ready(config, catalog, observers, shutdown, |_| {}).await
}

pub(crate) async fn serve_with_ready(
    config: Config,
    catalog: Option<Arc<dyn Catalog>>,
    observers: Vec<Observer>,
    shutdown: impl Future<Output = ()> + Send + 'static,
    ready: impl FnOnce(u16),
) -> Result<()> {
    if config.device.name.trim().is_empty() || config.device.name.len() > 128 {
        return Err("device.name must contain 1 to 128 bytes".into());
    }
    if config.library.roots.is_empty() {
        return Err("configure at least one library.roots entry".into());
    }
    let shares = Shares::open(&config.library.roots)?;
    let catalog = match catalog {
        Some(catalog) => CatalogMode::External(catalog),
        None => open_catalog(&config.database, &shares)?,
    };
    let uuid = config.device.identity()?;
    let icon = config
        .device
        .icon
        .as_ref()
        .map(DeviceIcon::load)
        .transpose()?;
    let device_xml = protocol::device_xml(
        &config.device.name,
        &uuid.to_string(),
        icon.as_ref().map_or("", |icon| &icon.description),
    );
    let credentials = Credentials::load(&config.auth)?;
    let ip = config.server.address()?;
    let listener = TcpListener::bind(config.server.bind).await?;
    let port = listener.local_addr()?.port();
    let origin = format!("http://{ip}:{port}");
    let discovery = config
        .server
        .ssdp
        .then(|| Discovery::bind(ip, uuid, &origin))
        .transpose()?;
    let change = Change {
        revision: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as u32,
        media_count: 0,
    };
    let mut protocol = Protocol::default();
    protocol.call(Call::Load {
        revision: change.revision,
        media: Vec::new(),
    });
    let (changes, event_changes) = watch::channel(change);
    let registered_watch = match &catalog {
        CatalogMode::Managed(index) => match IndexWatch::open(&shares, Arc::clone(index)) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                eprintln!(
                    "filesystem watch could not start, use the catalog refresh endpoint: {error}"
                );
                None
            }
        },
        CatalogMode::External(_) => None,
    };
    let app = Arc::new(App {
        origin,
        device_xml,
        icon,
        shares,
        catalog,
        refreshing: Mutex::new(()),
        snapshot: Mutex::new(Snapshot {
            change,
            protocol,
            external_revision: None,
        }),
        entries: RwLock::new(BTreeMap::new()),
        changes,
        credentials,
        events: Eventing::new(event_changes)?,
        directory_watches: registered_watch
            .as_ref()
            .map(|watch| Arc::clone(&watch.directories)),
        scan_files_per_second: config.library.scan_files_per_second,
        stopping: AtomicBool::new(false),
    });
    refresh(Arc::clone(&app), true).await?;
    let (stopping, stopped) = watch::channel(false);
    let watcher = match &app.catalog {
        CatalogMode::Managed(index) => {
            let initial = index.needs_scan(&app.shares)?;
            tokio::spawn(watch_catalog(
                Arc::clone(&app),
                Arc::clone(index),
                registered_watch,
                initial,
                stopped.clone(),
            ))
        }
        CatalogMode::External(_) => tokio::spawn(poll_catalog(
            Arc::clone(&app),
            config.library.interval(),
            stopped.clone(),
        )),
    };
    let hooks: Vec<_> = observers
        .into_iter()
        .map(|observer| {
            let changes = app.changes.subscribe();
            let stopped = stopped.clone();
            tokio::spawn(observe(Arc::from(observer), changes, stopped))
        })
        .collect();
    let discovery = discovery.map(|discovery| {
        let stopped = stopped.clone();
        tokio::spawn(async move {
            let result = discovery.run(stopped).await;
            if let Err(error) = &result {
                eprintln!("SSDP stopped: {error}");
            }
            result
        })
    });

    println!("dlna-lite listening at {} (native engine)", app.origin);
    let signal = stopping.clone();
    let shutting_down = Arc::clone(&app);
    #[cfg(target_os = "linux")]
    let listener = sendfile::FileListener::new(listener);
    let http = axum::serve(
        listener,
        router(Arc::clone(&app)).into_make_service_with_connect_info::<HttpPeer>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.await;
        shutting_down.stopping.store(true, Ordering::Relaxed);
        signal.send_replace(true);
    });
    ready(port);
    let outcome = http.await;
    app.stopping.store(true, Ordering::Relaxed);
    stopping.send_replace(true);
    app.events.clear();
    watcher.abort();
    for hook in hooks {
        hook.abort();
    }
    if let Some(discovery) = discovery {
        discovery.await??;
    }
    Ok(outcome?)
}

fn open_catalog(database: &Database, shares: &Shares) -> Result<CatalogMode> {
    match database {
        Database::Sqlite { path, scan: true } => Ok(CatalogMode::Managed(Arc::new(
            SqliteCatalog::open(path, Some(shares.roots()))?,
        ))),
        Database::Sqlite { path, scan: false } => Ok(CatalogMode::External(Arc::new(
            SqliteCatalog::open(path, None)?,
        ))),
        #[cfg(feature = "postgres")]
        Database::Postgres { dsn_env, ca_file } => Ok(CatalogMode::External(Arc::new(
            crate::catalog::PostgresCatalog::connect(&secret(dsn_env)?, ca_file.as_deref())?,
        ))),
        #[cfg(not(feature = "postgres"))]
        Database::Postgres { .. } => {
            Err("rebuild with the postgres feature for database.kind=postgres".into())
        }
    }
}

async fn refresh(app: Arc<App>, force: bool) -> Result<Change> {
    tokio::task::spawn_blocking(move || app.refresh(force)).await?
}

async fn poll_catalog(app: Arc<App>, every: std::time::Duration, mut stop: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            _ = interval.tick() => if let Err(error) = refresh(Arc::clone(&app), false).await { eprintln!("catalog refresh failed: {error}"); },
        }
    }
}

async fn apply_index(
    app: Arc<App>,
    index: Arc<SqliteCatalog>,
    paths: Option<Arc<ChangedPaths>>,
) -> Result<Change> {
    tokio::task::spawn_blocking(move || app.index(&index, paths.as_deref())).await?
}

async fn watch_catalog(
    app: Arc<App>,
    index: Arc<SqliteCatalog>,
    mut watcher: Option<IndexWatch>,
    mut full: bool,
    mut stop: watch::Receiver<bool>,
) {
    let mut changes = None;
    loop {
        if full || changes.is_some() {
            let paths = if full { None } else { changes.take() };
            let result = apply_index(Arc::clone(&app), Arc::clone(&index), paths.clone()).await;
            let result = match result {
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::WouldBlock) =>
                {
                    tokio::select! {
                        _ = stop.changed() => return,
                        _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {},
                    }
                    apply_index(Arc::clone(&app), Arc::clone(&index), paths).await
                }
                result => result,
            };
            full = result.is_err();
            if let Err(error) = result
                && !*stop.borrow()
            {
                eprintln!("catalog indexing failed: {error}");
            }
        }
        let Some(watcher) = &mut watcher else {
            return;
        };
        let batch = tokio::select! {
            _ = stop.changed() => return,
            batch = watcher.next_batch() => batch,
        };
        let Some((paths, overflowed)) = batch else {
            return;
        };
        full |= overflowed;
        changes = Some(Arc::new(paths));
    }
}

async fn observe(
    observer: Arc<dyn Fn(Change) + Send + Sync>,
    mut changes: watch::Receiver<Change>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        let change = *changes.borrow_and_update();
        let callback = Arc::clone(&observer);
        if tokio::task::spawn_blocking(move || callback(change))
            .await
            .is_err()
        {
            return;
        }
        tokio::select! {
            _ = stop.changed() => return,
            changed = changes.changed() => if changed.is_err() { return; },
        }
    }
}

fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/device.xml", get(device))
        .route("/upnp/device.xml", get(device))
        .route(
            "/ContentDirectory.xml",
            get(|| async { xml_response(200, protocol::scpd(Service::ContentDirectory)) }),
        )
        .route(
            "/ConnectionManager.xml",
            get(|| async { xml_response(200, protocol::scpd(Service::ConnectionManager)) }),
        )
        .route("/icon", get(icon))
        .route("/upnp/control/{service}", post(control).fallback(event))
        .route("/upnp/event/{service}", any(event))
        .route("/media/{id}", get(media))
        .route("/admin/refresh", post(admin_refresh))
        .layer(DefaultBodyLimit::max(MAX_SOAP_BYTES))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&app),
            check_media_auth,
        ))
        .with_state(app)
}

fn auth_matches(headers: &HeaderMap, scheme: &str, expected: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .is_some_and(|(actual, value)| {
            actual.eq_ignore_ascii_case(scheme)
                && bool::from(value.as_bytes().ct_eq(expected.as_bytes()))
        })
}

async fn check_media_auth(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    if request.uri().path() != "/admin/refresh"
        && let Some(expected) = &app.credentials.media
        && !auth_matches(request.headers(), "Basic", expected)
    {
        return (
            StatusCode::UNAUTHORIZED,
            [(
                header::WWW_AUTHENTICATE,
                "Basic realm=\"dlna-lite\", charset=\"UTF-8\"",
            )],
        )
            .into_response();
    }
    next.run(request).await
}

async fn admin_refresh(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    let Some(token) = &app.credentials.admin else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !auth_matches(&headers, "Bearer", token) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    }
    let result = if let CatalogMode::Managed(index) = &app.catalog {
        apply_index(Arc::clone(&app), Arc::clone(index), None).await
    } else {
        refresh(app, true).await
    };
    match result {
        Ok(change) => ([(header::CACHE_CONTROL, "no-store")], Json(change)).into_response(),
        Err(error) => {
            eprintln!("catalog refresh failed: {error}");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

async fn device(State(app): State<Arc<App>>) -> Response {
    xml_response(200, app.device_xml.clone())
}

async fn icon(State(app): State<Arc<App>>) -> Response {
    match &app.icon {
        Some(icon) => ([(header::CONTENT_TYPE, icon.mime)], icon.body.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn service_named(name: &str) -> Option<Service> {
    Service::ALL
        .into_iter()
        .find(|service| name.strip_suffix('1') == Some(service.name()))
}

async fn control(
    State(app): State<Arc<App>>,
    Path(service): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let Some(service) = service_named(&service) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let action = headers
        .get("soapaction")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let response = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut snapshot = app.snapshot.lock().map_err(|_| "snapshot lock poisoned")?;
        Ok(snapshot.protocol.call(Call::Control {
            service,
            action,
            body,
            origin: app.origin.clone(),
        }))
    })
    .await;
    match response {
        Ok(Ok(reply)) => xml_response(reply.status, reply.body),
        Ok(Err(error)) => {
            eprintln!("UPnP control call failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn event(
    State(app): State<Arc<App>>,
    Path(service): Path<String>,
    ConnectInfo(peer): ConnectInfo<HttpPeer>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Some(service) = service_named(&service) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match method.as_str() {
        "SUBSCRIBE" => match app.events.subscribe(service, peer.ip(), &headers) {
            Ok((sid, seconds)) => (
                StatusCode::OK,
                [("SID", sid), ("TIMEOUT", format!("Second-{seconds}"))],
            )
                .into_response(),
            Err(status) => status.into_response(),
        },
        "UNSUBSCRIBE" => match app.events.unsubscribe(service, peer.ip(), &headers) {
            Ok(()) => StatusCode::OK.into_response(),
            Err(status) => status.into_response(),
        },
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

fn xml_response(status: u16, body: String) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        [(header::CONTENT_TYPE, "text/xml; charset=utf-8")],
        body,
    )
        .into_response()
}

async fn media(
    State(app): State<Arc<App>>,
    Path(id): Path<i64>,
    #[cfg(target_os = "linux")] ConnectInfo(peer): ConnectInfo<HttpPeer>,
    request: Request,
) -> Response {
    let (request, _) = request.into_parts();
    let method = request.method;
    let headers = request.headers;
    if id <= 0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let entry = app
        .entries
        .read()
        .expect("media index lock poisoned")
        .get(&id)
        .map(|entry| (entry.path.clone(), entry.media.mime.clone()));
    let Some((path, mime)) = entry else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let opened = tokio::task::spawn_blocking(move || app.shares.open_media(&path)).await;
    let Ok(Ok((file, metadata))) = opened else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let size = metadata.len();
    let modified = metadata
        .modified()
        .ok()
        .and_then(|date| date.duration_since(UNIX_EPOCH).ok())
        .filter(|delta| delta.as_secs() < 253_402_300_800)
        .map(|delta| UNIX_EPOCH + Duration::from_secs(delta.as_secs()));
    let request_date = |value: &axum::http::HeaderValue| {
        value
            .to_str()
            .ok()
            .and_then(|date| httpdate::parse_http_date(date).ok())
    };
    let mut builder = Response::builder().header(header::ACCEPT_RANGES, "bytes");
    if let Some(modified) = modified {
        builder = builder.header(header::LAST_MODIFIED, httpdate::fmt_http_date(modified));
    }
    let not_modified = match headers.get(header::IF_NONE_MATCH) {
        Some(tag) => tag.to_str().is_ok_and(|tag| tag.trim() == "*"),
        None => modified
            .zip(
                headers
                    .get(header::IF_MODIFIED_SINCE)
                    .and_then(request_date),
            )
            .is_some_and(|(modified, since)| modified <= since),
    };
    if not_modified {
        return builder
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
            .expect("static 304 response");
    }
    let valid_range = headers
        .get(header::IF_RANGE)
        .is_none_or(|date| modified.is_some() && request_date(date) == modified);
    let range = headers
        .get(header::RANGE)
        .filter(|_| valid_range && method == Method::GET)
        .map(|range| {
            range
                .to_str()
                .ok()
                .and_then(|value| http_range::HttpRange::parse(value, size).ok())
        });
    let (start, length) = match range {
        Some(Some(ranges)) if ranges.len() == 1 && ranges[0].length > 0 => {
            let range = ranges[0];
            builder = builder.status(StatusCode::PARTIAL_CONTENT).header(
                header::CONTENT_RANGE,
                format!(
                    "bytes {}-{}/{size}",
                    range.start,
                    range.start + range.length - 1
                ),
            );
            (range.start, range.length)
        }
        Some(Some(ranges)) if ranges.len() > 1 => (0, size),
        Some(_) => {
            return builder
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .body(Body::empty())
                .expect("static 416 response");
        }
        None => (0, size),
    };
    if headers
        .get("getcontentfeatures.dlna.org")
        .is_some_and(|value| value == "1")
    {
        builder = builder.header(
            "contentfeatures.dlna.org",
            protocol::content_features(&mime),
        );
    }
    builder = builder
        .header(
            "transfermode.dlna.org",
            if mime.starts_with("image/") {
                "Interactive"
            } else {
                "Streaming"
            },
        )
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, length)
        .header(header::CONTENT_SECURITY_POLICY, "sandbox")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    let respond = |body| builder.body(body).expect("validated media headers");
    if method == Method::HEAD || length == 0 {
        return respond(Body::empty());
    }
    #[cfg(target_os = "linux")]
    if matches!(
        request.version,
        axum::http::Version::HTTP_10 | axum::http::Version::HTTP_11
    ) {
        return match peer.file_body(file, start, length) {
            Ok(body) => respond(body),
            Err(()) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
    }
    let mut file = tokio::fs::File::from_std(file);
    if start != 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    respond(Body::from_stream(ReaderStream::with_capacity(
        file.take(length),
        length.min(64 * 1024) as usize,
    )))
}
