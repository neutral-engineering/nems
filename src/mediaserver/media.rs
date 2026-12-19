//! `/media/<track>.<ext>` and `/media/art/<album>`: indexed files only,
//! looked up by key (no path from a client ever reaches the filesystem),
//! with byte ranges, HEAD, and the DLNA headers renderers look for.

use std::io::SeekFrom;
use std::path::Path;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tracing::debug;

use crate::library::{AlbumArt, AlbumKey, ImageFormat, Library, TrackKey, embedded_picture};

use super::cds::content_features;

const CHUNK: usize = 64 * 1024;

/// One `Range: bytes=…` spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteRange {
    /// `bytes=500-999`
    Span(u64, u64),
    /// `bytes=500-`
    From(u64),
    /// `bytes=-500`: the last 500.
    Suffix(u64),
}

/// What to send for a file of some length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ranged {
    Full,
    /// Inclusive, as `Content-Range` says it.
    Partial {
        start: u64,
        end: u64,
    },
    Unsatisfiable,
}

/// A single byte range, or `None` to serve the whole file: no header, or
/// one we don't do (another unit, several ranges, garbage) — RFC 9110 lets
/// a server ignore any Range it won't honour.
pub fn parse_range(h: Option<&str>) -> Option<ByteRange> {
    let spec = h?.trim().strip_prefix("bytes=")?.trim();
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let num = |s: &str| -> Option<u64> {
        let s = s.trim();
        (!s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    match (a.trim().is_empty(), b.trim().is_empty()) {
        (true, true) => None,
        (true, false) => num(b).map(ByteRange::Suffix),
        (false, true) => num(a).map(ByteRange::From),
        (false, false) => {
            let (a, b) = (num(a)?, num(b)?);
            (a <= b).then_some(ByteRange::Span(a, b))
        }
    }
}

pub fn resolve(range: Option<ByteRange>, len: u64) -> Ranged {
    let Some(range) = range else {
        return Ranged::Full;
    };
    let (start, end) = match range {
        ByteRange::Span(a, b) => (a, b.min(len.saturating_sub(1))),
        ByteRange::From(a) => (a, len.saturating_sub(1)),
        ByteRange::Suffix(0) => return Ranged::Unsatisfiable,
        ByteRange::Suffix(n) => (len.saturating_sub(n), len.saturating_sub(1)),
    };
    if len == 0 || start >= len {
        Ranged::Unsatisfiable
    } else {
        Ranged::Partial { start, end }
    }
}

/// Serve `path` as `mime`, honouring Range and HEAD.
pub async fn serve_file(
    path: &Path,
    mime: &str,
    method: &Method,
    headers: &HeaderMap,
    extra: &[(header::HeaderName, HeaderValue)],
) -> Response {
    let mut file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(e) => {
            debug!("{}: {e}", path.display());
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let len = match file.metadata().await {
        Ok(m) => m.len(),
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let range = parse_range(headers.get(header::RANGE).and_then(|v| v.to_str().ok()));
    let (status, start, count) = match resolve(range, len) {
        Ranged::Full => (StatusCode::OK, 0, len),
        Ranged::Partial { start, end } => (StatusCode::PARTIAL_CONTENT, start, end - start + 1),
        Ranged::Unsatisfiable => {
            let mut r = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            let h = r.headers_mut();
            h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{len}")) {
                h.insert(header::CONTENT_RANGE, v);
            }
            return r;
        }
    };

    let body = if *method == Method::HEAD || count == 0 {
        Body::empty()
    } else {
        if start > 0 && file.seek(SeekFrom::Start(start)).await.is_err() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Body::from_stream(stream::unfold(
            (file, count),
            |(mut file, left)| async move {
                if left == 0 {
                    return None;
                }
                let mut buf = vec![0u8; CHUNK.min(usize::try_from(left).unwrap_or(CHUNK))];
                match file.read(&mut buf).await {
                    Ok(0) => None, // the file shrank under us: end early
                    Ok(n) => {
                        buf.truncate(n);
                        Some((
                            Ok::<_, std::io::Error>(Bytes::from(buf)),
                            (file, left - n as u64),
                        ))
                    }
                    Err(e) => Some((Err(e), (file, 0))),
                }
            },
        ))
    };

    let mut r = Response::new(body);
    *r.status_mut() = status;
    let h = r.headers_mut();
    if let Ok(v) = HeaderValue::from_str(mime) {
        h.insert(header::CONTENT_TYPE, v);
    }
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(count));
    if status == StatusCode::PARTIAL_CONTENT {
        let end = start + count - 1;
        if let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{end}/{len}")) {
            h.insert(header::CONTENT_RANGE, v);
        }
    }
    for (k, v) in extra {
        h.insert(k.clone(), v.clone());
    }
    r
}

fn dlna_headers(
    headers: &HeaderMap,
    features: &str,
    mode: &'static str,
) -> Vec<(header::HeaderName, HeaderValue)> {
    let mut out = vec![(
        header::HeaderName::from_static("transfermode.dlna.org"),
        HeaderValue::from_static(mode),
    )];
    // Only when asked (`getcontentFeatures.dlna.org: 1`), as DLNA has it.
    if headers.contains_key("getcontentfeatures.dlna.org")
        && let Ok(v) = HeaderValue::from_str(features)
    {
        out.push((
            header::HeaderName::from_static("contentfeatures.dlna.org"),
            v,
        ));
    }
    out
}

/// `/media/<track>.<ext>`.
pub async fn track(
    library: &Library,
    name: &str,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    let Some(key) = crate::library::parse_media_name::<TrackKey>(name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let index = library.index();
    let Some(track) = index.track(&key) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let features = content_features(track.format.dlna_profile());
    let extra = dlna_headers(headers, &features, "Streaming");
    serve_file(
        &library.path_of(&track.rel),
        track.format.mime(),
        method,
        headers,
        &extra,
    )
    .await
}

/// Headers every picture we serve carries: versioned URLs cache long, and
/// nothing is ever sniffed into something scriptable.
fn image_headers(
    headers: &HeaderMap,
    format: ImageFormat,
) -> Vec<(header::HeaderName, HeaderValue)> {
    let profile = match format {
        ImageFormat::Jpeg => "DLNA.ORG_PN=JPEG_LRG;DLNA.ORG_OP=01;DLNA.ORG_CI=0",
        ImageFormat::Png => "DLNA.ORG_PN=PNG_LRG;DLNA.ORG_OP=01;DLNA.ORG_CI=0",
    };
    let mut out = dlna_headers(headers, profile, "Interactive");
    out.push((
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=86400"),
    ));
    out.push((
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    ));
    out.push((
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    ));
    out
}

/// An album's cover: the file beside it, or the picture inside a track.
pub async fn art(
    library: &Library,
    key: AlbumKey,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    let index = library.index();
    let Some(art) = index.album(&key).and_then(|a| a.art.clone()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match art {
        AlbumArt::File { rel, format, .. } => {
            let extra = image_headers(headers, format);
            serve_file(
                &library.path_of(&rel),
                format.mime(),
                method,
                headers,
                &extra,
            )
            .await
        }
        AlbumArt::Embedded { track, .. } => {
            let Some(t) = index.track(&track) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let path = library.path_of(&t.rel);
            let picture = tokio::task::spawn_blocking(move || embedded_picture(&path)).await;
            let Ok(Some((format, bytes))) = picture else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let mut r = if *method == Method::HEAD {
                let mut r = Response::new(Body::empty());
                r.headers_mut()
                    .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
                r
            } else {
                Response::new(Body::from(bytes))
            };
            let h = r.headers_mut();
            h.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(format.mime()),
            );
            for (k, v) in image_headers(headers, format) {
                h.insert(k, v);
            }
            r
        }
    }
}

/// `/media/art/<album>[.<ext>]`.
pub async fn art_named(
    library: &Library,
    name: &str,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    match crate::library::parse_media_name::<AlbumKey>(name) {
        Some(key) => art(library, key, method, headers).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_parse_as_rfc_9110_has_them() {
        let p = |s: &str| parse_range(Some(s));
        assert_eq!(p("bytes=0-499"), Some(ByteRange::Span(0, 499)));
        assert_eq!(p("bytes=500-"), Some(ByteRange::From(500)));
        assert_eq!(p("bytes=-500"), Some(ByteRange::Suffix(500)));
        assert_eq!(p(" bytes= 7 - 9 "), Some(ByteRange::Span(7, 9)));
        // Ignored (whole file): another unit, several ranges, nonsense.
        for s in [
            "items=0-1",
            "bytes=0-1,5-6",
            "bytes=5-1",
            "bytes=-",
            "bytes=a-b",
            "bytes=1",
            "bytes=+1-2",
            "",
        ] {
            assert_eq!(p(s), None, "{s:?}");
        }
        assert_eq!(parse_range(None), None);
    }

    #[test]
    fn ranges_resolve_against_the_length() {
        use ByteRange::*;
        assert_eq!(resolve(None, 100), Ranged::Full);
        assert_eq!(
            resolve(Some(Span(0, 9)), 100),
            Ranged::Partial { start: 0, end: 9 }
        );
        assert_eq!(
            resolve(Some(Span(90, 500)), 100),
            Ranged::Partial { start: 90, end: 99 }
        );
        assert_eq!(
            resolve(Some(From(0)), 100),
            Ranged::Partial { start: 0, end: 99 }
        );
        assert_eq!(
            resolve(Some(From(99)), 100),
            Ranged::Partial { start: 99, end: 99 }
        );
        assert_eq!(resolve(Some(From(100)), 100), Ranged::Unsatisfiable);
        assert_eq!(resolve(Some(Span(100, 200)), 100), Ranged::Unsatisfiable);
        assert_eq!(
            resolve(Some(Suffix(10)), 100),
            Ranged::Partial { start: 90, end: 99 }
        );
        assert_eq!(
            resolve(Some(Suffix(1000)), 100),
            Ranged::Partial { start: 0, end: 99 }
        );
        assert_eq!(resolve(Some(Suffix(0)), 100), Ranged::Unsatisfiable);
        assert_eq!(resolve(Some(From(0)), 0), Ranged::Unsatisfiable);
    }
}
