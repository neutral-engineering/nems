//! ContentDirectory:1 and ConnectionManager:1 over SOAP, the device
//! description and SCPDs, and the DIDL-Lite the library is described in.
//! Read-only: Browse, the capability getters, `GetSystemUpdateID`, and
//! ConnectionManager's three getters.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use crate::library::{AlbumVia, Catalog, Node, Object, art_path, media_path};
use crate::model::UpnpClass;
use crate::upnp::{format_duration, xml_escape};

use super::ssdp::{CONNECTION_MANAGER, CONTENT_DIRECTORY, MEDIA_SERVER};

pub const CD_SCPD_PATH: &str = "/upnp/cd.xml";
pub const CM_SCPD_PATH: &str = "/upnp/cm.xml";
pub const CD_CONTROL_PATH: &str = "/upnp/control/cd";
pub const CM_CONTROL_PATH: &str = "/upnp/control/cm";
pub const CD_EVENT_PATH: &str = "/upnp/event/cd";
pub const CM_EVENT_PATH: &str = "/upnp/event/cm";

/// What `GetSortCapabilities` offers; [`SortKey`] is what it means.
pub const SORT_CAPS: &str = "dc:title,dc:date,upnp:album,upnp:artist,upnp:originalTrackNumber";

/// DLNA flags for a plain HTTP file: byte seeks (OP=01), not converted
/// (CI=0), streaming + interactive + background transfer, DLNA 1.5.
pub const DLNA_FLAGS: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

/// The fourth field of a protocolInfo, and `contentFeatures.dlna.org`.
pub fn content_features(profile: Option<&str>) -> String {
    match profile {
        Some(pn) => format!("DLNA.ORG_PN={pn};{DLNA_FLAGS}"),
        None => DLNA_FLAGS.to_string(),
    }
}

// ── Description and SCPDs ────────────────────────────────────────────────────

/// `/upnp/device.xml`. Paths are relative to where it was fetched.
pub fn description(name: &str, udn: &str) -> String {
    let e = xml_escape;
    let serial: String = udn
        .trim_start_matches("uuid:")
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(12)
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
<specVersion><major>1</major><minor>0</minor></specVersion>
<device>
<deviceType>{MEDIA_SERVER}</deviceType>
<friendlyName>{name}</friendlyName>
<manufacturer>{product}</manufacturer>
<modelDescription>{product} music library</modelDescription>
<modelName>{product}</modelName>
<modelNumber>{version}</modelNumber>
<serialNumber>{serial}</serialNumber>
<UDN>{udn}</UDN>
<dlna:X_DLNADOC xmlns:dlna="urn:schemas-dlna-org:device-1-0">DMS-1.50</dlna:X_DLNADOC>
<presentationURL>/</presentationURL>
<serviceList>
<service><serviceType>{CONTENT_DIRECTORY}</serviceType><serviceId>urn:upnp-org:serviceId:ContentDirectory</serviceId><SCPDURL>{CD_SCPD_PATH}</SCPDURL><controlURL>{CD_CONTROL_PATH}</controlURL><eventSubURL>{CD_EVENT_PATH}</eventSubURL></service>
<service><serviceType>{CONNECTION_MANAGER}</serviceType><serviceId>urn:upnp-org:serviceId:ConnectionManager</serviceId><SCPDURL>{CM_SCPD_PATH}</SCPDURL><controlURL>{CM_CONTROL_PATH}</controlURL><eventSubURL>{CM_EVENT_PATH}</eventSubURL></service>
</serviceList>
</device>
</root>
"#,
        name = e(name),
        udn = e(udn),
        version = e(crate::VERSION),
        product = e(crate::NAME),
    )
}

fn arg(name: &str, dir: &str, var: &str) -> String {
    format!(
        "<argument><name>{name}</name><direction>{dir}</direction><relatedStateVariable>{var}</relatedStateVariable></argument>"
    )
}

fn action(name: &str, args: &[String]) -> String {
    format!(
        "<action><name>{name}</name><argumentList>{}</argumentList></action>",
        args.concat()
    )
}

fn var(name: &str, events: bool, ty: &str, allowed: &[&str]) -> String {
    let allowed = if allowed.is_empty() {
        String::new()
    } else {
        let vals: String = allowed
            .iter()
            .map(|v| format!("<allowedValue>{v}</allowedValue>"))
            .collect();
        format!("<allowedValueList>{vals}</allowedValueList>")
    };
    let events = if events { "yes" } else { "no" };
    format!(
        "<stateVariable sendEvents=\"{events}\"><name>{name}</name><dataType>{ty}</dataType>{allowed}</stateVariable>"
    )
}

fn scpd(actions: &[String], vars: &[String]) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<scpd xmlns=\"urn:schemas-upnp-org:service-1-0\">\
         <specVersion><major>1</major><minor>0</minor></specVersion>\
         <actionList>{}</actionList><serviceStateTable>{}</serviceStateTable></scpd>\n",
        actions.concat(),
        vars.concat()
    )
}

/// ContentDirectory:1's SCPD: Browse and the getters (no Search).
pub fn cd_scpd() -> String {
    scpd(
        &[
            action(
                "GetSearchCapabilities",
                &[arg("SearchCaps", "out", "SearchCapabilities")],
            ),
            action(
                "GetSortCapabilities",
                &[arg("SortCaps", "out", "SortCapabilities")],
            ),
            action("GetSystemUpdateID", &[arg("Id", "out", "SystemUpdateID")]),
            action(
                "Browse",
                &[
                    arg("ObjectID", "in", "A_ARG_TYPE_ObjectID"),
                    arg("BrowseFlag", "in", "A_ARG_TYPE_BrowseFlag"),
                    arg("Filter", "in", "A_ARG_TYPE_Filter"),
                    arg("StartingIndex", "in", "A_ARG_TYPE_Index"),
                    arg("RequestedCount", "in", "A_ARG_TYPE_Count"),
                    arg("SortCriteria", "in", "A_ARG_TYPE_SortCriteria"),
                    arg("Result", "out", "A_ARG_TYPE_Result"),
                    arg("NumberReturned", "out", "A_ARG_TYPE_Count"),
                    arg("TotalMatches", "out", "A_ARG_TYPE_Count"),
                    arg("UpdateID", "out", "A_ARG_TYPE_UpdateID"),
                ],
            ),
        ],
        &[
            var("TransferIDs", true, "string", &[]),
            var("A_ARG_TYPE_ObjectID", false, "string", &[]),
            var("A_ARG_TYPE_Result", false, "string", &[]),
            var(
                "A_ARG_TYPE_BrowseFlag",
                false,
                "string",
                &["BrowseMetadata", "BrowseDirectChildren"],
            ),
            var("A_ARG_TYPE_Filter", false, "string", &[]),
            var("A_ARG_TYPE_SortCriteria", false, "string", &[]),
            var("A_ARG_TYPE_Index", false, "ui4", &[]),
            var("A_ARG_TYPE_Count", false, "ui4", &[]),
            var("A_ARG_TYPE_UpdateID", false, "ui4", &[]),
            var("SearchCapabilities", false, "string", &[]),
            var("SortCapabilities", false, "string", &[]),
            var("SystemUpdateID", true, "ui4", &[]),
        ],
    )
}

/// ConnectionManager:1's SCPD.
pub fn cm_scpd() -> String {
    scpd(
        &[
            action(
                "GetProtocolInfo",
                &[
                    arg("Source", "out", "SourceProtocolInfo"),
                    arg("Sink", "out", "SinkProtocolInfo"),
                ],
            ),
            action(
                "GetCurrentConnectionIDs",
                &[arg("ConnectionIDs", "out", "CurrentConnectionIDs")],
            ),
            action(
                "GetCurrentConnectionInfo",
                &[
                    arg("ConnectionID", "in", "A_ARG_TYPE_ConnectionID"),
                    arg("RcsID", "out", "A_ARG_TYPE_RcsID"),
                    arg("AVTransportID", "out", "A_ARG_TYPE_AVTransportID"),
                    arg("ProtocolInfo", "out", "A_ARG_TYPE_ProtocolInfo"),
                    arg(
                        "PeerConnectionManager",
                        "out",
                        "A_ARG_TYPE_ConnectionManager",
                    ),
                    arg("PeerConnectionID", "out", "A_ARG_TYPE_ConnectionID"),
                    arg("Direction", "out", "A_ARG_TYPE_Direction"),
                    arg("Status", "out", "A_ARG_TYPE_ConnectionStatus"),
                ],
            ),
        ],
        &[
            var("SourceProtocolInfo", true, "string", &[]),
            var("SinkProtocolInfo", true, "string", &[]),
            var("CurrentConnectionIDs", true, "string", &[]),
            var(
                "A_ARG_TYPE_ConnectionStatus",
                false,
                "string",
                &[
                    "OK",
                    "ContentFormatMismatch",
                    "InsufficientBandwidth",
                    "UnreliableChannel",
                    "Unknown",
                ],
            ),
            var("A_ARG_TYPE_ConnectionManager", false, "string", &[]),
            var(
                "A_ARG_TYPE_Direction",
                false,
                "string",
                &["Input", "Output"],
            ),
            var("A_ARG_TYPE_ProtocolInfo", false, "string", &[]),
            var("A_ARG_TYPE_ConnectionID", false, "i4", &[]),
            var("A_ARG_TYPE_AVTransportID", false, "i4", &[]),
            var("A_ARG_TYPE_RcsID", false, "i4", &[]),
        ],
    )
}

/// Every protocol the library serves, for `GetProtocolInfo`.
pub fn source_protocol_info() -> String {
    let mut out: Vec<String> = crate::library::AudioFormat::ALL
        .iter()
        .map(|f| {
            format!(
                "http-get:*:{}:{}",
                f.mime(),
                content_features(f.dlna_profile())
            )
        })
        .collect();
    out.dedup();
    out.push("http-get:*:image/jpeg:*".into());
    out.push("http-get:*:image/png:*".into());
    out.join(",")
}

// ── SOAP ─────────────────────────────────────────────────────────────────────

/// Which service a control URL is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    ContentDirectory,
    ConnectionManager,
}

impl Service {
    pub fn urn(self) -> &'static str {
        match self {
            Self::ContentDirectory => CONTENT_DIRECTORY,
            Self::ConnectionManager => CONNECTION_MANAGER,
        }
    }
}

/// A UPnP control error, sent as a SOAP fault with HTTP 500.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    InvalidAction,
    InvalidArgs,
    NoSuchObject,
    InvalidConnectionReference,
}

impl Fault {
    pub fn code(self) -> u16 {
        match self {
            Self::InvalidAction => 401,
            Self::InvalidArgs => 402,
            Self::NoSuchObject => 701,
            Self::InvalidConnectionReference => 706,
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::InvalidAction => "Invalid Action",
            Self::InvalidArgs => "Invalid Args",
            Self::NoSuchObject => "No such object",
            Self::InvalidConnectionReference => "Invalid connection reference",
        }
    }

    pub fn envelope(self) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
             <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><s:Fault>\
             <faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>\
             <UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>{}</errorCode>\
             <errorDescription>{}</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>\n",
            self.code(),
            self.description()
        )
    }
}

/// A SOAP request: the action's name and its arguments by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub action: String,
    pub args: HashMap<String, String>,
}

/// Read a SOAP envelope. The action is the Body's first element; the
/// SOAPACTION header, when it names one, must agree.
pub fn parse_call(body: &str, soap_action: Option<&str>) -> Option<Call> {
    let doc = roxmltree::Document::parse(body.trim_start_matches('\u{feff}').trim()).ok()?;
    let body = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "Body")?;
    let call = body.children().find(|n| n.is_element())?;
    let action = call.tag_name().name().to_string();
    if let Some(h) = soap_action {
        let named = h.trim().trim_matches('"').rsplit_once('#').map(|(_, a)| a);
        if named.is_some_and(|a| a != action) {
            return None;
        }
    }
    let args = call
        .children()
        .filter(|n| n.is_element())
        .map(|n| {
            let text: String = n
                .descendants()
                .filter(|d| d.is_text())
                .filter_map(|d| d.text())
                .collect();
            (n.tag_name().name().to_string(), text)
        })
        .collect();
    Some(Call { action, args })
}

/// A SOAP response envelope with `out` arguments (values escaped here).
pub fn response(service: Service, action: &str, out: &[(&str, String)]) -> String {
    let mut s = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action}Response xmlns:u=\"{}\">",
        service.urn()
    );
    for (name, value) in out {
        let _ = write!(s, "<{name}>{}</{name}>", xml_escape(value));
    }
    let _ = writeln!(s, "</u:{action}Response></s:Body></s:Envelope>");
    s
}

/// `BrowseFlag`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowseFlag {
    Metadata,
    DirectChildren,
}

/// One Browse call, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Browse {
    pub object: String,
    pub flag: BrowseFlag,
    pub filter: Filter,
    pub start: u32,
    /// 0: all of them.
    pub count: u32,
    pub sort: Vec<Sort>,
}

impl Browse {
    pub fn parse(args: &HashMap<String, String>) -> Result<Self, Fault> {
        let get = |k: &str| args.get(k).map(|v| v.trim());
        let num = |k: &str| -> Result<u32, Fault> {
            match get(k) {
                None | Some("") => Ok(0),
                Some(v) => v.parse().map_err(|_| Fault::InvalidArgs),
            }
        };
        let flag = match get("BrowseFlag") {
            Some("BrowseMetadata") => BrowseFlag::Metadata,
            Some("BrowseDirectChildren") => BrowseFlag::DirectChildren,
            Some(_) | None => return Err(Fault::InvalidArgs),
        };
        Ok(Self {
            object: get("ObjectID").ok_or(Fault::InvalidArgs)?.to_string(),
            flag,
            filter: Filter::parse(get("Filter").unwrap_or("*")),
            start: num("StartingIndex")?,
            count: num("RequestedCount")?,
            sort: parse_sort(get("SortCriteria").unwrap_or("")),
        })
    }
}

/// What Browse answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowseResult {
    pub didl: String,
    pub returned: u32,
    pub total: u32,
}

/// Run a Browse against `catalog`. `base` is `http://host:port`, as the
/// asker's renderer will reach us.
pub fn browse(catalog: &Catalog, b: &Browse, base: &str) -> Result<BrowseResult, Fault> {
    let node = Node::parse(&b.object).ok_or(Fault::NoSuchObject)?;
    match b.flag {
        // StartingIndex "must be 0" for BrowseMetadata; being strict about
        // it would only break clients that send garbage there.
        BrowseFlag::Metadata => {
            let obj = catalog.object(&node).ok_or(Fault::NoSuchObject)?;
            Ok(BrowseResult {
                didl: didl(catalog, &[obj], base, &b.filter),
                returned: 1,
                total: 1,
            })
        }
        BrowseFlag::DirectChildren => {
            let mut kids = catalog.children(&node).ok_or(Fault::NoSuchObject)?;
            sort(&mut kids, &b.sort);
            let total = kids.len();
            let start = (b.start as usize).min(total);
            let end = match b.count {
                0 => total,
                n => start.saturating_add(n as usize).min(total),
            };
            let page = &kids[start..end];
            Ok(BrowseResult {
                didl: didl(catalog, page, base, &b.filter),
                returned: page.len() as u32,
                total: u32::try_from(total).unwrap_or(u32::MAX),
            })
        }
    }
}

// ── Filter and sort ──────────────────────────────────────────────────────────

/// An optional DIDL property a Filter can ask for. The required ones (`@id`,
/// `@parentID`, `@restricted`, `dc:title`, `upnp:class`) always come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Prop {
    Creator,
    Artist,
    Album,
    AlbumArt,
    TrackNumber,
    Genre,
    Date,
    ChildCount,
    Searchable,
    Res,
    ResSize,
    ResDuration,
    ResBitrate,
    ResSampleFrequency,
    ResBitsPerSample,
    ResChannels,
}

impl Prop {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "dc:creator" => Self::Creator,
            "upnp:artist" => Self::Artist,
            "upnp:album" => Self::Album,
            "upnp:albumArtURI" => Self::AlbumArt,
            "upnp:originalTrackNumber" => Self::TrackNumber,
            "upnp:genre" => Self::Genre,
            "dc:date" => Self::Date,
            "@childCount" | "container@childCount" => Self::ChildCount,
            "@searchable" | "container@searchable" => Self::Searchable,
            "res" => Self::Res,
            "res@size" => Self::ResSize,
            "res@duration" => Self::ResDuration,
            "res@bitrate" => Self::ResBitrate,
            "res@sampleFrequency" => Self::ResSampleFrequency,
            "res@bitsPerSample" => Self::ResBitsPerSample,
            "res@nrAudioChannels" => Self::ResChannels,
            _ => return None,
        })
    }
}

/// `Filter`: `*`, or which optional properties to include.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Filter {
    All,
    Only(HashSet<Prop>),
}

impl Filter {
    /// Unknown properties are ignored, as the spec says.
    pub fn parse(s: &str) -> Self {
        let parts: Vec<&str> = s
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.is_empty() || parts.contains(&"*") {
            return Self::All;
        }
        let mut props: HashSet<Prop> = parts.iter().filter_map(|p| Prop::parse(p)).collect();
        // A res attribute is no use without the res.
        if props.iter().any(|p| match p {
            Prop::ResSize
            | Prop::ResDuration
            | Prop::ResBitrate
            | Prop::ResSampleFrequency
            | Prop::ResBitsPerSample
            | Prop::ResChannels => true,
            Prop::Creator
            | Prop::Artist
            | Prop::Album
            | Prop::AlbumArt
            | Prop::TrackNumber
            | Prop::Genre
            | Prop::Date
            | Prop::ChildCount
            | Prop::Searchable
            | Prop::Res => false,
        }) {
            props.insert(Prop::Res);
        }
        Self::Only(props)
    }

    pub fn wants(&self, p: Prop) -> bool {
        match self {
            Self::All => true,
            Self::Only(set) => set.contains(&p),
        }
    }
}

/// A property we can sort on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Title,
    Date,
    Album,
    Artist,
    TrackNumber,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sort {
    pub key: SortKey,
    pub ascending: bool,
}

/// `+dc:title,-dc:date`. Properties we can't sort on are skipped rather
/// than refused (fault 709): a listing in our order beats an error.
pub fn parse_sort(s: &str) -> Vec<Sort> {
    s.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            let (ascending, name) = match p.as_bytes()[0] {
                b'-' => (false, &p[1..]),
                b'+' => (true, &p[1..]),
                _ => (true, p),
            };
            let key = match name.trim() {
                "dc:title" => SortKey::Title,
                "dc:date" => SortKey::Date,
                "upnp:album" => SortKey::Album,
                "upnp:artist" | "dc:creator" => SortKey::Artist,
                "upnp:originalTrackNumber" => SortKey::TrackNumber,
                _ => return None,
            };
            Some(Sort { key, ascending })
        })
        .collect()
}

/// A sortable value of `obj` (strings case-folded).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum SortValue {
    Missing,
    Number(u32),
    Text(String),
}

fn sort_value(obj: &Object<'_>, key: SortKey) -> SortValue {
    let text = |s: &str| SortValue::Text(s.to_lowercase());
    let opt = |s: Option<&str>| s.map_or(SortValue::Missing, text);
    match key {
        SortKey::Title => text(obj.title()),
        SortKey::Date => opt(obj.album().and_then(|a| a.date.as_deref())),
        SortKey::Album => opt(obj.album().map(|a| a.title.as_str())),
        SortKey::Artist => match obj {
            Object::Track { track, .. } => text(&track.artist),
            Object::Artist(a) => text(&a.name),
            Object::Album(_, a) => text(&a.artist),
            Object::Root | Object::Folder(_) | Object::Playlist(_) => SortValue::Missing,
        },
        SortKey::TrackNumber => match obj {
            Object::Track { track, .. } => {
                track.number.map_or(SortValue::Missing, SortValue::Number)
            }
            Object::Root
            | Object::Folder(_)
            | Object::Artist(_)
            | Object::Album(..)
            | Object::Playlist(_) => SortValue::Missing,
        },
    }
}

/// Stable: ties keep the library's own order.
fn sort(objs: &mut [Object<'_>], by: &[Sort]) {
    if by.is_empty() {
        return;
    }
    objs.sort_by(|a, b| {
        by.iter()
            .map(|s| {
                let o = sort_value(a, s.key).cmp(&sort_value(b, s.key));
                if s.ascending { o } else { o.reverse() }
            })
            .find(|o| o.is_ne())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

// ── DIDL-Lite ────────────────────────────────────────────────────────────────

const DIDL_OPEN: &str = "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
     xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
     xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\" \
     xmlns:dlna=\"urn:schemas-dlna-org:metadata-1-0/\">";

/// `dc:date` is an ISO 8601 date: a bare year becomes its first day.
fn didl_date(d: &str) -> String {
    if d.len() == 4 {
        format!("{d}-01-01")
    } else {
        d.to_string()
    }
}

/// A DIDL-Lite document describing `objs`.
pub fn didl(catalog: &Catalog, objs: &[Object<'_>], base: &str, filter: &Filter) -> String {
    let e = xml_escape;
    let mut s = String::from(DIDL_OPEN);
    for obj in objs {
        let node = obj.node();
        let (id, parent) = (node.id(), node.parent_id());
        let class = obj.class();
        let tag = |s: &mut String, name: &str, value: &str, p: Prop| {
            if filter.wants(p) {
                let _ = write!(s, "<{name}>{}</{name}>", e(value));
            }
        };
        match obj {
            Object::Root
            | Object::Folder(_)
            | Object::Artist(_)
            | Object::Album(..)
            | Object::Playlist(_) => {
                let _ = write!(
                    s,
                    "<container id=\"{}\" parentID=\"{}\" restricted=\"1\"",
                    e(&id.0),
                    e(&parent.0)
                );
                if filter.wants(Prop::Searchable) {
                    s.push_str(" searchable=\"0\"");
                }
                if let (true, Some(n)) = (filter.wants(Prop::ChildCount), catalog.child_count(obj))
                {
                    let _ = write!(s, " childCount=\"{n}\"");
                }
                let _ = write!(
                    s,
                    "><dc:title>{}</dc:title><upnp:class>{}</upnp:class>",
                    e(obj.title()),
                    class.as_upnp()
                );
                if let Object::Album(_, a) = obj {
                    tag(&mut s, "dc:creator", &a.artist, Prop::Creator);
                    tag(&mut s, "upnp:artist", &a.artist, Prop::Artist);
                    if let Some(g) = &a.genre {
                        tag(&mut s, "upnp:genre", g, Prop::Genre);
                    }
                    if let Some(d) = &a.date {
                        tag(&mut s, "dc:date", &didl_date(d), Prop::Date);
                    }
                    if let Some(art) = art_path(a) {
                        tag(
                            &mut s,
                            "upnp:albumArtURI",
                            &format!("{base}{art}"),
                            Prop::AlbumArt,
                        );
                    }
                }
                s.push_str("</container>");
            }
            Object::Track { track, album, .. } => {
                let _ = write!(
                    s,
                    "<item id=\"{}\" parentID=\"{}\" restricted=\"1\"><dc:title>{}</dc:title><upnp:class>{}</upnp:class>",
                    e(&id.0),
                    e(&parent.0),
                    e(&track.title),
                    UpnpClass::Track.as_upnp()
                );
                tag(&mut s, "dc:creator", &track.artist, Prop::Creator);
                tag(&mut s, "upnp:artist", &track.artist, Prop::Artist);
                tag(&mut s, "upnp:album", &album.title, Prop::Album);
                if let Some(n) = track.number {
                    tag(
                        &mut s,
                        "upnp:originalTrackNumber",
                        &n.to_string(),
                        Prop::TrackNumber,
                    );
                }
                if let Some(g) = track.tags.genre.as_ref().or(album.genre.as_ref()) {
                    tag(&mut s, "upnp:genre", g, Prop::Genre);
                }
                if let Some(d) = track.tags.date.as_ref().or(album.date.as_ref()) {
                    tag(&mut s, "dc:date", &didl_date(d), Prop::Date);
                }
                if let Some(art) = art_path(album) {
                    tag(
                        &mut s,
                        "upnp:albumArtURI",
                        &format!("{base}{art}"),
                        Prop::AlbumArt,
                    );
                }
                if filter.wants(Prop::Res) {
                    s.push_str("<res");
                    let mut attr = |name: &str, value: Option<String>, p: Prop| {
                        if let (true, Some(v)) = (filter.wants(p), value) {
                            let _ = write!(s, " {name}=\"{}\"", e(&v));
                        }
                    };
                    let t = &track.tags;
                    attr("size", Some(track.size.to_string()), Prop::ResSize);
                    attr(
                        "duration",
                        t.duration_ms.map(format_duration),
                        Prop::ResDuration,
                    );
                    attr(
                        "bitrate",
                        t.bitrate_kbps.map(|k| res_bitrate(k).to_string()),
                        Prop::ResBitrate,
                    );
                    attr(
                        "sampleFrequency",
                        t.sample_rate.map(|r| r.to_string()),
                        Prop::ResSampleFrequency,
                    );
                    attr(
                        "bitsPerSample",
                        t.bit_depth.map(|b| b.to_string()),
                        Prop::ResBitsPerSample,
                    );
                    attr(
                        "nrAudioChannels",
                        t.channels.map(|c| c.to_string()),
                        Prop::ResChannels,
                    );
                    let _ = write!(
                        s,
                        " protocolInfo=\"http-get:*:{}:{}\">{}</res>",
                        track.format.mime(),
                        content_features(track.format.dlna_profile()),
                        e(&format!("{base}{}", media_path(track)))
                    );
                }
                s.push_str("</item>");
            }
        }
    }
    s.push_str("</DIDL-Lite>");
    s
}

/// `res@bitrate` is bytes per second; a tag's kbps can be anything (u64,
/// so a garbage one can't overflow).
fn res_bitrate(kbps: u32) -> u64 {
    u64::from(kbps) * 1000 / 8
}

/// The id of an album's container under Albums, for upload results.
pub fn album_id(key: crate::library::AlbumKey) -> crate::model::ObjectId {
    Node::Album(AlbumVia::Albums, key).id()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters() {
        assert_eq!(Filter::parse("*"), Filter::All);
        assert_eq!(Filter::parse(""), Filter::All);
        assert_eq!(Filter::parse("dc:title, *"), Filter::All);
        let f = Filter::parse("dc:title,upnp:class,res@duration,upnp:albumArtURI,bogus:x");
        assert!(f.wants(Prop::Res), "res@duration implies res");
        assert!(f.wants(Prop::ResDuration) && f.wants(Prop::AlbumArt));
        assert!(!f.wants(Prop::ResSize) && !f.wants(Prop::Artist) && !f.wants(Prop::ChildCount));
        assert!(Filter::parse("@childCount").wants(Prop::ChildCount));
    }

    #[test]
    fn sort_criteria() {
        assert_eq!(
            parse_sort("+upnp:artist,-dc:date, dc:title,+upnp:bogus"),
            vec![
                Sort {
                    key: SortKey::Artist,
                    ascending: true
                },
                Sort {
                    key: SortKey::Date,
                    ascending: false
                },
                Sort {
                    key: SortKey::Title,
                    ascending: true
                },
            ]
        );
        assert!(parse_sort("").is_empty());
    }

    #[test]
    fn soap_calls_parse_by_local_name() {
        let body = r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><ObjectID>albums$00&amp;</ObjectID><BrowseFlag>BrowseDirectChildren</BrowseFlag><Filter>*</Filter><StartingIndex>5</StartingIndex><RequestedCount>10</RequestedCount><SortCriteria></SortCriteria></u:Browse></s:Body></s:Envelope>"#;
        let call = parse_call(
            body,
            Some("\"urn:schemas-upnp-org:service:ContentDirectory:1#Browse\""),
        )
        .unwrap();
        assert_eq!(call.action, "Browse");
        let b = Browse::parse(&call.args).unwrap();
        assert_eq!(
            (b.object.as_str(), b.flag, b.start, b.count),
            ("albums$00&", BrowseFlag::DirectChildren, 5, 10)
        );
        assert_eq!(
            parse_call(body, Some("urn:x#Search")),
            None,
            "header and body disagree"
        );
        let mut args = call.args.clone();
        args.insert("BrowseFlag".into(), "BrowseEverything".into());
        assert_eq!(Browse::parse(&args), Err(Fault::InvalidArgs));
        args.insert("BrowseFlag".into(), "BrowseMetadata".into());
        args.insert("StartingIndex".into(), "-1".into());
        assert_eq!(Browse::parse(&args), Err(Fault::InvalidArgs));
        args.remove("ObjectID");
        args.insert("StartingIndex".into(), "0".into());
        assert_eq!(Browse::parse(&args), Err(Fault::InvalidArgs));
    }

    #[test]
    fn res_bitrates_are_bytes_and_never_overflow() {
        assert_eq!(res_bitrate(320), 40_000);
        assert_eq!(res_bitrate(1411), 176_375);
        assert_eq!(res_bitrate(u32::MAX), u64::from(u32::MAX) * 125);
    }

    #[test]
    fn soap_answers_with_forbidden_characters_still_parse() {
        let didl = "<DIDL-Lite><item><dc:title>bad\u{1}title\u{b}</dc:title></item></DIDL-Lite>";
        let r = response(
            Service::ContentDirectory,
            "Browse",
            &[("Result", didl.into()), ("NumberReturned", "1".into())],
        );
        let doc = roxmltree::Document::parse(&r).unwrap();
        let result = doc
            .descendants()
            .find(|n| n.has_tag_name("Result"))
            .and_then(|n| n.text())
            .unwrap();
        assert!(result.contains("<dc:title>badtitle</dc:title>"), "{result}");
    }

    #[test]
    fn faults_and_responses_are_well_formed() {
        let f = Fault::NoSuchObject.envelope();
        assert!(roxmltree::Document::parse(&f).is_ok());
        assert!(f.contains("<errorCode>701</errorCode>"));
        let r = response(
            Service::ContentDirectory,
            "GetSystemUpdateID",
            &[("Id", "7".into())],
        );
        assert!(r.contains("<u:GetSystemUpdateIDResponse xmlns:u=\"urn:schemas-upnp-org:service:ContentDirectory:1\"><Id>7</Id>"));
        for doc in [description("a & <b>", "uuid:x"), cd_scpd(), cm_scpd()] {
            roxmltree::Document::parse(&doc).unwrap();
        }
        assert!(
            description("a & <b>", "uuid:x")
                .contains("<friendlyName>a &amp; &lt;b&gt;</friendlyName>")
        );
        assert!(source_protocol_info().starts_with("http-get:*:audio/flac:DLNA.ORG_OP=01;"));
        assert!(
            source_protocol_info().contains("http-get:*:audio/mpeg:DLNA.ORG_PN=MP3;DLNA.ORG_OP=01")
        );
    }
}
