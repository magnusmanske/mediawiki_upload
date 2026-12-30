//! Parsing the Action API URL shared by the API clients.

use url::Url;

/// Why an API URL could not be used.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ApiUrlError {
    /// The URL could not be parsed.
    Parse(url::ParseError),
    /// The URL does not use HTTP or HTTPS.
    InvalidScheme,
    /// The URL has no host.
    MissingHost,
}

/// Parses an API URL and checks that it can receive requests.
pub(crate) fn parse(url: &str) -> Result<Url, ApiUrlError> {
    let url = Url::parse(url).map_err(ApiUrlError::Parse)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ApiUrlError::InvalidScheme);
    }
    if url.host_str().is_none() {
        return Err(ApiUrlError::MissingHost);
    }
    Ok(url)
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
    }

    #[test]
    fn rejects_invalid_urls() {
        assert!(matches!(parse("not a url"), Err(ApiUrlError::Parse(_))));
    }
}
