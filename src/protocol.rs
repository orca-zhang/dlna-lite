use roxmltree::ParsingOptions;
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, collections::BTreeMap, fmt::Write, ops::Range};

pub const SOAP: &str = "http://schemas.xmlsoap.org/soap/envelope/";
pub const MEDIA_SERVER: &str = "urn:schemas-upnp-org:device:MediaServer:1";
const SOAP_END: &str = "</s:Body></s:Envelope>";
const DIDL: &str = "urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/";
const PROTOCOLS: &str = concat!(
    "http-get:*:audio/mpeg:*,http-get:*:video/mp4:*,http-get:*:image/jpeg:*,",
    "http-get:*:audio/*:*,http-get:*:video/*:*,http-get:*:image/*:*"
);
// Keep these in UPnP class sort order, including the generic fallback.
const MEDIA_CLASSES: [(&str, &str); 4] = [
    ("object.item", "object.item"),
    (
        "object.item.audioItem.musicTrack",
        "object.item.audioitem.musictrack",
    ),
    ("object.item.imageItem.photo", "object.item.imageitem.photo"),
    ("object.item.videoItem", "object.item.videoitem"),
];

pub(crate) fn content_features(mime: &str) -> &'static str {
    // Byte ranges and original media. The flags advertise Interactive for images and Streaming for AV.
    if mime.starts_with("image/") {
        "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=00800000000000000000000000000000"
    } else {
        "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01000000000000000000000000000000"
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Media {
    pub id: i64,
    pub title: String,
    pub mime: String,
    pub size: u64,
    pub modified_unix: i64,
    #[serde(default, skip_serializing_if = "MediaDetails::is_empty")]
    pub details: MediaDetails,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct MediaDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<(u32, u32)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_taken: Option<String>,
}

impl MediaDetails {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

impl Media {
    fn class_index(&self) -> usize {
        match self.mime.as_bytes().get(..6) {
            Some(b"audio/") => 1,
            Some(b"image/") => 2,
            Some(b"video/") => 3,
            _ => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum Service {
    ContentDirectory,
    ConnectionManager,
}

impl Service {
    pub const ALL: [Self; 2] = [Self::ContentDirectory, Self::ConnectionManager];

    pub fn name(self) -> &'static str {
        match self {
            Self::ContentDirectory => "ContentDirectory",
            Self::ConnectionManager => "ConnectionManager",
        }
    }

    pub fn urn(self) -> &'static str {
        match self {
            Self::ContentDirectory => "urn:schemas-upnp-org:service:ContentDirectory:1",
            Self::ConnectionManager => "urn:schemas-upnp-org:service:ConnectionManager:1",
        }
    }
}

#[derive(Deserialize, Serialize)]
pub enum Call {
    Load {
        revision: u32,
        media: Vec<Media>,
    },
    Patch {
        revision: u32,
        upsert: Vec<Media>,
        remove: Vec<i64>,
    },
    Control {
        service: Service,
        action: String,
        body: String,
        origin: String,
    },
}

#[derive(Deserialize, Serialize)]
pub struct Reply {
    pub status: u16,
    pub body: String,
}

#[derive(Default)]
pub struct Protocol {
    revision: u32,
    media: BTreeMap<i64, Media>,
    browse_order: BrowseOrder,
}

#[derive(Default)]
struct BrowseOrder {
    keys: Vec<(&'static str, bool)>,
    ids: Vec<i64>,
}

impl Protocol {
    pub fn call(&mut self, call: Call) -> Reply {
        match call {
            Call::Load { revision, media } => {
                self.revision = revision;
                self.media = media.into_iter().map(|item| (item.id, item)).collect();
                self.browse_order = BrowseOrder::default();
                Reply {
                    status: 200,
                    body: String::new(),
                }
            }
            Call::Patch {
                revision,
                upsert,
                remove,
            } => {
                let mut reordered = false;
                for id in remove {
                    reordered |= self.media.remove(&id).is_some();
                }
                for item in upsert {
                    let id = item.id;
                    reordered |= self.media.get(&id).is_none_or(|previous| {
                        previous.title != item.title || previous.class_index() != item.class_index()
                    });
                    self.media.insert(id, item);
                }
                if reordered {
                    self.browse_order = BrowseOrder::default();
                }
                self.revision = revision;
                Reply {
                    status: 200,
                    body: String::new(),
                }
            }
            Call::Control {
                service,
                action,
                body,
                origin,
            } => self.control(service, &action, &body, &origin),
        }
    }

    fn control(&mut self, service: Service, action: &str, body: &str, origin: &str) -> Reply {
        let Some((urn, action)) = action.trim().trim_matches('"').split_once('#') else {
            return fault(401, "Invalid Action");
        };
        if urn != service.urn() || !actions(service).iter().any(|(name, _)| *name == action) {
            return fault(401, "Invalid Action");
        }
        let options = ParsingOptions {
            nodes_limit: 128,
            ..Default::default()
        };
        let Ok(doc) = roxmltree::Document::parse_with_options(body, options) else {
            return fault(402, "Invalid Args");
        };
        let envelope = doc.root_element();
        let Some(call) = envelope
            .children()
            .find(|node| node.has_tag_name((SOAP, "Body")))
            .and_then(|node| node.first_element_child())
        else {
            return fault(402, "Invalid Args");
        };
        if !envelope.has_tag_name((SOAP, "Envelope")) || !call.has_tag_name((urn, action)) {
            return fault(402, "Invalid Args");
        }
        let arg = |name: &str| {
            call.children()
                .find(|node| node.has_tag_name(name))
                .and_then(|node| node.text())
                .unwrap_or("")
                .trim()
        };
        let mut body = soap_start();
        write!(body, "<u:{action}Response xmlns:u=\"{urn}\">").unwrap();
        match action {
            "Browse" | "Search" => {
                if let Err((code, description)) = self.query(action, arg, origin, &mut body) {
                    return fault(code, description);
                }
            }
            "GetSearchCapabilities" => {
                body.push_str("<SearchCaps>dc:title,upnp:class</SearchCaps>")
            }
            "GetSortCapabilities" => body.push_str("<SortCaps>dc:title,upnp:class</SortCaps>"),
            "GetSystemUpdateID" => write!(body, "<Id>{}</Id>", self.revision).unwrap(),
            "GetProtocolInfo" => write!(body, "<Source>{PROTOCOLS}</Source><Sink/>").unwrap(),
            "GetCurrentConnectionIDs" => body.push_str("<ConnectionIDs>0</ConnectionIDs>"),
            "GetCurrentConnectionInfo" if arg("ConnectionID") == "0" => body.push_str(concat!(
                "<RcsID>-1</RcsID><AVTransportID>-1</AVTransportID><ProtocolInfo/>",
                "<PeerConnectionManager/><PeerConnectionID>-1</PeerConnectionID>",
                "<Direction>Output</Direction><Status>OK</Status>"
            )),
            "GetCurrentConnectionInfo" => return fault(706, "Invalid connection reference"),
            _ => return fault(401, "Invalid Action"),
        }
        write!(body, "</u:{action}Response>{SOAP_END}").unwrap();
        Reply { status: 200, body }
    }

    fn query<'a>(
        &mut self,
        action: &str,
        arg: impl Fn(&str) -> &'a str,
        origin: &str,
        body: &mut String,
    ) -> std::result::Result<(), (u16, &'static str)> {
        let browse = action == "Browse";
        let id = arg(if browse { "ObjectID" } else { "ContainerID" });
        let flag = arg("BrowseFlag");
        if browse && !matches!(flag, "" | "BrowseMetadata" | "BrowseDirectChildren") {
            return Err((402, "Invalid Args"));
        }
        let index = paging(arg("StartingIndex"), 0)?;
        let count = paging(arg("RequestedCount"), 100)?;
        let filters: Vec<_> = arg("Filter").split(',').map(str::trim).collect();
        let all = filters.contains(&"*") || filters == [""];
        let filter = ItemFilter {
            artist: all || filters.contains(&"upnp:artist"),
            album: all || filters.contains(&"upnp:album"),
            date: all || filters.contains(&"dc:date"),
            resource: all
                || filters
                    .iter()
                    .any(|field| *field == "res" || field.starts_with("res@")),
            duration: all || filters.contains(&"res@duration"),
            resolution: all || filters.contains(&"res@resolution"),
        };
        write!(body, "<Result>&lt;DIDL-Lite xmlns=&quot;{DIDL}&quot; xmlns:dc=&quot;http://purl.org/dc/elements/1.1/&quot; xmlns:upnp=&quot;urn:schemas-upnp-org:metadata-1-0/upnp/&quot;&gt;").unwrap();
        let mut media_url = String::new();
        push_xml::<true>(&mut media_url, origin);
        media_url.push_str("/media/");
        let mut visit = |item: &Media| item_xml(body, item, &media_url, &filter);
        let (returned, total) = if matches!(id, "" | "0") && browse && flag == "BrowseMetadata" {
            write!(body, "&lt;container id=&quot;0&quot; parentID=&quot;-1&quot; restricted=&quot;1&quot; childCount=&quot;{}&quot;&gt;&lt;dc:title&gt;Media&lt;/dc:title&gt;&lt;upnp:class&gt;object.container&lt;/upnp:class&gt;&lt;/container&gt;", self.media.len()).unwrap();
            (1, 1)
        } else if !matches!(id, "" | "0") {
            if !browse {
                return Err((710, "No Such Container"));
            }
            let item = id
                .strip_prefix("file:")
                .unwrap_or(id)
                .parse::<i64>()
                .ok()
                .and_then(|id| self.media.get(&id))
                .ok_or((701, "No Such Object"))?;
            if flag == "BrowseMetadata" {
                visit(item);
                (1, 1)
            } else {
                (0, 0)
            }
        } else {
            let search = if browse {
                None
            } else {
                search_filter(arg("SearchCriteria"))?
            };
            let sort = arg("SortCriteria");
            if sort.is_empty() {
                if let Some(search) = search {
                    let mut returned = 0;
                    let mut total = 0;
                    for item in self.media.values().filter(|item| search.matches(item)) {
                        if total >= index && (count == 0 || returned < count) {
                            visit(item);
                            returned += 1;
                        }
                        total += 1;
                    }
                    (returned, total)
                } else {
                    let total = self.media.len();
                    let page = window(index, count, total);
                    for item in self.media.values().skip(page.start).take(page.len()) {
                        visit(item);
                    }
                    (page.len(), total)
                }
            } else {
                let mut keys = Vec::new();
                for key in sort.split(',').map(str::trim) {
                    let field = match key.trim_start_matches(['+', '-']) {
                        "dc:title" => "dc:title",
                        "upnp:class" => "upnp:class",
                        _ => return Err((709, "Unsupported Sort Criteria")),
                    };
                    if !keys.iter().any(|(previous, _)| *previous == field) {
                        keys.push((field, key.starts_with('-')));
                    }
                }
                self.sorted_page(keys, search.as_ref(), index, count, visit)
            }
        };
        write!(body, "&lt;/DIDL-Lite&gt;</Result><NumberReturned>{returned}</NumberReturned><TotalMatches>{total}</TotalMatches><UpdateID>{}</UpdateID>", self.revision).unwrap();
        Ok(())
    }

    fn sorted_page(
        &mut self,
        keys: Vec<(&'static str, bool)>,
        search: Option<&SearchFilter<'_>>,
        index: usize,
        count: usize,
        mut visit: impl FnMut(&Media),
    ) -> (usize, usize) {
        let repeated = search.is_none() && self.browse_order.keys == keys;
        if repeated && !self.browse_order.ids.is_empty() {
            let total = self.browse_order.ids.len();
            let page = window(index, count, total);
            for id in &self.browse_order.ids[page.clone()] {
                visit(&self.media[id]);
            }
            return (page.len(), total);
        }
        let by_title = keys.iter().any(|(field, _)| *field == "dc:title");
        let mut items: Vec<_> = self
            .media
            .values()
            .filter(|item| search.is_none_or(|f| f.matches(item)))
            .map(|item| (item, by_title.then(|| fold(&item.title))))
            .collect();
        let compare =
            |(left, left_title): &(&Media, Option<Cow<'_, str>>),
             (right, right_title): &(&Media, Option<Cow<'_, str>>)| {
                for (field, descending) in &keys {
                    let order = match *field {
                        "dc:title" => left_title.cmp(right_title),
                        _ => left.class_index().cmp(&right.class_index()),
                    };
                    if !order.is_eq() {
                        return if *descending { order.reverse() } else { order };
                    }
                }
                left.id.cmp(&right.id)
            };
        let total = items.len();
        let page = window(index, count, total);
        if page.is_empty() {
            return (0, total);
        }
        // ponytail: remember only the most recently requested unfiltered order. The first
        // request selects a page, and a repeat pays for the full sort once per catalog.
        let ids = if repeated {
            items.sort_unstable_by(compare);
            items.iter().map(|(item, _)| item.id).collect()
        } else {
            if page.start != 0 {
                items.select_nth_unstable_by(page.start, compare);
            }
            if page.end != total {
                items[page.start..].select_nth_unstable_by(page.len(), compare);
            }
            items[page.clone()].sort_unstable_by(compare);
            Vec::new()
        };
        if search.is_none() {
            self.browse_order = BrowseOrder { keys, ids };
        }
        for (item, _) in &items[page.clone()] {
            visit(item);
        }
        (page.len(), total)
    }
}

fn fold(text: &str) -> Cow<'_, str> {
    if text
        .bytes()
        .all(|byte| byte.is_ascii() && !byte.is_ascii_uppercase())
    {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(text.to_lowercase())
    }
}

// ponytail: one predicate covers the advertised fields. Add a bounded boolean parser if a client needs compound searches.
struct SearchFilter<'a> {
    class_matches: Option<[bool; MEDIA_CLASSES.len()]>,
    operator: &'a str,
    value: String,
}

impl SearchFilter<'_> {
    fn matches(&self, item: &Media) -> bool {
        match self.class_matches {
            Some(matches) => matches[item.class_index()],
            None if matches!(self.operator, "=" | "!=") && item.title.is_ascii() => {
                item.title.eq_ignore_ascii_case(&self.value) == (self.operator == "=")
            }
            None => self.matches_text(&fold(&item.title)),
        }
    }

    fn matches_text(&self, candidate: &str) -> bool {
        match self.operator {
            "=" => candidate == self.value,
            "!=" => candidate != self.value,
            "contains" => candidate.contains(&self.value),
            "derivedfrom" => {
                candidate == self.value
                    || candidate
                        .strip_prefix(&self.value)
                        .is_some_and(|part| part.starts_with('.'))
            }
            _ => false,
        }
    }
}

fn search_filter(raw: &str) -> std::result::Result<Option<SearchFilter<'_>>, (u16, &'static str)> {
    if matches!(raw, "" | "*") {
        return Ok(None);
    }
    let invalid = (708, "Unsupported or Invalid Search Criteria");
    let (field, rest) = raw.split_once(char::is_whitespace).ok_or(invalid)?;
    let (operator, value) = rest
        .trim_start()
        .split_once(char::is_whitespace)
        .ok_or(invalid)?;
    let value = value
        .trim()
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .ok_or(invalid)?;
    if !matches!(field, "dc:title" | "upnp:class")
        || value.contains('"')
        || !(matches!(operator, "=" | "!=" | "contains")
            || operator == "derivedfrom" && field == "upnp:class")
    {
        return Err(invalid);
    }
    let mut filter = SearchFilter {
        class_matches: None,
        operator,
        value: value.to_lowercase(),
    };
    if field == "upnp:class" {
        filter.class_matches =
            Some(MEDIA_CLASSES.map(|(_, lowercase)| filter.matches_text(lowercase)));
    }
    Ok(Some(filter))
}

fn paging(value: &str, default: usize) -> std::result::Result<usize, (u16, &'static str)> {
    if value.is_empty() {
        return Ok(default);
    }
    value
        .parse::<u32>()
        .map(|value| value as usize)
        .map_err(|_| (402, "Invalid Args"))
}

fn window(index: usize, count: usize, total: usize) -> Range<usize> {
    let start = index.min(total);
    start..if count == 0 {
        total
    } else {
        start.saturating_add(count).min(total)
    }
}

struct ItemFilter {
    artist: bool,
    album: bool,
    date: bool,
    resource: bool,
    duration: bool,
    resolution: bool,
}

// DIDL is text inside the SOAP Result. Write static tags in their escaped form.
fn item_xml(out: &mut String, item: &Media, media_url: &str, filter: &ItemFilter) {
    write!(
        out,
        "&lt;item id=&quot;file:{}&quot; parentID=&quot;0&quot; restricted=&quot;1&quot;&gt;&lt;dc:title&gt;",
        item.id
    )
    .unwrap();
    push_xml::<true>(out, &item.title);
    write!(
        out,
        "&lt;/dc:title&gt;&lt;upnp:class&gt;{}&lt;/upnp:class&gt;",
        MEDIA_CLASSES[item.class_index()].0
    )
    .unwrap();
    for (include, name, value) in [
        (filter.artist, "upnp:artist", &item.details.artist),
        (filter.album, "upnp:album", &item.details.album),
        (filter.date, "dc:date", &item.details.date_taken),
    ] {
        if include && let Some(value) = value {
            write!(out, "&lt;{name}&gt;").unwrap();
            push_xml::<true>(out, value);
            write!(out, "&lt;/{name}&gt;").unwrap();
        }
    }
    if filter.resource {
        out.push_str("&lt;res protocolInfo=&quot;http-get:*:");
        push_xml::<true>(out, &item.mime);
        write!(
            out,
            ":{}&quot; size=&quot;{}&quot;",
            content_features(&item.mime),
            item.size
        )
        .unwrap();
        if filter.duration
            && let Some(ms) = item.details.duration_ms
        {
            write!(
                out,
                " duration=&quot;{}:{:02}:{:02}.{:03}&quot;",
                ms / 3_600_000,
                ms / 60_000 % 60,
                ms / 1_000 % 60,
                ms % 1_000
            )
            .unwrap();
        }
        if filter.resolution
            && let Some((width, height)) = item.details.resolution
        {
            write!(out, " resolution=&quot;{width}x{height}&quot;").unwrap();
        }
        write!(out, "&gt;{media_url}{}&lt;/res&gt;", item.id).unwrap();
    }
    out.push_str("&lt;/item&gt;");
}

fn soap_start() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"{SOAP}\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>"
    )
}

fn fault(code: u16, description: &str) -> Reply {
    let mut body = soap_start();
    write!(body, "<s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>{code}</errorCode><errorDescription>{description}</errorDescription></UPnPError></detail></s:Fault>{SOAP_END}").unwrap();
    Reply { status: 500, body }
}

pub fn xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    push_xml::<false>(&mut out, value);
    out
}

fn push_xml<const NESTED: bool>(out: &mut String, value: &str) {
    let mut start = 0;
    for (index, c) in value.char_indices() {
        let escaped = match c {
            '&' => {
                if NESTED {
                    "&amp;amp;"
                } else {
                    "&amp;"
                }
            }
            '<' => {
                if NESTED {
                    "&amp;lt;"
                } else {
                    "&lt;"
                }
            }
            '>' => {
                if NESTED {
                    "&amp;gt;"
                } else {
                    "&gt;"
                }
            }
            '"' => {
                if NESTED {
                    "&amp;quot;"
                } else {
                    "&quot;"
                }
            }
            '\'' => {
                if NESTED {
                    "&amp;apos;"
                } else {
                    "&apos;"
                }
            }
            '\t'
            | '\n'
            | '\r'
            | '\u{20}'..='\u{d7ff}'
            | '\u{e000}'..='\u{fffd}'
            | '\u{10000}'..='\u{10ffff}' => continue,
            _ => "",
        };
        out.push_str(&value[start..index]);
        out.push_str(escaped);
        start = index + c.len_utf8();
    }
    out.push_str(&value[start..]);
}

#[cfg(feature = "server")]
pub fn device_xml(name: &str, uuid: &str, icon: &str) -> String {
    let mut services = String::new();
    for service in Service::ALL {
        let name = service.name();
        write!(services, "<service><serviceType>{}</serviceType><serviceId>urn:upnp-org:serviceId:{name}</serviceId><SCPDURL>/{name}.xml</SCPDURL><controlURL>/upnp/control/{name}1</controlURL><eventSubURL>/upnp/event/{name}1</eventSubURL></service>", service.urn()).unwrap();
    }
    format!(
        "<?xml version=\"1.0\"?><root xmlns=\"urn:schemas-upnp-org:device-1-0\"><specVersion><major>1</major><minor>0</minor></specVersion><device><deviceType>{MEDIA_SERVER}</deviceType><friendlyName>{}</friendlyName><manufacturer>dlna-lite</manufacturer><modelName>dlna-lite</modelName><UDN>uuid:{uuid}</UDN>{icon}<serviceList>{services}</serviceList></device></root>",
        xml(name)
    )
}

#[cfg(feature = "server")]
pub fn event_xml(service: Service, revision: u32) -> String {
    let inner = match service {
        Service::ContentDirectory => {
            format!("<e:property><SystemUpdateID>{revision}</SystemUpdateID></e:property>")
        }
        Service::ConnectionManager => format!(
            "<e:property><SourceProtocolInfo>{PROTOCOLS}</SourceProtocolInfo></e:property><e:property><SinkProtocolInfo/></e:property><e:property><CurrentConnectionIDs>0</CurrentConnectionIDs></e:property>"
        ),
    };
    format!(
        "<?xml version=\"1.0\"?><e:propertyset xmlns:e=\"urn:schemas-upnp-org:event-1-0\">{inner}</e:propertyset>"
    )
}

type Arguments = &'static [(&'static str, &'static str, &'static str)];

fn actions(service: Service) -> &'static [(&'static str, Arguments)] {
    match service {
        Service::ContentDirectory => &[
            (
                "Browse",
                &[
                    ("ObjectID", "in", "ObjectID"),
                    ("BrowseFlag", "in", "BrowseFlag"),
                    ("Filter", "in", "Filter"),
                    ("StartingIndex", "in", "Index"),
                    ("RequestedCount", "in", "Count"),
                    ("SortCriteria", "in", "SortCriteria"),
                    ("Result", "out", "Result"),
                    ("NumberReturned", "out", "Count"),
                    ("TotalMatches", "out", "Count"),
                    ("UpdateID", "out", "UpdateID"),
                ],
            ),
            (
                "Search",
                &[
                    ("ContainerID", "in", "ObjectID"),
                    ("SearchCriteria", "in", "SearchCriteria"),
                    ("Filter", "in", "Filter"),
                    ("StartingIndex", "in", "Index"),
                    ("RequestedCount", "in", "Count"),
                    ("SortCriteria", "in", "SortCriteria"),
                    ("Result", "out", "Result"),
                    ("NumberReturned", "out", "Count"),
                    ("TotalMatches", "out", "Count"),
                    ("UpdateID", "out", "UpdateID"),
                ],
            ),
            (
                "GetSearchCapabilities",
                &[("SearchCaps", "out", "SearchCapabilities")],
            ),
            (
                "GetSortCapabilities",
                &[("SortCaps", "out", "SortCapabilities")],
            ),
            ("GetSystemUpdateID", &[("Id", "out", "SystemUpdateID")]),
        ],
        Service::ConnectionManager => &[
            (
                "GetProtocolInfo",
                &[
                    ("Source", "out", "SourceProtocolInfo"),
                    ("Sink", "out", "SinkProtocolInfo"),
                ],
            ),
            (
                "GetCurrentConnectionIDs",
                &[("ConnectionIDs", "out", "CurrentConnectionIDs")],
            ),
            (
                "GetCurrentConnectionInfo",
                &[
                    ("ConnectionID", "in", "ConnectionID"),
                    ("RcsID", "out", "RcsID"),
                    ("AVTransportID", "out", "AVTransportID"),
                    ("ProtocolInfo", "out", "ProtocolInfo"),
                    ("PeerConnectionManager", "out", "ConnectionManager"),
                    ("PeerConnectionID", "out", "ConnectionID"),
                    ("Direction", "out", "Direction"),
                    ("Status", "out", "ConnectionStatus"),
                ],
            ),
        ],
    }
}

#[cfg(feature = "server")]
pub fn scpd(service: Service) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\"?><scpd xmlns=\"urn:schemas-upnp-org:service-1-0\"><specVersion><major>1</major><minor>0</minor></specVersion><actionList>",
    );
    let mut variables = std::collections::BTreeSet::new();
    let evented = [
        "SystemUpdateID",
        "SourceProtocolInfo",
        "SinkProtocolInfo",
        "CurrentConnectionIDs",
    ];
    let state_name = |state: &str| {
        if evented.contains(&state) || matches!(state, "SearchCapabilities" | "SortCapabilities") {
            state.to_owned()
        } else {
            format!("A_ARG_TYPE_{state}")
        }
    };
    for (action, args) in actions(service) {
        write!(out, "<action><name>{action}</name><argumentList>").unwrap();
        for &(arg, direction, state) in *args {
            variables.insert(state);
            write!(out, "<argument><name>{arg}</name><direction>{direction}</direction><relatedStateVariable>{}</relatedStateVariable></argument>", state_name(state)).unwrap();
        }
        out.push_str("</argumentList></action>");
    }
    out.push_str("</actionList><serviceStateTable>");
    for state in variables {
        let send = if evented.contains(&state) {
            "yes"
        } else {
            "no"
        };
        let data_type = match state {
            "Index" | "Count" | "UpdateID" | "SystemUpdateID" => "ui4",
            "RcsID" | "ConnectionID" | "AVTransportID" => "i4",
            _ => "string",
        };
        write!(
            out,
            "<stateVariable sendEvents=\"{send}\"><name>{}</name><dataType>{data_type}</dataType>",
            state_name(state)
        )
        .unwrap();
        let allowed: &[&str] = match state {
            "BrowseFlag" => &["BrowseMetadata", "BrowseDirectChildren"],
            "Direction" => &["Input", "Output"],
            "ConnectionStatus" => &[
                "OK",
                "ContentFormatMismatch",
                "InsufficientBandwidth",
                "UnreliableChannel",
                "Unknown",
            ],
            _ => &[],
        };
        if !allowed.is_empty() {
            out.push_str("<allowedValueList>");
            for value in allowed {
                write!(out, "<allowedValue>{value}</allowedValue>").unwrap();
            }
            out.push_str("</allowedValueList>");
        }
        out.push_str("</stateVariable>");
    }
    out.push_str("</serviceStateTable></scpd>");
    out
}
