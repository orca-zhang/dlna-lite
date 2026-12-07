use crate::Result;
use serde::Deserialize;
use std::{
    env, fs,
    io::{ErrorKind, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: Network,
    pub device: Device,
    pub library: Library,
    pub database: Database,
    pub auth: Auth,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Network {
    pub bind: SocketAddr,
    pub advertise_ip: Option<Ipv4Addr>,
    pub ssdp: bool,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([0, 0, 0, 0], 8200)),
            advertise_ip: None,
            ssdp: true,
        }
    }
}

impl Network {
    pub(crate) fn address(&self) -> Result<Ipv4Addr> {
        if let Some(ip) = self.advertise_ip {
            if !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast() {
                return Ok(ip);
            }
            return Err("server.advertise_ip must be a local unicast IPv4 address".into());
        }
        match self.bind.ip() {
            IpAddr::V4(ip) if !ip.is_unspecified() => return Ok(ip),
            IpAddr::V4(_) => {}
            IpAddr::V6(_) => return Err("use IPv4 for UPnP discovery".into()),
        }
        let route = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        route.connect((Ipv4Addr::new(239, 255, 255, 250), 1900))?;
        match route.local_addr()?.ip() {
            IpAddr::V4(ip) if !ip.is_unspecified() => Ok(ip),
            _ => Err("cannot infer local IPv4 address; set server.advertise_ip".into()),
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Device {
    pub name: String,
    pub uuid: Option<Uuid>,
    pub uuid_file: PathBuf,
    pub icon: Option<Icon>,
}

impl Default for Device {
    fn default() -> Self {
        Self {
            name: "dlna-lite".into(),
            uuid: None,
            uuid_file: "dlna-lite.uuid".into(),
            icon: None,
        }
    }
}

impl Device {
    pub(crate) fn identity(&self) -> Result<Uuid> {
        if let Some(uuid) = self.uuid {
            return Ok(uuid);
        }
        match fs::read_to_string(&self.uuid_file) {
            Ok(value) => Ok(Uuid::parse_str(value.trim())?),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let uuid = Uuid::new_v4();
                match fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&self.uuid_file)
                {
                    Ok(mut file) => {
                        writeln!(file, "{uuid}")?;
                        file.sync_all()?;
                        Ok(uuid)
                    }
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(Uuid::parse_str(
                        fs::read_to_string(&self.uuid_file)?.trim(),
                    )?),
                    Err(error) => Err(error.into()),
                }
            }
            Err(error) => Err(error.into()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Icon {
    pub path: PathBuf,
    pub width: u16,
    pub height: u16,
    pub depth: u8,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Library {
    pub roots: Vec<PathBuf>,
    pub refresh_seconds: u64,
    pub scan_files_per_second: u32,
}

impl Default for Library {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            refresh_seconds: 30,
            scan_files_per_second: 0,
        }
    }
}

impl Library {
    pub(crate) fn interval(&self) -> Duration {
        Duration::from_secs(self.refresh_seconds.clamp(1, 86_400))
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Database {
    Sqlite {
        #[serde(default = "sqlite_path")]
        path: PathBuf,
        #[serde(default = "scan_default")]
        scan: bool,
    },
    Postgres {
        dsn_env: String,
        ca_file: Option<PathBuf>,
    },
}

fn sqlite_path() -> PathBuf {
    "dlna-lite.sqlite3".into()
}
fn scan_default() -> bool {
    true
}

impl Default for Database {
    fn default() -> Self {
        Self::Sqlite {
            path: sqlite_path(),
            scan: scan_default(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Auth {
    pub admin_token_env: Option<String>,
    pub media_user: Option<String>,
    pub media_password_env: Option<String>,
}

impl Config {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().canonicalize()?;
        let mut config: Self = toml::from_str(&fs::read_to_string(&path)?)?;
        let base = path.parent().ok_or("config file has no parent directory")?;
        let resolve = |path: &mut PathBuf| {
            if path.is_relative() {
                *path = base.join(&*path);
            }
        };
        for root in &mut config.library.roots {
            resolve(root);
        }
        resolve(&mut config.device.uuid_file);
        if let Some(icon) = &mut config.device.icon {
            resolve(&mut icon.path);
        }
        if let Database::Sqlite { path, .. } = &mut config.database {
            resolve(path);
        }
        if let Database::Postgres {
            ca_file: Some(path),
            ..
        } = &mut config.database
        {
            resolve(path);
        }
        Ok(config)
    }
}

pub(crate) fn secret(name: &str) -> Result<String> {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err("invalid secret environment variable name".into());
    }
    let value = env::var(name).map_err(|_| format!("missing environment variable {name}"))?;
    if value.is_empty() || value.contains(['\r', '\n']) {
        return Err(format!("invalid value in {name}").into());
    }
    Ok(value)
}
