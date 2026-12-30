//! File names in the form MediaWiki stores them.

use crate::api_url::UrlParseError;
use std::fmt;
use std::str::FromStr;
use thiserror::Error;
use url::Url;

/// MediaWiki's maximum file-name length, in bytes.
///
/// `UploadBase` restricts the name to 240 bytes because the `oi_archive_name`
/// database column is 255 bytes and old versions add a timestamp and `!`.
const MAX_FILE_NAME_BYTES: usize = 240;

/// Characters MediaWiki does not allow in a title.
const FORBIDDEN_CHARACTERS: [char; 8] = ['#', '<', '>', '[', ']', '|', '{', '}'];

/// A file name, normalized the way MediaWiki will store it.
///
/// A `FileName` is never empty, never carries a `File:` or `Image:` prefix,
/// uses underscores rather than spaces, and starts with an upper-case letter.
/// Constructing one therefore settles those questions before an upload.
#[must_use]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileName(String);

/// Why a file name could not be constructed.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileNameError {
    /// The name was empty, or consisted only of a namespace prefix.
    #[error("the file name is empty")]
    Empty,

    /// The name contains a character MediaWiki forbids in titles.
    #[error("the file name contains a forbidden character: {0:?}")]
    ForbiddenCharacter(char),

    /// The name is longer than MediaWiki's file-name limit.
    #[error("the file name is longer than {MAX_FILE_NAME_BYTES} bytes")]
    TooLong,

    /// A URL was given, but its path has no final segment to use as a name.
    #[error("the URL has no file name")]
    NoFileName,

    /// The URL could not be parsed.
    #[error("invalid URL: {0}")]
    Url(#[from] UrlParseError),
}

impl FileName {
    /// Normalizes a user- or API-supplied name.
    ///
    /// This is the normalization PHP tools did with
    /// `ucfirst(str_replace(' ', '_', $name))`, plus stripping a leading
    /// `File:`/`Image:` prefix, which callers sometimes include by mistake.
    ///
    /// # Errors
    ///
    /// Returns [`FileNameError::Empty`] for a name without a file name part,
    /// [`FileNameError::ForbiddenCharacter`] for a character MediaWiki forbids
    /// in titles, and [`FileNameError::TooLong`] beyond the 240-byte limit.
    pub fn new(name: &str) -> Result<Self, FileNameError> {
        let name = name.trim();
        let name = strip_prefix_ci(name, "File:")
            .or_else(|| strip_prefix_ci(name, "Image:"))
            .unwrap_or(name)
            .trim();
        if let Some(character) = name
            .chars()
            .find(|character| character.is_control() || FORBIDDEN_CHARACTERS.contains(character))
        {
            return Err(FileNameError::ForbiddenCharacter(character));
        }

        let name = name.replace(' ', "_");
        let mut characters = name.chars();
        let Some(first) = characters.next() else {
            return Err(FileNameError::Empty);
        };
        let mut normalized: String = first.to_uppercase().collect();
        normalized.push_str(characters.as_str());
        if normalized.len() > MAX_FILE_NAME_BYTES {
            return Err(FileNameError::TooLong);
        }
        Ok(Self(normalized))
    }

    /// Derives a file name from the last non-empty path segment of a URL.
    ///
    /// Query strings and fragments are ignored, and percent-encoding is
    /// decoded, so `https://example.org/a/My%20Photo.jpg?x=1` yields
    /// `My_Photo.jpg`.
    ///
    /// # Errors
    ///
    /// Returns [`FileNameError::Url`] if `url` is not a URL,
    /// [`FileNameError::NoFileName`] if its path has no segment, or any error
    /// from [`Self::new`] for the derived name.
    pub fn from_url(url: &str) -> Result<Self, FileNameError> {
        let url = Url::parse(url).map_err(UrlParseError::from)?;
        let segment = url
            .path_segments()
            .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
            .ok_or(FileNameError::NoFileName)?;
        let decoded = urlencoding::decode_binary(segment.as_bytes());
        Self::new(&String::from_utf8_lossy(&decoded))
    }

    /// The normalized name.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The normalized name as an owned string.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for FileName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for FileName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for FileName {
    type Err = FileNameError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::new(name)
    }
}

/// Case-insensitive prefix stripping that also stays on UTF-8 boundaries.
fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, tail) = text.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_spaces_and_first_letter() {
        assert_eq!(
            FileName::new("  example image.jpg  ")
                .expect("name")
                .as_str(),
            "Example_image.jpg"
        );
    }

    #[test]
    fn strips_file_prefix() {
        assert_eq!(
            FileName::new("file:Example.jpg").expect("name").as_str(),
            "Example.jpg"
        );
        assert_eq!(
            FileName::new("IMAGE:Example.jpg").expect("name").as_str(),
            "Example.jpg"
        );
    }

    #[test]
    fn uppercases_non_ascii() {
        assert_eq!(FileName::new("ä.jpg").expect("name").as_str(), "Ä.jpg");
    }

    #[test]
    fn rejects_empty_names() {
        assert_eq!(FileName::new("   ").unwrap_err(), FileNameError::Empty);
        assert_eq!(FileName::new("File:").unwrap_err(), FileNameError::Empty);
    }

    #[test]
    fn rejects_forbidden_characters() {
        assert_eq!(
            FileName::new("bad#name.jpg").unwrap_err(),
            FileNameError::ForbiddenCharacter('#')
        );
        assert_eq!(
            FileName::new("line\nbreak.jpg").unwrap_err(),
            FileNameError::ForbiddenCharacter('\n')
        );
    }

    #[test]
    fn derives_names_from_urls() {
        assert_eq!(
            FileName::from_url("https://example.org/a/My%20Photo.jpg?x=1")
                .expect("name")
                .as_str(),
            "My_Photo.jpg"
        );
        assert_eq!(
            FileName::from_url("https://example.org/a/")
                .expect("name")
                .as_str(),
            "A"
        );
        assert_eq!(
            FileName::from_url("https://example.org/").unwrap_err(),
            FileNameError::NoFileName
        );
    }

    #[test]
    fn rejects_overlong_names() {
        let name = "a".repeat(MAX_FILE_NAME_BYTES + 1);
        assert_eq!(FileName::new(&name).unwrap_err(), FileNameError::TooLong);
        let name = "a".repeat(MAX_FILE_NAME_BYTES);
        assert!(FileName::new(&name).is_ok());
    }

    #[test]
    fn checks_the_length_after_uppercasing() {
        // U+0390 expands to three code points (six bytes) when uppercased, so
        // a name at the byte limit before uppercasing must still be rejected.
        let name = format!("ΐ{}", "a".repeat(MAX_FILE_NAME_BYTES - 2));
        assert_eq!(FileName::new(&name).unwrap_err(), FileNameError::TooLong);
    }

    #[test]
    fn rejects_every_forbidden_character() {
        for character in FORBIDDEN_CHARACTERS {
            let name = format!("a{character}b.jpg");
            assert_eq!(
                FileName::new(&name).unwrap_err(),
                FileNameError::ForbiddenCharacter(character)
            );
        }
    }

    #[test]
    fn rejects_control_characters_in_the_middle() {
        assert_eq!(
            FileName::new("a\tb.jpg").unwrap_err(),
            FileNameError::ForbiddenCharacter('\t')
        );
        assert_eq!(
            FileName::new("a\u{7f}b.jpg").unwrap_err(),
            FileNameError::ForbiddenCharacter('\u{7f}')
        );
    }

    #[test]
    fn keeps_case_after_the_first_letter() {
        assert_eq!(
            FileName::new("example IMAGE.jpg").expect("name").as_str(),
            "Example_IMAGE.jpg"
        );
    }

    #[test]
    fn trims_around_a_prefix_and_ignores_embedded_prefixes() {
        assert_eq!(
            FileName::new("  file:  Example.jpg  ")
                .expect("name")
                .as_str(),
            "Example.jpg"
        );
        assert_eq!(
            FileName::new("My File:Example.jpg").expect("name").as_str(),
            "My_File:Example.jpg"
        );
        assert_eq!(
            FileName::new("Filex.jpg").expect("name").as_str(),
            "Filex.jpg"
        );
        assert_eq!(FileName::new("Image:").unwrap_err(), FileNameError::Empty);
    }

    #[test]
    fn converts_to_and_from_strings() {
        let name: FileName = "example.jpg".parse().expect("parse");
        assert_eq!(name.as_str(), "Example.jpg");
        assert_eq!(name.to_string(), "Example.jpg");
        assert_eq!(name.as_ref(), "Example.jpg");
        assert_eq!(name.into_string(), "Example.jpg");
    }

    #[test]
    fn from_url_reports_invalid_urls() {
        assert!(matches!(
            FileName::from_url("not a url"),
            Err(FileNameError::Url(_))
        ));
    }

    #[test]
    fn from_url_decodes_before_checking_characters() {
        assert_eq!(
            FileName::from_url("https://example.org/a/Bad%23name.jpg").unwrap_err(),
            FileNameError::ForbiddenCharacter('#')
        );
    }

    #[test]
    fn from_url_uses_the_last_non_empty_segment() {
        assert_eq!(
            FileName::from_url("https://example.org/a/b/?x=1#fragment")
                .expect("name")
                .as_str(),
            "B"
        );
    }
}
