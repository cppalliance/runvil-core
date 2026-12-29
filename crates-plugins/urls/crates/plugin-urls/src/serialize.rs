//! RFC 3986 URI and relative-reference serialization from [`UrlParts`] using
//! `fluent-uri` encoders, Boost.URL's automatic path shielding, and
//! `UriRef::builder()` validation.

use std::fmt::Write as _;

use fluent_uri::UriRef;
use fluent_uri::component::Scheme;
use fluent_uri::pct_enc::encoder::{Fragment, Path, Query, RegName, Userinfo};
use fluent_uri::pct_enc::{EStr, EString, Encoder, Table};

use crate::model::{QueryParam, UrlError, UrlParts};

/// Sub-encoder of [`Userinfo`] that also percent-encodes `:`.
struct UserinfoNoColon;

impl Encoder for UserinfoNoColon {
    const TABLE: &'static Table = &Userinfo::TABLE.sub(&Table::new(b":"));
}

/// Sub-encoder of [`Path`] that percent-encodes `/` (RFC 3986 `pchar`).
struct Segment;

impl Encoder for Segment {
    const TABLE: &'static Table = &Path::TABLE.sub(&Table::new(b"/"));
}

/// Sub-encoder of [`Segment`] that also percent-encodes `:` (`segment-nz-nc`).
struct SegmentNoColon;

impl Encoder for SegmentNoColon {
    const TABLE: &'static Table = &Segment::TABLE.sub(&Table::new(b":"));
}

/// Sub-encoder of [`Query`] that percent-encodes `&`, `=`, `+`, and space.
struct QueryParamEncoder;

impl Encoder for QueryParamEncoder {
    const TABLE: &'static Table = &Query::TABLE.sub(&Table::new(b"&=+"));
}

/// Serializes [`UrlParts`] into a valid RFC 3986 URI or relative reference
/// string with uppercase hex percent-encoding.
///
/// # Errors
/// Returns [`UrlError`] if any component violates RFC 3986 syntax or
/// authority/path invariants.
pub(crate) fn serialize_url(parts: &UrlParts) -> Result<String, UrlError> {
    let scheme_lower = match &parts.scheme {
        Some(raw) => {
            let valid = Scheme::new(raw)
                .ok_or_else(|| UrlError::new(format!("invalid URL scheme: {raw:?}")))?;
            Some(valid.as_str().to_ascii_lowercase())
        }
        None => None,
    };

    let auth_string = build_authority(parts)?;
    let path_string = build_path(parts)?;
    let query_string = parts.params.as_deref().and_then(build_query);
    let frag_string = parts.fragment.as_deref().map(encode_fragment);

    let scheme_ref = scheme_lower.as_deref().and_then(Scheme::new);

    let auth_uri = auth_string
        .as_deref()
        .map(|s| UriRef::parse(s).map_err(|err| UrlError::new(format!("invalid authority: {err}"))))
        .transpose()?;
    let auth_ref = auth_uri.as_ref().and_then(UriRef::authority);

    let path_ref = EStr::<Path>::new(&path_string)
        .ok_or_else(|| UrlError::new("encoded path is not valid RFC 3986"))?;

    let query_ref = query_string
        .as_deref()
        .map(|s| {
            EStr::<Query>::new(s)
                .ok_or_else(|| UrlError::new("encoded query is not valid RFC 3986"))
        })
        .transpose()?;

    let frag_ref = frag_string
        .as_deref()
        .map(|s| {
            EStr::<Fragment>::new(s)
                .ok_or_else(|| UrlError::new("encoded fragment is not valid RFC 3986"))
        })
        .transpose()?;

    let built = UriRef::builder()
        .optional(fluent_uri::build::Builder::scheme, scheme_ref)
        .optional(fluent_uri::build::Builder::authority, auth_ref)
        .path(path_ref)
        .optional(fluent_uri::build::Builder::query, query_ref)
        .optional(fluent_uri::build::Builder::fragment, frag_ref)
        .build()
        .map_err(|err| UrlError::new(format!("invalid URL structure: {err}")))?;

    Ok(built.into_string())
}

/// Builds and validates the RFC 3986 authority string (`[userinfo@]host[:port]`).
fn build_authority(parts: &UrlParts) -> Result<Option<String>, UrlError> {
    let Some(host) = &parts.host else {
        if parts.username.is_some() || parts.password.is_some() || parts.port.is_some() {
            return Err(UrlError::new("username, password, and port require host"));
        }
        return Ok(None);
    };

    let mut out = String::from("//");
    if parts.username.is_some() || parts.password.is_some() {
        let mut ui = EString::<Userinfo>::new();
        if let Some(user) = &parts.username {
            ui.encode_str::<UserinfoNoColon>(user);
        }
        if let Some(pass) = &parts.password {
            ui.push(':');
            ui.encode_str::<Userinfo>(pass);
        }
        out.push_str(ui.as_str());
        out.push('@');
    }

    if host.starts_with('[') && !parts.host_is_reg_name {
        let probe = format!("//{host}");
        let parsed = UriRef::parse(probe.as_str())
            .map_err(|err| UrlError::new(format!("invalid IP literal host {host:?}: {err}")))?;
        let Some(auth) = parsed.authority() else {
            return Err(UrlError::new(format!("invalid IP literal host {host:?}")));
        };
        if auth.userinfo().is_some()
            || auth.port().is_some()
            || auth.host() != host
            || !parsed.path().is_empty()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(UrlError::new(format!("invalid IP literal host {host:?}")));
        }
        out.push_str(host);
    } else {
        let mut encoded = EString::<RegName>::new();
        encoded.encode_str::<RegName>(host);
        out.push_str(encoded.as_str());
    }

    if let Some(port) = parts.port {
        let _ = write!(out, ":{port}");
    }

    Ok(Some(out))
}

/// Builds the RFC 3986 path string from `segments` and `path_absolute` using
/// Boost.URL's automatic shielding and first-segment colon encoding.
fn build_path(parts: &UrlParts) -> Result<String, UrlError> {
    if parts.host.is_some() && !parts.segments.is_empty() && !parts.path_absolute {
        return Err(UrlError::new(
            "non-empty path with host requires path_absolute = true",
        ));
    }

    if parts.segments.is_empty() {
        return Ok(if parts.path_absolute {
            "/".to_owned()
        } else {
            String::new()
        });
    }

    let first = &parts.segments[0];
    let needs_shield = first.is_empty() || (first == "." && parts.segments.len() > 1);
    let prefix = match (needs_shield, parts.path_absolute) {
        (true, true) => "/./",
        (true, false) => "./",
        (false, true) => "/",
        (false, false) => "",
    };

    let encode_first_colon =
        !needs_shield && parts.scheme.is_none() && parts.host.is_none() && !parts.path_absolute;

    let mut path = EString::<Path>::new();
    for ch in prefix.chars() {
        path.push(ch);
    }
    for (idx, seg) in parts.segments.iter().enumerate() {
        if idx > 0 {
            path.push('/');
        }
        if idx == 0 && encode_first_colon {
            path.encode_str::<SegmentNoColon>(seg);
        } else {
            path.encode_str::<Segment>(seg);
        }
    }
    Ok(path.into_string())
}

/// Builds the encoded query string from `params`, returning `None` when empty.
fn build_query(params: &[QueryParam]) -> Option<String> {
    if params.is_empty() {
        return None;
    }
    let mut query = EString::<Query>::new();
    for (idx, param) in params.iter().enumerate() {
        if idx > 0 {
            query.push('&');
        }
        encode_param(&mut query, &param.key);
        if let Some(val) = &param.value {
            query.push('=');
            encode_param(&mut query, val);
        }
    }
    Some(query.into_string())
}

/// Appends one query key or value with symmetric `space_as_plus = true`.
fn encode_param(out: &mut EString<Query>, text: &str) {
    for (idx, chunk) in text.split(' ').enumerate() {
        if idx > 0 {
            out.push('+');
        }
        out.encode_str::<QueryParamEncoder>(chunk);
    }
}

/// Encodes a fragment string using the RFC 3986 fragment charset.
fn encode_fragment(text: &str) -> String {
    let mut frag = EString::<Fragment>::new();
    frag.encode_str::<Fragment>(text);
    frag.into_string()
}

#[cfg(test)]
mod tests {
    use super::serialize_url;
    use crate::model::{QueryParam, UrlParts};
    use crate::parse::parse_url;

    #[test]
    fn round_trips_full_url_and_special_escapes() {
        let input =
            "https://alice%3A1:p:ss@example.com:8443/a/b%2Fc?k+1=v%2B1%26x%3Dy&flag#sec%201";
        let parsed = parse_url(input).unwrap();
        assert_eq!(parsed.username.as_deref(), Some("alice:1"));
        assert_eq!(parsed.password.as_deref(), Some("p:ss"));
        assert_eq!(serialize_url(&parsed).unwrap(), input);
    }

    #[test]
    fn round_trips_boost_url_path_shields_and_colon_disambiguation() {
        let cases = [
            "",
            "/",
            "a/b",
            "/a/b",
            "/a/b/",
            "/.",
            ".",
            "./",
            "/./",
            ".//",
            "/.//a",
            "././a",
            "/././a",
            "/fast//query",
            "fast//",
            "a%3Ab/c",
        ];
        for input in cases {
            let parsed = parse_url(input).unwrap();
            let serialized = serialize_url(&parsed).unwrap();
            assert_eq!(serialized, input, "round-trip for {input:?}");
        }
    }

    #[test]
    fn encodes_colon_in_first_segment_of_noscheme_relative_path() {
        let parts = UrlParts {
            segments: vec!["a:b".to_owned(), "c:d".to_owned()],
            ..UrlParts::default()
        };
        assert_eq!(serialize_url(&parts).unwrap(), "a%3Ab/c:d");
    }

    #[test]
    fn round_trips_query_param_edge_cases() {
        for input in ["?", "?a", "?a=", "?=v", "?=", "?&", "?a=1&", "?a=b%3Dc"] {
            let parsed = parse_url(input).unwrap();
            let serialized = serialize_url(&parsed).unwrap();
            assert_eq!(serialized, input, "query round-trip for {input:?}");
        }
        let empty_params = UrlParts {
            params: Some(Vec::new()),
            ..UrlParts::default()
        };
        assert_eq!(serialize_url(&empty_params).unwrap(), "");
    }

    #[test]
    fn serializes_ipv6_host_and_rejects_bad_authority() {
        let parts = UrlParts {
            scheme: Some("http".to_owned()),
            host: Some("[::1]".to_owned()),
            port: Some(8080),
            path_absolute: true,
            segments: vec!["api".to_owned()],
            ..UrlParts::default()
        };
        assert_eq!(serialize_url(&parts).unwrap(), "http://[::1]:8080/api");

        let no_host = UrlParts {
            port: Some(80),
            ..UrlParts::default()
        };
        assert!(serialize_url(&no_host).is_err());

        let bad_ipv6 = UrlParts {
            host: Some("[::1".to_owned()),
            ..UrlParts::default()
        };
        assert!(serialize_url(&bad_ipv6).is_err());

        let relative_with_host = UrlParts {
            host: Some("example.com".to_owned()),
            path_absolute: false,
            segments: vec!["a".to_owned()],
            ..UrlParts::default()
        };
        assert!(serialize_url(&relative_with_host).is_err());
    }

    #[test]
    fn serializes_params_with_symmetric_space_as_plus() {
        let parts = UrlParts {
            params: Some(vec![QueryParam {
                key: "hello world".to_owned(),
                value: Some("a+b & c=d".to_owned()),
            }]),
            ..UrlParts::default()
        };
        let encoded = serialize_url(&parts).unwrap();
        assert_eq!(encoded, "?hello+world=a%2Bb+%26+c%3Dd");
        assert_eq!(parse_url(&encoded).unwrap(), parts);
    }
}
