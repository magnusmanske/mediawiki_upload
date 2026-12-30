//! Parsing the Action API URL shared by the API clients.

use url::Url;

/// A URL could not be parsed.
///
/// This wraps the URL parser's error so that [`url::ParseError`] does not
/// become part of this crate's public API; the original error is available as
/// the [`std::error::Error::source`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(transparent)]
pub struct UrlParseError(#[from] url::ParseError);

/// Why an API URL could not be used.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ApiUrlError {
    /// The URL could not be parsed.
    Parse(UrlParseError),
    /// The URL does not use HTTP or HTTPS.
    InvalidScheme,
    /// The URL has no host.
    MissingHost,
}

/// Parses an API URL and checks that it can receive requests.
pub(crate) fn parse(url: &str) -> Result<Url, ApiUrlError> {
    let url = Url::parse(url)
        .map_err(UrlParseError::from)
        .map_err(ApiUrlError::Parse)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ApiUrlError::InvalidScheme);
    }
    ensure_host(&url)?;
    Ok(url)
}

/// Checks that the URL has a host. The parser already requires one for HTTP
/// and HTTPS URLs, so this guards the invariant in one place.
fn ensure_host(url: &Url) -> Result<(), ApiUrlError> {
    if url.host_str().is_none() {
        return Err(ApiUrlError::MissingHost);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_http_and_https_urls() {
        assert!(parse("https://example.org/w/api.php").is_ok());
        assert!(parse("http://example.org/w/api.php").is_ok());
    }

    #[test]
    fn rejects_unsupported_schemes() {
        assert_eq!(
            parse("file:///w/api.php").unwrap_err(),
            ApiUrlError::InvalidScheme
        );
        assert_eq!(
            parse("ftp://example.org/w/api.php").unwrap_err(),
            ApiUrlError::InvalidScheme
        );
    }

    #[test]
    fn keeps_the_whole_url() {
        let url = parse("https://example.org:8443/w/api.php?action=query").expect("URL");
        assert_eq!(
            url.as_str(),
            "https://example.org:8443/w/api.php?action=query"
        );
    }

    #[test]
    fn rejects_urls_without_host() {
        let url = Url::parse("mailto:user@example.org").expect("URL");
        assert_eq!(ensure_host(&url).unwrap_err(), ApiUrlError::MissingHost);
    }

    #[test]
    fn rejects_invalid_urls() {
        assert!(matches!(parse("not a url"), Err(ApiUrlError::Parse(_))));
    }
}
