use crate::{
    Result,
    protocol::{MEDIA_SERVER, Service},
};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::watch,
    task::JoinSet,
    time::{self, MissedTickBehavior},
};
use uuid::Uuid;

const MULTICAST: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);
const MAX_AGE: u32 = 1800;
const SERVER: &str = "dlna-lite/0.1 UPnP/1.0 dlna-lite/0.1";

pub(crate) struct Discovery {
    socket: Arc<UdpSocket>,
    location: String,
    targets: Vec<(String, String)>,
}

impl Discovery {
    pub(crate) fn bind(iface: Ipv4Addr, uuid: Uuid, origin: &str) -> Result<Self> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MULTICAST.port()).into())?;
        socket.join_multicast_v4(MULTICAST.ip(), &iface)?;
        socket.set_multicast_if_v4(&iface)?;
        socket.set_multicast_ttl_v4(2)?;
        socket.set_nonblocking(true)?;
        let socket = Arc::new(UdpSocket::from_std(socket.into())?);
        let udn = format!("uuid:{uuid}");
        let mut targets = vec![(udn.clone(), udn.clone())];
        for kind in ["upnp:rootdevice", MEDIA_SERVER]
            .into_iter()
            .chain(Service::ALL.map(Service::urn))
        {
            targets.push((kind.into(), format!("{udn}::{kind}")));
        }
        Ok(Self {
            socket,
            location: format!("{origin}/device.xml"),
            targets,
        })
    }

    pub(crate) async fn run(self, mut stop: watch::Receiver<bool>) -> Result<()> {
        let mut announce = time::interval(Duration::from_secs(u64::from(MAX_AGE / 2)));
        announce.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut pending = JoinSet::new();
        let mut packet = [0; 4096];
        while !*stop.borrow() {
            tokio::select! {
                _ = stop.changed() => break,
                _ = announce.tick() => self.notify(true).await?,
                received = self.socket.recv_from(&mut packet) => {
                    let (size, peer) = received?;
                    if size == packet.len() || pending.len() >= 64 { continue; }
                    let Some((target, max_delay)) = parse_search(&packet[..size]) else { continue; };
                    let responses: Vec<_> = self.targets.iter().filter(|(kind, _)| {
                        target == "ssdp:all" || target == kind
                    }).map(|(kind, usn)| self.response(kind, usn)).collect();
                    if responses.is_empty() { continue; }
                    let socket = Arc::clone(&self.socket);
                    pending.spawn(async move {
                        let delay = (Uuid::new_v4().as_u128() % u128::from(max_delay)) as u64;
                        time::sleep(Duration::from_millis(delay)).await;
                        for response in responses { let _ = socket.send_to(response.as_bytes(), peer).await; }
                    });
                }
                _ = pending.join_next(), if !pending.is_empty() => {},
            }
        }
        Ok(self.notify(false).await?)
    }

    fn response(&self, kind: &str, usn: &str) -> String {
        let date = httpdate::fmt_http_date(std::time::SystemTime::now());
        format!(
            "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age={MAX_AGE}\r\nDATE: {date}\r\nEXT:\r\nLOCATION: {}\r\nSERVER: {SERVER}\r\nST: {kind}\r\nUSN: {usn}\r\n\r\n",
            self.location
        )
    }

    async fn notify(&self, alive: bool) -> std::io::Result<()> {
        for (kind, usn) in &self.targets {
            let mut packet =
                format!("NOTIFY * HTTP/1.1\r\nHOST: {MULTICAST}\r\nNT: {kind}\r\nUSN: {usn}\r\n");
            if alive {
                packet.push_str(&format!("NTS: ssdp:alive\r\nCACHE-CONTROL: max-age={MAX_AGE}\r\nLOCATION: {}\r\nSERVER: {SERVER}\r\n", self.location));
            } else {
                packet.push_str("NTS: ssdp:byebye\r\n");
            }
            packet.push_str("\r\n");
            self.socket
                .send_to(packet.as_bytes(), SocketAddr::V4(MULTICAST))
                .await?;
        }
        Ok(())
    }
}

fn parse_search(packet: &[u8]) -> Option<(&str, u64)> {
    let data = std::str::from_utf8(packet).ok()?;
    let mut lines = data.lines();
    if lines.next()? != "M-SEARCH * HTTP/1.1" {
        return None;
    }
    let mut discover = false;
    let mut target = None;
    let mut delay = 1;
    for line in lines.take_while(|line| !line.is_empty()) {
        let (key, value) = line.split_once(':')?;
        let value = value.trim();
        if key.eq_ignore_ascii_case("MAN") {
            discover = value.eq_ignore_ascii_case("\"ssdp:discover\"");
        }
        if key.eq_ignore_ascii_case("ST") {
            target = Some(value);
        }
        if key.eq_ignore_ascii_case("MX") {
            delay = value.parse::<u64>().ok()?.clamp(1, 5);
        }
    }
    if discover {
        Some((target?, delay * 1000))
    } else {
        None
    }
}
