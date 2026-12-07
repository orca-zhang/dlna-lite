use crate::{
    Result as DlnaResult,
    protocol::{Service, event_xml},
    server::Change,
};
use axum::http::{HeaderMap, StatusCode};
use reqwest::{Method, Url};
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{Instant, sleep, sleep_until},
};
use uuid::Uuid;

const MAX_SUBSCRIPTIONS: usize = 128;

struct Subscription {
    service: Service,
    peer: IpAddr,
    expiry: watch::Sender<Instant>,
}

#[derive(Clone)]
pub(crate) struct Eventing {
    registry: Arc<Mutex<HashMap<Uuid, Subscription>>>,
    changes: watch::Receiver<Change>,
    http: reqwest::Client,
}

impl Eventing {
    pub(crate) fn new(changes: watch::Receiver<Change>) -> DlnaResult<Self> {
        Ok(Self {
            registry: Arc::default(),
            changes,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()?,
        })
    }

    pub(crate) fn clear(&self) {
        self.registry
            .lock()
            .expect("subscription registry poisoned")
            .clear();
    }

    pub(crate) fn subscribe(
        &self,
        service: Service,
        peer: IpAddr,
        headers: &HeaderMap,
    ) -> Result<(String, u64), StatusCode> {
        let peer = peer.to_canonical();
        let timeout = header(headers, "timeout").to_ascii_lowercase();
        let seconds = timeout
            .strip_prefix("second-")
            .map(|value| {
                if value == "infinite" {
                    86_400
                } else {
                    value.parse::<u64>().unwrap_or(1800).clamp(1, 86_400)
                }
            })
            .unwrap_or(1800);
        let expiry = Instant::now() + Duration::from_secs(seconds);
        let mut registry = self
            .registry
            .lock()
            .expect("subscription registry poisoned");
        registry.retain(|_, sub| *sub.expiry.borrow() > Instant::now());
        if headers.contains_key("sid") {
            if headers.contains_key("callback") || headers.contains_key("nt") {
                return Err(StatusCode::BAD_REQUEST);
            }
            let sid = subscription_id(headers)?;
            let sub = registry
                .get(&sid)
                .filter(|sub| sub.service == service && sub.peer == peer)
                .ok_or(StatusCode::PRECONDITION_FAILED)?;
            sub.expiry.send_replace(expiry);
            return Ok((format!("uuid:{sid}"), seconds));
        }
        if !header(headers, "nt").eq_ignore_ascii_case("upnp:event") {
            return Err(StatusCode::PRECONDITION_FAILED);
        }
        let callbacks = header(headers, "callback");
        let callback = callbacks
            .split('>')
            .find_map(|value| {
                let url = Url::parse(value.trim().strip_prefix('<')?).ok()?;
                let host: IpAddr = url.host_str()?.trim_matches(['[', ']']).parse().ok()?;
                (url.scheme() == "http"
                    && host.to_canonical() == peer
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none())
                .then_some(url)
            })
            .filter(|_| callbacks.trim_end().ends_with('>'))
            .ok_or(StatusCode::PRECONDITION_FAILED)?;
        if registry.len() >= MAX_SUBSCRIPTIONS {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let sid = Uuid::new_v4();
        let (expiry, lifetime) = watch::channel(expiry);
        registry.insert(
            sid,
            Subscription {
                service,
                peer,
                expiry,
            },
        );
        let events = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = expired(lifetime) => {},
                _ = events.send_updates(sid, service, callback) => {},
            }
            events
                .registry
                .lock()
                .expect("subscription registry poisoned")
                .remove(&sid);
        });
        Ok((format!("uuid:{sid}"), seconds))
    }

    pub(crate) fn unsubscribe(
        &self,
        service: Service,
        peer: IpAddr,
        headers: &HeaderMap,
    ) -> Result<(), StatusCode> {
        if headers.contains_key("callback") || headers.contains_key("nt") {
            return Err(StatusCode::BAD_REQUEST);
        }
        let id = subscription_id(headers)?;
        let mut registry = self
            .registry
            .lock()
            .expect("subscription registry poisoned");
        if registry.get(&id).is_some_and(|sub| {
            sub.service == service
                && sub.peer == peer.to_canonical()
                && *sub.expiry.borrow() > Instant::now()
        }) {
            registry.remove(&id);
            Ok(())
        } else {
            Err(StatusCode::PRECONDITION_FAILED)
        }
    }

    async fn send_updates(&self, sid: Uuid, service: Service, url: Url) {
        let mut changes = self.changes.clone();
        let sid = format!("uuid:{sid}");
        let mut seq = 0_u32;
        loop {
            let revision = changes.borrow_and_update().revision;
            let xml = event_xml(service, revision);
            if !self.notify(&sid, seq, &url, &xml).await {
                return;
            }
            if service == Service::ConnectionManager {
                std::future::pending::<()>().await;
            }
            if changes.changed().await.is_err() {
                return;
            }
            seq = seq.checked_add(1).unwrap_or(1);
        }
    }

    async fn notify(&self, sid: &str, seq: u32, url: &Url, xml: &str) -> bool {
        for attempt in 0..3 {
            let response = self
                .http
                .request(
                    Method::from_bytes(b"NOTIFY").expect("static method"),
                    url.clone(),
                )
                .header("NT", "upnp:event")
                .header("NTS", "upnp:propchange")
                .header("SID", sid)
                .header("SEQ", seq.to_string())
                .header("Content-Type", "text/xml; charset=utf-8")
                .body(xml.to_owned())
                .send()
                .await;
            if let Ok(response) = response {
                let status = response.status();
                if status.is_success() {
                    return true;
                }
                if !status.is_server_error() && !matches!(status.as_u16(), 408 | 429) {
                    return false;
                }
            }
            if attempt < 2 {
                sleep(Duration::from_millis(200 << attempt)).await;
            }
        }
        false
    }
}

async fn expired(mut expiry: watch::Receiver<Instant>) {
    loop {
        let deadline = *expiry.borrow_and_update();
        tokio::select! {
            _ = sleep_until(deadline) => return,
            changed = expiry.changed() => if changed.is_err() { return; },
        }
    }
}

fn header<'a>(headers: &'a HeaderMap, header: &str) -> &'a str {
    headers
        .get(header)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim()
}

fn subscription_id(headers: &HeaderMap) -> Result<Uuid, StatusCode> {
    header(headers, "sid")
        .strip_prefix("uuid:")
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or(StatusCode::PRECONDITION_FAILED)
}
