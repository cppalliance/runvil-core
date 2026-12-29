//! RFC 3986 URI and relative-reference parsing into [`UrlParts`] using
//! `fluent-uri` and Boost.URL's 1:1 `segments` + `path_absolute` and
//! `params` mapping.

use fluent_uri::UriRef;
use fluent_uri::pct_enc::EStr;
use fluent_uri::pct_enc::encoder::{Fragment, Path, Query, RegName, Userinfo};

use crate::model::{QueryParam, UrlError, UrlParts};

/// Parses an RFC 3986 URI or relative reference into [`UrlParts`].
///
/// # Errors
/// Returns [`UrlError`] if `input` is not a valid RFC 3986 URI-reference,
/// if its port exceeds `u16::MAX`, or if any percent-decoded component is
/// not valid UTF-8.
pub(crate) fn parse_url(input: &str) -> Result<UrlParts, UrlError> {
    let uri = UriRef::parse(input)
        .map_err(|err| UrlError::new(format!("invalid URL at byte {}: {err}", err.index())))?;

    let scheme = uri.scheme().map(|s| s.as_str().to_ascii_lowercase());
    let (username, password, host, port) = parse_authority(&uri)?;
    // Both a registered name and a literal can decode to "[::1]".
    let host_is_reg_name = host.as_deref().is_some_and(|name| name.starts_with('['))
        && uri
            .authority()
            .is_some_and(|auth| !auth.host().starts_with('['));
    let (path_absolute, segments) = parse_path(uri.path().as_str())?;
    let params = uri.query().map(|q| parse_params(q.as_str())).transpose()?;
    let fragment = uri
        .fragment()
        .map(|f| decode_estr::<Fragment>(f.as_str(), "fragment"))
        .transpose()?;

    Ok(UrlParts {
        scheme,
        username,
        password,
        host,
        host_is_reg_name,
        port,
        path_absolute,
        segments,
        params,
        fragment,
    })
}

/// Decodes authority fields (`username`, `password`, `host`, `port`) when present.
#[expect(
    clippy::type_complexity,
    reason = "internal tuple unpacking the four optional authority components"
)]
fn parse_authority(
    uri: &UriRef<&str>,
) -> Result<(Option<String>, Option<String>, Option<String>, Option<u16>), UrlError> {
    let Some(auth) = uri.authority() else {
        return Ok((None, None, None, None));
    };

    let (username, password) = if let Some(ui) = auth.userinfo() {
        if let Some((raw_user, raw_pass)) = ui.as_str().split_once(':') {
            (
                Some(decode_estr::<Userinfo>(raw_user, "username")?),
                Some(decode_estr::<Userinfo>(raw_pass, "password")?),
            )
        } else {
            (
                Some(decode_estr::<Userinfo>(ui.as_str(), "username")?),
                None,
            )
        }
    } else {
        (None, None)
    };

    let raw_host = auth.host();
    let host = if raw_host.starts_with('[') {
        raw_host.to_owned()
    } else {
        decode_estr::<RegName>(raw_host, "host")?
    };

    let port = auth
        .port_to_u16()
        .map_err(|_| UrlError::new("port must be an integer in 0..=65535"))?;

    Ok((username, password, Some(host), port))
}

/// Splits an encoded RFC 3986 path into `(path_absolute, segments)` using
/// Boost.URL's leading-shield rule (`""`, `"/"`, `"./"`, `"/./"`).
fn parse_path(raw_path: &str) -> Result<(bool, Vec<String>), UrlError> {
    let path_absolute = raw_path.starts_with('/');
    if raw_path.is_empty() || raw_path == "/" {
        return Ok((path_absolute, Vec::new()));
    }

    let tail = raw_path
        .strip_prefix("/./")
        .or_else(|| raw_path.strip_prefix("./"))
        .or_else(|| raw_path.strip_prefix('/'))
        .unwrap_or(raw_path);

    let mut segments = Vec::new();
    for raw_seg in tail.split('/') {
        segments.push(decode_estr::<Path>(raw_seg, "path segment")?);
    }
    Ok((path_absolute, segments))
}

/// Splits an encoded RFC 3986 query string into Boost.URL's 1:1 `params`
/// list with `space_as_plus = true`.
fn parse_params(raw_query: &str) -> Result<Vec<QueryParam>, UrlError> {
    let mut params = Vec::new();
    for part in raw_query.split('&') {
        if let Some((raw_key, raw_val)) = part.split_once('=') {
            params.push(QueryParam {
                key: decode_param(raw_key)?,
                value: Some(decode_param(raw_val)?),
            });
        } else {
            params.push(QueryParam {
                key: decode_param(part)?,
                value: None,
            });
        }
    }
    Ok(params)
}

/// Decodes a query parameter key or value with `space_as_plus = true`.
fn decode_param(raw: &str) -> Result<String, UrlError> {
    if raw.contains('+') {
        let with_spaces = raw.replace('+', "%20");
        decode_estr::<Query>(&with_spaces, "query parameter")
    } else {
        decode_estr::<Query>(raw, "query parameter")
    }
}

/// Percent-decodes an already-validated RFC 3986 component slice as UTF-8.
fn decode_estr<E: fluent_uri::pct_enc::Encoder>(
    raw: &str,
    field: &str,
) -> Result<String, UrlError> {
    let estr = EStr::<E>::new(raw)
        .ok_or_else(|| UrlError::new(format!("invalid percent-encoding in {field}")))?;
    estr.decode()
        .to_string()
        .map(std::borrow::Cow::into_owned)
        .map_err(|_| UrlError::new(format!("{field} is not valid UTF-8 after percent-decoding")))
}

#[cfg(test)]
mod tests {
    use super::parse_url;
    use crate::model::{QueryParam, UrlParts};

    #[test]
    fn parses_full_uri_with_all_components() {
        let parsed =
            parse_url("HTTPS://alice%20a:p%3Ass@ExAmPlE.com:8443/a/b%2Fc?k+1=v%2B1&flag#sec%201")
                .unwrap();
        assert_eq!(
            parsed,
            UrlParts {
                scheme: Some("https".to_owned()),
                username: Some("alice a".to_owned()),
                password: Some("p:ss".to_owned()),
                host: Some("ExAmPlE.com".to_owned()),
                host_is_reg_name: false,
                port: Some(8443),
                path_absolute: true,
                segments: vec!["a".to_owned(), "b/c".to_owned()],
                params: Some(vec![
                    QueryParam {
                        key: "k 1".to_owned(),
                        value: Some("v+1".to_owned()),
                    },
                    QueryParam {
                        key: "flag".to_owned(),
                        value: None,
                    },
                ]),
                fragment: Some("sec 1".to_owned()),
            }
        );
    }

    #[test]
    fn parses_boost_url_segment_cases() {
        let cases: &[(&str, bool, &[&str])] = &[
            ("", false, &[]),
            ("/", true, &[]),
            ("http://h//", true, &["", ""]),
            ("a/b", false, &["a", "b"]),
            ("/a/b", true, &["a", "b"]),
            ("/a/b/", true, &["a", "b", ""]),
            ("/.", true, &["."]),
            (".", false, &["."]),
            ("./", false, &[""]),
            ("/./", true, &[""]),
            (".//", false, &["", ""]),
            ("/.//a", true, &["", "a"]),
            ("./usr", false, &["usr"]),
            ("/fast//query", true, &["fast", "", "query"]),
            ("fast//", false, &["fast", "", ""]),
        ];
        for &(input, abs, segs) in cases {
            let parsed = parse_url(input).unwrap();
            assert_eq!(parsed.path_absolute, abs, "path_absolute for {input:?}");
            let expected: Vec<String> = segs.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(parsed.segments, expected, "segments for {input:?}");
        }
    }

    #[test]
    fn parses_boost_url_param_cases() {
        assert_eq!(parse_url("http://h").unwrap().params, None);
        assert_eq!(
            parse_url("?").unwrap().params,
            Some(vec![QueryParam {
                key: String::new(),
                value: None,
            }])
        );
        assert_eq!(
            parse_url("?a").unwrap().params,
            Some(vec![QueryParam {
                key: "a".to_owned(),
                value: None,
            }])
        );
        assert_eq!(
            parse_url("?a=").unwrap().params,
            Some(vec![QueryParam {
                key: "a".to_owned(),
                value: Some(String::new()),
            }])
        );
        assert_eq!(
            parse_url("?&").unwrap().params,
            Some(vec![
                QueryParam {
                    key: String::new(),
                    value: None,
                },
                QueryParam {
                    key: String::new(),
                    value: None,
                },
            ])
        );
        assert_eq!(
            parse_url("?a=b=c").unwrap().params,
            Some(vec![QueryParam {
                key: "a".to_owned(),
                value: Some("b=c".to_owned()),
            }])
        );
    }

    #[test]
    fn preserves_ipv6_host_literal() {
        let parsed = parse_url("http://[2001:db8::1]:8080/x").unwrap();
        assert_eq!(parsed.host.as_deref(), Some("[2001:db8::1]"));
        assert_eq!(parsed.port, Some(8080));
    }

    #[test]
    fn rejects_invalid_syntax_port_overflow_and_invalid_utf8() {
        assert!(parse_url("http://[::1").is_err());
        assert!(parse_url("http://example.com/%ZZ").is_err());
        assert!(parse_url("http://example.com:70000").is_err());
        assert!(parse_url("http://example.com/%FF").is_err());
    }
}
