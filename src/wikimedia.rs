//! Wikimedia-specific support, with a focus on Wikimedia Commons.
//!
//! The uploader itself is generic. This module adds the things the Commons
//! transfer tools need before they upload: SHA-1 and size facts for a local
//! file, and checks for an existing file name, identical files (including
//! deleted ones), and the wiki's upload-size limit.
//!
//! The API implementation works anywhere. With the `toolforge-replicas`
//! feature, the same checks can be made against the Toolforge wiki replicas.

use crate::api_url::{ApiUrlError, UrlParseError};
use crate::error::ApiResponseError;
use crate::filename::FileName;
use crate::uploader::COMMONS_API;
use reqwest::{Client, Url};
use serde_json::Value;
use sha1::{Digest, Sha1 as Sha1Hasher};
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;
use tokio::io::AsyncReadExt;

#[cfg(feature = "toolforge-replicas")]
mod replicas;
#[cfg(feature = "toolforge-replicas")]
pub use replicas::CommonsReplicas;

/// How many duplicate entries the API checks return.
const MAX_RESULTS: &str = "50";

/// Size of a SHA-1 digest in bytes.
const SHA1_BYTES: usize = 20;

/// Length of a hexadecimal SHA-1 digest.
const SHA1_HEX_LEN: usize = 40;

/// Width of a base36 SHA-1 in MediaWiki's database columns.
const SHA1_BASE36_LEN: usize = 31;

/// Buffer size used when hashing a local file.
const FILE_READ_BUFFER: usize = 64 * 1024;

/// Failure modes of the Wikimedia helpers.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum WikimediaError {
    /// A SHA-1 value is not valid hex or base36.
    #[error("invalid SHA-1 hash: {0}")]
    InvalidSha1(String),

    /// The API URL is not a URL.
    #[error("invalid API URL: {0}")]
    InvalidUrl(UrlParseError),

    /// The API URL does not use HTTP or HTTPS.
    #[error("the API URL must use http or https")]
    InvalidScheme,

    /// The API URL has no host.
    #[error("the API URL has no host")]
    MissingHost,

    /// The HTTP request failed.
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    /// The wiki API answered with an HTTP, JSON or API error.
    #[error(transparent)]
    ApiResponse(#[from] ApiResponseError),

    /// A local file could not be read.
    #[error("cannot read {path}: {source}")]
    File {
        /// The file that could not be read.
        path: PathBuf,
        /// The I/O error.
        #[source]
        source: std::io::Error,
    },

    /// The API answer does not have the shape this module expects.
    #[error("unexpected API answer: {message}")]
    Unexpected {
        /// What was unexpected.
        message: String,
    },

    /// The Toolforge replica pool failed.
    #[cfg(feature = "toolforge-replicas")]
    #[error("the Toolforge replica pool failed: {0}")]
    Toolforge(#[from] toolforge::Error),

    /// A Toolforge replica query failed.
    #[cfg(feature = "toolforge-replicas")]
    #[error("the Toolforge replica query failed: {0}")]
    Database(#[from] toolforge::pool::mysql_async::Error),
}

impl From<ApiUrlError> for WikimediaError {
    fn from(error: ApiUrlError) -> Self {
        match error {
            ApiUrlError::Parse(source) => Self::InvalidUrl(source),
            ApiUrlError::InvalidScheme => Self::InvalidScheme,
            ApiUrlError::MissingHost => Self::MissingHost,
        }
    }
}

/// A SHA-1 digest, held as bytes so that it compares the same whether it came
/// from the API (hex) or from a replica database (base36).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sha1Hash([u8; SHA1_BYTES]);

impl Sha1Hash {
    /// Parses the 40-character hexadecimal form MediaWiki's API returns.
    ///
    /// # Errors
    ///
    /// Returns [`WikimediaError::InvalidSha1`] if the input is not 40
    /// hexadecimal digits.
    pub fn from_hex(hex: &str) -> Result<Self, WikimediaError> {
        let text = hex.trim();
        if text.len() != SHA1_HEX_LEN {
            return Err(WikimediaError::InvalidSha1(hex.to_string()));
        }
        let bytes = text.as_bytes();
        let mut digest = [0u8; SHA1_BYTES];
        for (index, target) in digest.iter_mut().enumerate() {
            let high = hex_digit(bytes[index * 2]);
            let low = hex_digit(bytes[index * 2 + 1]);
            match (high, low) {
                (Some(high), Some(low)) => *target = (high << 4) | low,
                _ => return Err(WikimediaError::InvalidSha1(hex.to_string())),
            }
        }
        Ok(Self(digest))
    }

    /// Parses the base36 form MediaWiki stores in its `img_sha1` and
    /// `fa_sha1` database columns.
    ///
    /// # Errors
    ///
    /// Returns [`WikimediaError::InvalidSha1`] if the input is not a base36
    /// number that fits in 160 bits.
    pub fn from_base36(base36: &str) -> Result<Self, WikimediaError> {
        let text = base36.trim();
        if text.is_empty() || text.len() > SHA1_BASE36_LEN {
            return Err(WikimediaError::InvalidSha1(base36.to_string()));
        }
        let mut digest = [0u8; SHA1_BYTES];
        for character in text.bytes() {
            let digit = char::from(character)
                .to_digit(36)
                .ok_or_else(|| WikimediaError::InvalidSha1(base36.to_string()))?;
            let mut carry = digit;
            for byte in digest.iter_mut().rev() {
                let value = u32::from(*byte) * 36 + carry;
                *byte = value as u8;
                carry = value >> 8;
            }
            if carry != 0 {
                return Err(WikimediaError::InvalidSha1(base36.to_string()));
            }
        }
        Ok(Self(digest))
    }

    /// Takes a 20-byte SHA-1 digest.
    pub fn from_digest(digest: [u8; SHA1_BYTES]) -> Self {
        Self(digest)
    }

    /// The 40-character lowercase hexadecimal form.
    #[must_use]
    pub fn to_hex(self) -> String {
        let mut text = String::with_capacity(SHA1_HEX_LEN);
        for byte in self.0 {
            let _ = write!(text, "{byte:02x}");
        }
        text
    }

    /// The lowercase base36 form MediaWiki uses in its database columns,
    /// zero padded to 31 digits as `FSFile::getSha1Base36()` does.
    #[must_use]
    pub fn to_base36(self) -> String {
        const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
        let mut bytes = self.0;
        let mut digits = Vec::new();
        loop {
            let mut remainder = 0u32;
            let mut all_zero = true;
            for byte in &mut bytes {
                let value = (remainder << 8) | u32::from(*byte);
                *byte = (value / 36) as u8;
                remainder = value % 36;
                if *byte != 0 {
                    all_zero = false;
                }
            }
            digits.push(DIGITS[remainder as usize] as char);
            if all_zero {
                break;
            }
        }
        format!(
            "{:0>width$}",
            digits.iter().rev().collect::<String>(),
            width = SHA1_BASE36_LEN
        )
    }
}

impl fmt::Display for Sha1Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Sha1Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Sha1Hash").field(&self.to_hex()).finish()
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    char::from(byte).to_digit(16).map(|digit| digit as u8)
}

/// The facts about a local file that a Commons check needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFacts {
    /// The file size in bytes.
    pub size: u64,
    /// The SHA-1 digest of the file contents.
    pub sha1: Sha1Hash,
}

/// Computes size and SHA-1 for a file, reading it in bounded chunks.
///
/// # Errors
///
/// Returns [`WikimediaError::File`] if `path` cannot be read.
pub async fn file_facts(path: impl AsRef<Path>) -> Result<FileFacts, WikimediaError> {
    let path = path.as_ref();
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|source| file_error(path, source))?;
    let mut hasher = Sha1Hasher::new();
    let mut size = 0u64;
    let mut buffer = vec![0u8; FILE_READ_BUFFER];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|source| file_error(path, source))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok(FileFacts {
        size,
        sha1: Sha1Hash::from_digest(hasher.finalize().into()),
    })
}

/// Computes size and SHA-1 for an in-memory file.
pub fn bytes_facts(bytes: &[u8]) -> FileFacts {
    FileFacts {
        size: bytes.len() as u64,
        sha1: Sha1Hash::from_digest(Sha1Hasher::digest(bytes).into()),
    }
}

/// A file that already exists, or existed, on the wiki.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    /// The file name, without a `File:` prefix.
    pub name: String,
    /// The file size in bytes.
    pub size: u64,
    /// The SHA-1 of the file contents.
    pub sha1: Sha1Hash,
    /// The MIME type, when the API supplied one.
    pub mime: Option<String>,
    /// The file URL, when the API supplied one.
    pub url: Option<String>,
}

/// What Commons has to say about a candidate upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommonsCheck {
    /// Whether a file page with the target name exists (even without a file).
    pub page_exists: bool,
    /// The file currently stored under the target name, if any.
    pub existing_file: Option<FileInfo>,
    /// Current files with the same SHA-1, under any name.
    pub duplicates: Vec<FileInfo>,
    /// Deleted files with the same SHA-1.
    pub deleted_duplicates: Vec<FileInfo>,
    /// Whether the target name appears in the deletion log.
    pub was_deleted: bool,
    /// The wiki's maximum upload size, when the check could read it.
    pub max_upload_size: Option<u64>,
    /// The candidate's size in bytes.
    pub size: u64,
    /// The candidate's SHA-1.
    pub sha1: Sha1Hash,
}

impl CommonsCheck {
    /// No page with the target name and no identical current or deleted file.
    ///
    /// A name in the deletion log does not make this false; see
    /// [`Self::needs_review`].
    #[must_use]
    pub fn is_free(&self) -> bool {
        !self.page_exists
            && self.existing_file.is_none()
            && self.duplicates.is_empty()
            && self.deleted_duplicates.is_empty()
    }

    /// The target name holds exactly the candidate's contents.
    #[must_use]
    pub fn same_as_existing(&self) -> bool {
        self.existing_file
            .as_ref()
            .is_some_and(|file| file.sha1 == self.sha1 && file.size == self.size)
    }

    /// The candidate is not larger than the wiki's upload limit.
    #[must_use]
    pub fn size_allowed(&self) -> bool {
        self.max_upload_size
            .is_none_or(|maximum| self.size <= maximum)
    }

    /// There is a reason to look at the warnings before uploading.
    #[must_use]
    pub fn needs_review(&self) -> bool {
        self.was_deleted || !self.deleted_duplicates.is_empty()
    }
}

/// The upload limits Commons reports in its site info.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CommonsSiteInfo {
    /// The largest file the wiki accepts, in bytes.
    pub max_upload_size: Option<u64>,
    /// The smallest non-final chunk the wiki accepts, in bytes.
    pub min_upload_chunk_size: Option<u64>,
}

/// A file page and, if present, its file information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePage {
    /// Whether the page exists, even if it has no current file.
    pub exists: bool,
    /// The current file, if the page has one.
    pub file: Option<FileInfo>,
}

/// Commons checks through the MediaWiki Action API.
#[derive(Clone)]
pub struct CommonsClient {
    client: Client,
    api_url: Url,
}

impl fmt::Debug for CommonsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommonsClient")
            .field("api_url", &self.api_url)
            .finish_non_exhaustive()
    }
}

impl CommonsClient {
    /// Creates a client for Wikimedia Commons.
    ///
    /// # Errors
    ///
    /// Returns [`WikimediaError::Http`] if the HTTP client cannot be built.
    pub fn new(user_agent: impl AsRef<str>) -> Result<Self, WikimediaError> {
        let client = Client::builder()
            .user_agent(user_agent.as_ref())
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()?;
        Self::with_client(client)
    }

    /// Creates a client around an existing HTTP client, for Wikimedia Commons.
    ///
    /// # Errors
    ///
    /// This cannot currently fail; the `Result` matches
    /// [`Self::with_client_and_url`].
    pub fn with_client(client: Client) -> Result<Self, WikimediaError> {
        Self::with_client_and_url(client, COMMONS_API)
    }

    /// Creates a client around an existing HTTP client and a specific API URL.
    ///
    /// This is mainly useful for tests and non-Wikimedia installations that
    /// still want the Commons-shaped queries.
    ///
    /// # Errors
    ///
    /// Returns [`WikimediaError::InvalidUrl`], [`WikimediaError::InvalidScheme`]
    /// or [`WikimediaError::MissingHost`] if `api_url` is not a usable
    /// HTTP(S) URL.
    pub fn with_client_and_url(
        client: Client,
        api_url: impl AsRef<str>,
    ) -> Result<Self, WikimediaError> {
        let api_url = crate::api_url::parse(api_url.as_ref())?;
        Ok(Self { client, api_url })
    }

    /// The Action API URL this client talks to.
    pub fn api_url(&self) -> &Url {
        &self.api_url
    }

    /// The page for `filename`, with its current file if there is one.
    ///
    /// # Errors
    ///
    /// Returns a [`WikimediaError`] if the request fails or the API answer has
    /// an unexpected shape.
    pub async fn file_page(&self, filename: &FileName) -> Result<FilePage, WikimediaError> {
        let title = file_title(filename);
        let answer = self
            .get(&[
                ("action", "query"),
                ("prop", "info|imageinfo"),
                ("titles", &title),
                ("iiprop", "url|size|sha1|mime"),
                ("iilimit", "1"),
            ])
            .await?;
        let Some(page) = answer.pointer("/query/pages/0").filter(|page| {
            !page
                .get("missing")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        }) else {
            return Ok(FilePage {
                exists: false,
                file: None,
            });
        };
        let file = match page.get("imageinfo").filter(|value| !value.is_null()) {
            None => None,
            Some(imageinfo) => imageinfo
                .as_array()
                .ok_or_else(|| unexpected("imageinfo is not an array"))?
                .first()
                .map(|info| parse_file_info(info, filename.as_str()))
                .transpose()?,
        };
        Ok(FilePage { exists: true, file })
    }

    /// Current files with the same SHA-1, under any name.
    ///
    /// # Errors
    ///
    /// Returns a [`WikimediaError`] if the request fails or the API answer has
    /// an unexpected shape.
    pub async fn files_with_sha1(&self, sha1: Sha1Hash) -> Result<Vec<FileInfo>, WikimediaError> {
        let hex = sha1.to_hex();
        let answer = self
            .get(&[
                ("action", "query"),
                ("list", "allimages"),
                ("aisha1", &hex),
                ("aiprop", "url|size|sha1|mime"),
                ("ailimit", MAX_RESULTS),
            ])
            .await?;
        file_list(answer.pointer("/query/allimages"))
    }

    /// Deleted files with the same SHA-1, under any name.
    ///
    /// # Errors
    ///
    /// Returns a [`WikimediaError`] if the request fails or the API answer has
    /// an unexpected shape.
    pub async fn deleted_files_with_sha1(
        &self,
        sha1: Sha1Hash,
    ) -> Result<Vec<FileInfo>, WikimediaError> {
        let hex = sha1.to_hex();
        let answer = self
            .get(&[
                ("action", "query"),
                ("list", "filearchive"),
                ("fasha1", &hex),
                ("faprop", "sha1|size"),
                ("falimit", MAX_RESULTS),
            ])
            .await?;
        file_list(answer.pointer("/query/filearchive"))
    }

    /// Whether the target name appears in the deletion log.
    ///
    /// # Errors
    ///
    /// Returns a [`WikimediaError`] if the request fails or the API answer has
    /// an unexpected shape.
    pub async fn was_deleted(&self, filename: &FileName) -> Result<bool, WikimediaError> {
        let title = file_title(filename);
        let answer = self
            .get(&[
                ("action", "query"),
                ("list", "logevents"),
                ("letype", "delete"),
                ("leaction", "delete/delete"),
                ("letitle", &title),
                ("lelimit", "1"),
            ])
            .await?;
        let Some(events) = answer
            .pointer("/query/logevents")
            .filter(|value| !value.is_null())
        else {
            return Ok(false);
        };
        let events = events
            .as_array()
            .ok_or_else(|| unexpected("logevents is not an array"))?;
        Ok(!events.is_empty())
    }

    /// The wiki's upload-size and chunk-size limits.
    ///
    /// # Errors
    ///
    /// Returns a [`WikimediaError`] if the request fails or the API reports an
    /// error.
    pub async fn site_info(&self) -> Result<CommonsSiteInfo, WikimediaError> {
        let answer = self
            .get(&[
                ("action", "query"),
                ("meta", "siteinfo"),
                ("siprop", "general"),
            ])
            .await?;
        let general = answer.pointer("/query/general");
        Ok(CommonsSiteInfo {
            max_upload_size: general.and_then(|general| as_u64(general.get("maxuploadsize"))),
            min_upload_chunk_size: general
                .and_then(|general| as_u64(general.get("minuploadchunksize"))),
        })
    }

    /// Runs the checks a transfer tool needs before uploading `filename`.
    ///
    /// # Errors
    ///
    /// Returns a [`WikimediaError`] if any request fails or an API answer has
    /// an unexpected shape.
    pub async fn check(
        &self,
        filename: &FileName,
        facts: &FileFacts,
    ) -> Result<CommonsCheck, WikimediaError> {
        let page = self.file_page(filename).await?;
        let duplicates = self.files_with_sha1(facts.sha1).await?;
        let deleted_duplicates = self.deleted_files_with_sha1(facts.sha1).await?;
        let was_deleted = self.was_deleted(filename).await?;
        let site = self.site_info().await?;
        Ok(CommonsCheck {
            page_exists: page.exists,
            existing_file: page.file,
            duplicates,
            deleted_duplicates,
            was_deleted,
            max_upload_size: site.max_upload_size,
            size: facts.size,
            sha1: facts.sha1,
        })
    }

    async fn get(&self, params: &[(&str, &str)]) -> Result<Value, WikimediaError> {
        let response = self
            .client
            .get(self.api_url.clone())
            .query(params)
            .query(&[("format", "json"), ("formatversion", "2")])
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await?;
        Ok(ApiResponseError::parse(status, &body)?)
    }
}

fn file_title(filename: &FileName) -> String {
    format!("File:{filename}")
}

fn file_list(value: Option<&Value>) -> Result<Vec<FileInfo>, WikimediaError> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or_else(|| unexpected("file list is not an array"))?;
    items.iter().map(|item| parse_file_info(item, "")).collect()
}

fn parse_file_info(value: &Value, fallback_name: &str) -> Result<FileInfo, WikimediaError> {
    let size =
        as_u64(value.get("size")).ok_or_else(|| unexpected("missing or invalid file size"))?;
    let sha1 = value
        .get("sha1")
        .and_then(Value::as_str)
        .ok_or_else(|| unexpected("missing SHA-1"))?;
    let sha1 = Sha1Hash::from_hex(sha1)?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("title")
                .and_then(Value::as_str)
                .map(|title| title.strip_prefix("File:").unwrap_or(title))
        })
        .unwrap_or(fallback_name)
        .to_string();
    Ok(FileInfo {
        name,
        size,
        sha1,
        mime: string_field(value, "mime"),
        url: string_field(value, "url"),
    })
}

/// A JSON string member, if it is present and a string.
fn string_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn as_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn unexpected(message: &str) -> WikimediaError {
    WikimediaError::Unexpected {
        message: message.to_string(),
    }
}

fn file_error(path: &Path, source: std::io::Error) -> WikimediaError {
    WikimediaError::File {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "a84d2a201166a7db1d3fdba63dece1b1d068e2f3";
    const BASE36: &str = "jnqovekis95cwt259scunaikycp1wc3";

    #[test]
    fn sha1_hex_and_base36_round_trip() {
        let sha1 = Sha1Hash::from_hex(HEX).expect("hex");
        assert_eq!(sha1.to_hex(), HEX);
        assert_eq!(sha1.to_base36(), BASE36);
        assert_eq!(Sha1Hash::from_base36(BASE36).expect("base36"), sha1);
    }

    #[test]
    fn base36_is_zero_padded_to_31_digits() {
        let sha1 = Sha1Hash::from_hex("0000000000000000000000000000000000000001").expect("hex");
        assert_eq!(sha1.to_base36(), format!("{}1", "0".repeat(30)));
        assert_eq!(
            Sha1Hash::from_base36(&sha1.to_base36()).expect("base36"),
            sha1
        );
    }

    #[test]
    fn sha1_rejects_invalid_values() {
        assert!(Sha1Hash::from_hex("not a hash").is_err());
        assert!(Sha1Hash::from_hex(&"g".repeat(40)).is_err());
        assert!(Sha1Hash::from_base36("not/a/hash").is_err());
    }

    #[test]
    fn facts_for_bytes() {
        let facts = bytes_facts(b"test bytes");
        assert_eq!(facts.size, 10);
        assert_eq!(
            facts.sha1.to_hex(),
            "a2db306ef4dd63447f2e45f711caa4ad08a09e9a"
        );
    }

    #[test]
    fn file_list_uses_name_then_title_then_empty_fallback() {
        let items = serde_json::json!([
            {"name": "Named.jpg", "size": 1, "sha1": HEX},
            {"title": "File:Titled.jpg", "size": 2, "sha1": HEX},
            {"title": "File:File:Nested.jpg", "size": 3, "sha1": HEX},
            {"size": 4, "sha1": HEX}
        ]);
        let names: Vec<String> = file_list(Some(&items))
            .expect("file list")
            .into_iter()
            .map(|file| file.name)
            .collect();
        assert_eq!(names, ["Named.jpg", "Titled.jpg", "File:Nested.jpg", ""]);
    }

    #[test]
    fn file_list_reports_malformed_entries() {
        assert!(matches!(
            file_list(Some(&serde_json::json!([{"name": "Broken.jpg"}]))),
            Err(WikimediaError::Unexpected { .. })
        ));
        assert!(matches!(
            file_list(Some(&serde_json::json!([{"size": 1, "sha1": "bad"}]))),
            Err(WikimediaError::InvalidSha1(_))
        ));
        assert!(matches!(
            file_list(Some(&serde_json::json!({}))),
            Err(WikimediaError::Unexpected { .. })
        ));
        assert!(file_list(None).expect("empty list").is_empty());
        assert!(
            file_list(Some(&Value::Null))
                .expect("empty list")
                .is_empty()
        );
    }

    #[test]
    fn parses_file_info_from_api_shapes() {
        let file = parse_file_info(
            &serde_json::json!({
                "size": "123",
                "sha1": HEX,
                "mime": "image/jpeg",
                "url": "https://example.org/a.jpg"
            }),
            "Example.jpg",
        )
        .expect("file");
        assert_eq!(file.name, "Example.jpg");
        assert_eq!(file.size, 123);
        assert_eq!(file.sha1.to_hex(), HEX);
        assert_eq!(file.mime.as_deref(), Some("image/jpeg"));
    }

    #[test]
    fn check_helpers() {
        let check = CommonsCheck {
            page_exists: false,
            existing_file: None,
            duplicates: vec![],
            deleted_duplicates: vec![],
            was_deleted: false,
            max_upload_size: Some(100),
            size: 100,
            sha1: Sha1Hash::from_hex(HEX).expect("hex"),
        };
        assert!(check.is_free());
        assert!(check.size_allowed());
        assert!(!check.needs_review());
    }

    fn base_check() -> CommonsCheck {
        CommonsCheck {
            page_exists: false,
            existing_file: None,
            duplicates: vec![],
            deleted_duplicates: vec![],
            was_deleted: false,
            max_upload_size: Some(100),
            size: 100,
            sha1: Sha1Hash::from_hex(HEX).expect("hex"),
        }
    }

    fn file_info(name: &str, size: u64, sha1: Sha1Hash) -> FileInfo {
        FileInfo {
            name: name.to_string(),
            size,
            sha1,
            mime: None,
            url: None,
        }
    }

    #[test]
    fn check_helpers_flag_conflicts_and_size_limits() {
        let sha1 = Sha1Hash::from_hex(HEX).expect("hex");

        let mut check = base_check();
        check.page_exists = true;
        assert!(!check.is_free());

        let mut check = base_check();
        check.duplicates.push(file_info("Other.jpg", 100, sha1));
        assert!(!check.is_free());

        let mut check = base_check();
        check.existing_file = Some(file_info("Example.jpg", 100, sha1));
        assert!(check.same_as_existing());
        assert!(!check.is_free());

        check.existing_file = Some(file_info("Example.jpg", 99, sha1));
        assert!(!check.same_as_existing());

        let other_sha1 = Sha1Hash::from_hex(&"0".repeat(40)).expect("hex");
        check.existing_file = Some(file_info("Example.jpg", 100, other_sha1));
        assert!(!check.same_as_existing());

        let mut check = base_check();
        check
            .deleted_duplicates
            .push(file_info("Old.jpg", 10, sha1));
        assert!(check.needs_review());
        assert!(!check.is_free());

        let mut check = base_check();
        check.was_deleted = true;
        assert!(check.needs_review());

        let mut check = base_check();
        check.max_upload_size = Some(99);
        assert!(!check.size_allowed());
        check.max_upload_size = None;
        assert!(check.size_allowed());
    }

    #[test]
    fn sha1_trims_whitespace_and_accepts_uppercase_hex() {
        let upper = format!("  {}  ", HEX.to_uppercase());
        let sha1 = Sha1Hash::from_hex(&upper).expect("hex");
        assert_eq!(sha1.to_hex(), HEX);
        assert_eq!(format!("{sha1}"), HEX);
        assert_eq!(format!("{sha1:?}"), format!("Sha1Hash(\"{HEX}\")"));
    }

    #[test]
    fn base36_accepts_uppercase_and_padded_values() {
        let sha1 = Sha1Hash::from_hex(HEX).expect("hex");
        assert_eq!(
            Sha1Hash::from_base36(&BASE36.to_uppercase()).expect("base36"),
            sha1
        );
        let padded = format!("0{}", "z".repeat(SHA1_BASE36_LEN - 1));
        assert_eq!(
            Sha1Hash::from_base36(&padded).expect("padded").to_base36(),
            padded
        );
    }

    #[test]
    fn sha1_rejects_invalid_base36_boundaries() {
        assert!(Sha1Hash::from_base36("").is_err());
        // 31 base36 digits can represent values above 160 bits.
        assert!(Sha1Hash::from_base36(&"z".repeat(SHA1_BASE36_LEN)).is_err());
        assert!(Sha1Hash::from_base36(&"z".repeat(SHA1_BASE36_LEN + 1)).is_err());
    }

    #[tokio::test]
    async fn file_facts_matches_bytes_facts() {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        std::fs::write(file.path(), b"test bytes").expect("write");
        let facts = file_facts(file.path()).await.expect("facts");
        assert_eq!(facts, bytes_facts(b"test bytes"));
    }

    #[tokio::test]
    async fn file_facts_reports_missing_files() {
        let dir = tempfile::tempdir().expect("temp dir");
        let error = file_facts(dir.path().join("missing.bin"))
            .await
            .expect_err("missing file");
        assert!(matches!(error, WikimediaError::File { .. }));
    }

    #[test]
    fn parse_file_info_rejects_missing_or_invalid_fields() {
        assert!(matches!(
            parse_file_info(&serde_json::json!({"sha1": HEX}), "Example.jpg"),
            Err(WikimediaError::Unexpected { .. })
        ));
        assert!(matches!(
            parse_file_info(&serde_json::json!({"size": 1}), "Example.jpg"),
            Err(WikimediaError::Unexpected { .. })
        ));
        assert!(matches!(
            parse_file_info(&serde_json::json!({"size": -1, "sha1": HEX}), "Example.jpg"),
            Err(WikimediaError::Unexpected { .. })
        ));
        assert!(matches!(
            parse_file_info(
                &serde_json::json!({"size": "ten", "sha1": HEX}),
                "Example.jpg"
            ),
            Err(WikimediaError::Unexpected { .. })
        ));
        assert!(matches!(
            parse_file_info(
                &serde_json::json!({"size": 1, "sha1": "nope"}),
                "Example.jpg"
            ),
            Err(WikimediaError::InvalidSha1(_))
        ));
    }

    #[test]
    fn file_title_uses_the_file_namespace() {
        let name = FileName::new("example.jpg").expect("name");
        assert_eq!(file_title(&name), "File:Example.jpg");
    }

    #[test]
    fn rejects_non_http_api_urls() {
        let client = Client::new();
        assert!(matches!(
            CommonsClient::with_client_and_url(client.clone(), "file:///w/api.php"),
            Err(WikimediaError::InvalidScheme)
        ));
        assert!(matches!(
            CommonsClient::with_client_and_url(client.clone(), "not a url"),
            Err(WikimediaError::InvalidUrl(_))
        ));
        let commons = CommonsClient::with_client(client).expect("commons client");
        assert_eq!(commons.api_url().as_str(), crate::COMMONS_API);
    }

    #[test]
    fn commons_client_debug_and_default_url() {
        let client = CommonsClient::new("mediawiki_upload-test/1.0").expect("client");
        assert_eq!(client.api_url().as_str(), crate::COMMONS_API);
        let debug = format!("{client:?}");
        assert!(debug.contains("CommonsClient"));
        assert!(debug.contains("api_url"));
    }

    #[test]
    fn missing_host_url_errors_convert() {
        let error: WikimediaError = ApiUrlError::MissingHost.into();
        assert!(matches!(error, WikimediaError::MissingHost));
    }

    #[test]
    fn as_u64_handles_non_numeric_values() {
        assert_eq!(as_u64(None), None);
        assert_eq!(as_u64(Some(&serde_json::json!(null))), None);
        assert_eq!(as_u64(Some(&serde_json::json!(true))), None);
        assert_eq!(as_u64(Some(&serde_json::json!([1]))), None);
        assert_eq!(as_u64(Some(&serde_json::json!({}))), None);
        assert_eq!(as_u64(Some(&serde_json::json!(12))), Some(12));
        assert_eq!(as_u64(Some(&serde_json::json!("12"))), Some(12));
        assert_eq!(as_u64(Some(&serde_json::json!("x"))), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_facts_reports_read_errors() {
        let dir = tempfile::tempdir().expect("temp dir");
        let error = file_facts(dir.path()).await.expect_err("directory read");
        assert!(matches!(error, WikimediaError::File { .. }));
    }
}
