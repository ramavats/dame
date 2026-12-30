use std::time::{Duration, SystemTime};

use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, DATE, ETAG, HeaderMap,
    HeaderName, HeaderValue, IF_RANGE, LAST_MODIFIED, LOCATION, RANGE, RETRY_AFTER,
    TRANSFER_ENCODING,
};
use reqwest::{Client, Response, StatusCode, Url, Version};

use crate::{Error, Result};

const MAX_REDIRECTS: usize = 10;

/// `http1` gives every request its own connection. HTTP/2 would put them all on
/// one, which defeats the purpose of segments.
pub(crate) fn client(
    connect_timeout: Duration,
    read_timeout: Duration,
    http1: bool,
) -> Result<Client> {
    let builder = Client::builder();
    let builder = if http1 { builder.http1_only() } else { builder };
    Ok(builder
        .user_agent(concat!("dame/", env!("CARGO_PKG_VERSION")))
        // Followed by hand in `get`, so custom headers never reach another origin.
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .read_timeout(read_timeout)
        .build()?)
}

/// URL without credentials, query or fragment, safe for logs and listings.
pub fn redact(url: &str) -> String {
    let Ok(mut u) = Url::parse(url) else {
        return "<invalid URL>".into();
    };
    let _ = u.set_username("");
    let _ = u.set_password(None);
    let had_query = u.query().is_some();
    u.set_query(None);
    u.set_fragment(None);
    format!("{u}{}", if had_query { "?…" } else { "" })
}

pub(crate) fn parse_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|e| Error::InvalidInput(format!("invalid URL: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::InvalidInput(format!(
            "unsupported URL scheme '{}'",
            url.scheme()
        )));
    }
    Ok(url)
}

/// Validate custom headers, refusing the ones the engine has to control.
pub(crate) fn parse_headers(headers: &[(String, String)]) -> Result<HeaderMap> {
    const RESERVED: &[&str] = &[
        "range",
        "if-range",
        "accept-encoding",
        "host",
        "content-length",
        "transfer-encoding",
        "connection",
    ];
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let key = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| Error::InvalidInput(format!("invalid header name '{name}'")))?;
        if RESERVED.contains(&key.as_str()) {
            return Err(Error::InvalidInput(format!(
                "header '{key}' is managed by the download engine"
            )));
        }
        let mut value = HeaderValue::from_str(value)
            .map_err(|_| Error::InvalidInput(format!("invalid value for header '{key}'")))?;
        value.set_sensitive(true);
        map.append(key, value);
    }
    Ok(map)
}

/// GET, optionally resuming from `(offset, validator)`.
pub(crate) async fn get(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    resume: Option<(u64, &str)>,
) -> Result<Response> {
    let mut current = url.clone();
    let mut headers = headers.clone();
    for _ in 0..=MAX_REDIRECTS {
        let mut req = client
            .get(current.clone())
            .headers(headers.clone())
            // Byte offsets only make sense on the unencoded resource.
            .header(ACCEPT_ENCODING, "identity");
        if let Some((offset, validator)) = resume {
            req = req
                .header(RANGE, format!("bytes={offset}-"))
                .header(IF_RANGE, validator);
        }
        let resp = req.send().await?;
        if !matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Ok(resp);
        }
        let next = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| std::str::from_utf8(v.as_bytes()).ok())
            .and_then(|v| current.join(v).ok())
            .ok_or_else(|| Error::Redirect("missing or invalid Location".into()))?;
        current = check_redirect(&current, next, &mut headers)?;
    }
    Err(Error::Redirect(format!("more than {MAX_REDIRECTS} hops")))
}

fn check_redirect(from: &Url, mut to: Url, headers: &mut HeaderMap) -> Result<Url> {
    if !matches!(to.scheme(), "http" | "https") {
        return Err(Error::Redirect(format!(
            "unsupported scheme '{}'",
            to.scheme()
        )));
    }
    if from.scheme() == "https" && to.scheme() == "http" {
        return Err(Error::Redirect("HTTPS to unencrypted HTTP".into()));
    }
    if from.origin() != to.origin() {
        headers.clear();
    }
    // Credentials picked by a server are not the user's.
    let _ = to.set_username("");
    let _ = to.set_password(None);
    tracing::debug!(to = %redact(to.as_str()), "following redirect");
    Ok(to)
}

/// What a full (200) response says about the resource.
#[derive(Debug)]
pub(crate) struct Meta {
    pub len: Option<u64>,
    pub validator: Option<String>,
    pub encoding: Option<String>,
    /// The end of the body can be told apart from a dropped connection.
    pub delimited: bool,
}

pub(crate) fn meta(resp: &Response) -> Meta {
    let h = resp.headers();
    let len = text(h, CONTENT_LENGTH).and_then(|v| v.parse().ok());
    Meta {
        len,
        validator: validator(h),
        encoding: encoding(h),
        delimited: len.is_some()
            || h.contains_key(TRANSFER_ENCODING)
            || resp.version() >= Version::HTTP_2,
    }
}

fn text(h: &HeaderMap, name: HeaderName) -> Option<&str> {
    h.get(name)?.to_str().ok().map(str::trim)
}

fn encoding(h: &HeaderMap) -> Option<String> {
    text(h, CONTENT_ENCODING)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("identity"))
        .map(str::to_string)
}

/// A validator strong enough to prove the bytes are unchanged (RFC 9110, 8.8).
fn validator(h: &HeaderMap) -> Option<String> {
    if let Some(tag) = text(h, ETAG).filter(|t| t.starts_with('"')) {
        return Some(tag.into());
    }
    // A resource can change twice within one second, so Last-Modified is only
    // trustworthy if it is at least a second older than the response.
    let modified = text(h, LAST_MODIFIED)?;
    let lm = httpdate::parse_http_date(modified).ok()?;
    let date = httpdate::parse_http_date(text(h, DATE)?).ok()?;
    (date.duration_since(lm).ok()? >= Duration::from_secs(1)).then(|| modified.into())
}

#[derive(Debug)]
pub(crate) enum ResumeReply {
    /// The body continues at the offset; the full resource has this length.
    Append { total: Option<u64> },
    /// The body is the whole resource from byte zero.
    Full(&'static str),
    /// The partial data cannot be continued; request the resource again.
    Restart(String),
}

pub(crate) fn status_error(status: StatusCode, h: &HeaderMap) -> Error {
    let retry_after = text(h, RETRY_AFTER).and_then(|v| {
        v.parse().map(Duration::from_secs).ok().or_else(|| {
            let when = httpdate::parse_http_date(v).ok()?;
            when.duration_since(SystemTime::now()).ok()
        })
    });
    Error::HttpStatus {
        status: status.as_u16(),
        retry_after,
    }
}

/// Decide what a reply to a range request really is, without trusting `Accept-Ranges`.
pub(crate) fn check_resume(
    status: StatusCode,
    h: &HeaderMap,
    offset: u64,
    expected: Option<u64>,
    stored_validator: &str,
) -> Result<ResumeReply> {
    match status {
        StatusCode::OK => Ok(ResumeReply::Full(
            "the file changed or the server stopped supporting resume",
        )),
        StatusCode::RANGE_NOT_SATISFIABLE => Ok(ResumeReply::Restart(
            "the server rejected the resume position".into(),
        )),
        StatusCode::PARTIAL_CONTENT => {
            Ok(match check_partial(h, offset, expected, stored_validator) {
                Ok(total) => ResumeReply::Append { total },
                Err(why) => ResumeReply::Restart(why.into()),
            })
        }
        _ => Err(status_error(status, h)),
    }
}

/// After a changed link, silence is not enough: the reply itself must name the file
/// version and size that are already on disk.
pub(crate) fn proves_same(h: &HeaderMap, expected: Option<u64>, stored_validator: &str) -> bool {
    let total = text(h, CONTENT_RANGE)
        .and_then(parse_content_range)
        .and_then(|r| r.2);
    let name = match stored_validator.starts_with('"') {
        true => ETAG,
        false => LAST_MODIFIED,
    };
    expected.is_some() && total == expected && text(h, name) == Some(stored_validator)
}

fn check_partial(
    h: &HeaderMap,
    offset: u64,
    expected: Option<u64>,
    stored_validator: &str,
) -> Result<Option<u64>, &'static str> {
    if encoding(h).is_some() {
        return Err("the server compressed the resumed part");
    }
    let (start, end, total) = text(h, CONTENT_RANGE)
        .and_then(parse_content_range)
        .ok_or("the server sent a missing or invalid Content-Range")?;
    if start != offset {
        return Err("the server resumed from the wrong position");
    }
    if let (Some(e), Some(t)) = (expected, total)
        && e != t
    {
        return Err("the file size changed");
    }
    if let Some(t) = total.or(expected)
        && end + 1 != t
    {
        return Err("the server sent only part of the remaining data");
    }
    if let Some(len) = text(h, CONTENT_LENGTH)
        && len.parse() != Ok(end - start + 1)
    {
        return Err("Content-Length and Content-Range disagree");
    }
    let current = if stored_validator.starts_with('"') {
        text(h, ETAG)
    } else {
        text(h, LAST_MODIFIED)
    };
    if current.is_some_and(|c| c != stored_validator) {
        return Err("the file changed on the server");
    }
    Ok(total.or(expected))
}

/// `bytes 5-9/10` or `bytes 5-9/*`.
fn parse_content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let (unit, rest) = v.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = rest.trim().split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end): (u64, u64) = (start.parse().ok()?, end.parse().ok()?);
    let total = match total {
        "*" => None,
        t => Some(t.parse().ok()?),
    };
    (start <= end && end < u64::MAX && total.is_none_or(|t| end < t)).then_some((start, end, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(list: &[(&'static str, &str)]) -> HeaderMap {
        list.iter()
            .map(|(k, v)| (HeaderName::from_static(k), v.parse().unwrap()))
            .collect()
    }

    #[test]
    fn content_range() {
        for (raw, want) in [
            ("bytes 5-9/10", Some((5, 9, Some(10)))),
            ("bytes 5-9/*", Some((5, 9, None))),
            ("bytes 9-5/10", None),
            ("bytes 5-10/10", None),
            ("bytes */10", None),
            ("items 0-1/2", None),
            ("bytes 0-18446744073709551615/*", None),
            ("nonsense", None),
        ] {
            assert_eq!(parse_content_range(raw), want, "{raw}");
        }
    }

    #[test]
    fn only_strong_validators_count() {
        let date = "Tue, 29 Dec 2026 10:00:00 GMT";
        let older = "Tue, 29 Dec 2026 09:00:00 GMT";
        assert_eq!(validator(&headers(&[("etag", "\"a\"")])).unwrap(), "\"a\"");
        assert_eq!(validator(&headers(&[("etag", "W/\"a\"")])), None);
        assert_eq!(
            validator(&headers(&[("last-modified", older), ("date", date)])).unwrap(),
            older
        );
        assert_eq!(
            validator(&headers(&[("last-modified", date), ("date", date)])),
            None
        );
        assert_eq!(validator(&headers(&[("last-modified", older)])), None);
    }

    #[test]
    fn redirects() {
        let url = |s| Url::parse(s).unwrap();
        let secret = || headers(&[("authorization", "x"), ("x-api-key", "y")]);

        let mut h = secret();
        check_redirect(&url("https://a/1"), url("https://a/2"), &mut h).unwrap();
        assert_eq!(h.len(), 2);

        check_redirect(&url("https://a/1"), url("https://b/1"), &mut h).unwrap();
        assert!(h.is_empty());

        let mut h = secret();
        assert!(check_redirect(&url("https://a/1"), url("http://a/1"), &mut h).is_err());
        assert!(check_redirect(&url("https://a/1"), url("file:///etc/passwd"), &mut h).is_err());
        let to = check_redirect(&url("https://a/1"), url("https://u:p@a/2"), &mut h).unwrap();
        assert_eq!(to.as_str(), "https://a/2");
    }

    #[test]
    fn redaction() {
        assert_eq!(redact("https://u:p@h/f.zip?token=1#x"), "https://h/f.zip?…");
    }

    #[test]
    fn engine_headers_cannot_be_overridden() {
        assert!(parse_headers(&[("Range".into(), "bytes=0-1".into())]).is_err());
        assert!(parse_headers(&[("X-Key".into(), "a\r\nb: c".into())]).is_err());
        assert!(parse_headers(&[("X-Key".into(), "ok".into())]).is_ok());
    }
}
