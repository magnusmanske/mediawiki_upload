//! Uploading a file to a MediaWiki wiki.

use crate::credentials::Credentials;
use crate::error::{ApiResponseError, UploadError, UploadFailure};
use crate::filename::FileName;
use crate::param;
use reqwest::header::AUTHORIZATION;
use reqwest::multipart::{Form, Part};
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use url::Url;

/// The Action API of Wikimedia Commons.
pub const COMMONS_API: &str = "https://commons.wikimedia.org/w/api.php";

/// The chunk size used by [`UploadRequest::chunked`].
///
/// MediaWiki requires non-final chunks to be at least 1 KiB on Wikimedia
/// wikis; 5 MiB keeps the number of requests moderate while staying far above
/// that minimum.
pub const DEFAULT_CHUNK_SIZE: u64 = 5 * 1024 * 1024;

/// A single upload request.
///
/// The filename is normalized by [`FileName`]. Everything else is optional:
/// by default no warnings are ignored and no warnings block the upload, so
/// the wiki is free to report them and the caller can decide what to do.
#[must_use]
#[derive(Debug, Clone)]
pub struct UploadRequest {
    filename: FileName,
    text: String,
    comment: String,
    ignore_warnings: bool,
    blocking_warnings: Vec<String>,
    chunk_size: Option<u64>,
    tags: Vec<String>,
}

impl UploadRequest {
    /// Creates a request for `filename` with an empty description.
    pub fn new(filename: FileName) -> Self {
        Self {
            filename,
            text: String::new(),
            comment: String::new(),
            ignore_warnings: false,
            blocking_warnings: Vec::new(),
            chunk_size: None,
            tags: Vec::new(),
        }
    }

    /// Sets the initial wikitext of the file description page.
    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.text = text.into();
        self
    }

    /// Sets the upload comment, which also appears in the upload log.
    pub fn comment(mut self, comment: impl Into<String>) -> Self {
        self.comment = comment.into();
        self
    }

    /// Ignores warnings when the wiki reports them, by passing
    /// `ignorewarnings`.
    ///
    /// This is off by default. Ignoring warnings can overwrite an existing
    /// file, so enable it only when the caller has checked the target name or
    /// when warnings are inspected with [`Self::blocking_warnings`].
    pub fn ignore_warnings(mut self) -> Self {
        self.ignore_warnings = true;
        self
    }

    /// Keeps warnings from being ignored, which is the default.
    pub fn respect_warnings(mut self) -> Self {
        self.ignore_warnings = false;
        self
    }

    /// Warning keys that must still stop the upload when warnings are being
    /// ignored.
    ///
    /// When this is non-empty, the first upload request is made without
    /// `ignorewarnings`. If the wiki reports only cosmetic warnings, the
    /// stashed file is published; if one of these keys is present, the upload
    /// is refused and the warnings are returned in [`UploadFailure`].
    pub fn blocking_warnings<I, S>(mut self, warnings: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for warning in warnings {
            push_unique(&mut self.blocking_warnings, warning.as_ref());
        }
        self
    }

    /// Refuses byte-identical re-uploads, as the Flickr2Commons tool does.
    ///
    /// This adds the `duplicate` and `duplicate-archive` warnings to the
    /// blocking list.
    pub fn block_duplicates(mut self) -> Self {
        push_unique(&mut self.blocking_warnings, "duplicate");
        push_unique(&mut self.blocking_warnings, "duplicate-archive");
        self
    }

    /// Change tags to apply to the upload log entry and file version.
    ///
    /// MediaWiki expects a `|`-separated list. Empty values and duplicates are
    /// dropped. The tags must already exist on the wiki.
    pub fn tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for tag in tags {
            push_unique(&mut self.tags, tag.as_ref().trim());
        }
        self
    }

    /// Uploads files larger than [`DEFAULT_CHUNK_SIZE`] in chunks.
    ///
    /// Smaller files use a single request. Use [`Self::chunk_size`] to choose
    /// a different threshold and chunk size.
    pub fn chunked(mut self) -> Self {
        self.chunk_size = Some(DEFAULT_CHUNK_SIZE);
        self
    }

    /// Uploads files larger than `bytes` in chunks of at most `bytes`.
    ///
    /// This is also the threshold: a file no larger than `bytes` is uploaded
    /// in one request. A value of `0` disables chunking. The wiki's minimum
    /// chunk size still applies, so do not choose less than a few KiB.
    pub fn chunk_size(mut self, bytes: u64) -> Self {
        self.chunk_size = (bytes > 0).then_some(bytes);
        self
    }

    /// The normalized target file name.
    pub fn filename(&self) -> &FileName {
        &self.filename
    }

    /// Whether the first upload request may apply `ignorewarnings` directly.
    fn sends_ignorewarnings(&self) -> bool {
        self.ignore_warnings && self.blocking_warnings.is_empty()
    }

    /// The chunk size to use for a file of `size` bytes, if it should be chunked.
    fn chunk_size_for(&self, size: u64) -> Option<u64> {
        self.chunk_size.filter(|&chunk_size| size > chunk_size)
    }
}

/// Pushes `value` unless it is empty or already in `list`.
fn push_unique(list: &mut Vec<String>, value: &str) {
    if !value.is_empty() && !list.iter().any(|existing| existing.as_str() == value) {
        list.push(value.to_string());
    }
}

/// A successful upload.
#[derive(Debug, Clone)]
pub struct UploadSuccess {
    /// The file name the wiki stored, which may have been normalized further.
    pub filename: String,

    /// Any warnings the wiki returned with the successful upload.
    pub warnings: BTreeMap<String, Value>,
}

/// An OAuth-authenticated client for uploading files.
#[derive(Clone)]
pub struct Uploader {
    api_url: Url,
    client: Client,
    credentials: Credentials,
}

impl std::fmt::Debug for Uploader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Uploader")
            .field("api_url", &self.api_url)
            .field("credentials", &self.credentials)
            .finish_non_exhaustive()
    }
}

impl Uploader {
    /// Creates an uploader with a dedicated HTTP client.
    ///
    /// The client identifies itself with `user_agent` and does not follow
    /// redirects, so a redirect cannot turn an authenticated POST into
    /// something else. There is no overall or read timeout, because a large
    /// upload may legitimately take a long time; use [`Self::with_client`] to
    /// supply a client with timeouts suited to the tool.
    ///
    /// # Errors
    ///
    /// Returns [`UploadError::InvalidUrl`], [`UploadError::InvalidScheme`] or
    /// [`UploadError::MissingHost`] if `api_url` is not a usable HTTP(S) URL,
    /// and [`UploadError::Http`] if the HTTP client cannot be built.
    pub fn new(
        api_url: impl AsRef<str>,
        user_agent: impl AsRef<str>,
        credentials: Credentials,
    ) -> Result<Self, UploadError> {
        let client = Client::builder()
            .user_agent(user_agent.as_ref())
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Self::with_client(api_url, client, credentials)
    }

    /// Creates an uploader around an existing HTTP client.
    ///
    /// The client must carry a User-Agent header, as Wikimedia's policy
    /// requires. This is also the way to use session cookies or a custom TLS
    /// or proxy configuration.
    ///
    /// # Errors
    ///
    /// Returns [`UploadError::InvalidUrl`], [`UploadError::InvalidScheme`] or
    /// [`UploadError::MissingHost`] if `api_url` is not a usable HTTP(S) URL.
    pub fn with_client(
        api_url: impl AsRef<str>,
        client: Client,
        credentials: Credentials,
    ) -> Result<Self, UploadError> {
        let api_url = crate::api_url::parse(api_url.as_ref())?;
        Ok(Self {
            api_url,
            client,
            credentials,
        })
    }

    /// Creates an uploader for Wikimedia Commons.
    ///
    /// # Errors
    ///
    /// See [`Self::new`].
    pub fn commons(
        user_agent: impl AsRef<str>,
        credentials: Credentials,
    ) -> Result<Self, UploadError> {
        Self::new(COMMONS_API, user_agent, credentials)
    }

    /// The Action API URL this uploader talks to.
    pub fn api_url(&self) -> &Url {
        &self.api_url
    }

    /// Uploads an in-memory file.
    ///
    /// # Errors
    ///
    /// Returns an [`UploadError`] when a request fails, the wiki reports an API
    /// error, or the upload is refused by its warnings.
    pub async fn upload_bytes(
        &self,
        bytes: impl Into<Vec<u8>>,
        request: UploadRequest,
    ) -> Result<UploadSuccess, UploadError> {
        let bytes = bytes.into();
        let size = bytes.len() as u64;
        if let Some(chunk_size) = request.chunk_size_for(size) {
            return self
                .upload_bytes_chunked(bytes, size, chunk_size, request)
                .await;
        }
        let part = Part::bytes(bytes).file_name(request.filename.as_str().to_string());
        self.upload_part(&request, part).await
    }

    /// Uploads a file from disk, streaming it into the multipart request.
    ///
    /// Files larger than the request's `chunk_size` are uploaded in chunks
    /// instead.
    ///
    /// # Errors
    ///
    /// Returns an [`UploadError`] when the file cannot be read or is not a
    /// regular file, a request fails, the wiki reports an API error, or the
    /// upload is refused by its warnings.
    pub async fn upload_file(
        &self,
        path: impl AsRef<Path>,
        request: UploadRequest,
    ) -> Result<UploadSuccess, UploadError> {
        let path = path.as_ref();
        let metadata = tokio::fs::metadata(path)
            .await
            .map_err(|source| file_error(path, source))?;
        if !metadata.is_file() {
            return Err(UploadError::NotAFile {
                path: path.to_path_buf(),
            });
        }
        let size = metadata.len();
        if let Some(chunk_size) = request.chunk_size_for(size) {
            return self
                .upload_file_chunked(path, size, chunk_size, request)
                .await;
        }
        let part = Part::file(path)
            .await
            .map_err(|source| file_error(path, source))?;
        let part = part.file_name(request.filename.as_str().to_string());
        self.upload_part(&request, part).await
    }

    /// Publishes a file that MediaWiki left in the upload stash.
    ///
    /// An [`UploadFailure`] carries the `file_key` of such a file. A caller
    /// that has inspected the warnings and decided to publish anyway can pass
    /// it here together with the request used for the upload.
    ///
    /// # Errors
    ///
    /// Returns an [`UploadError`] when a request fails, the wiki reports an API
    /// error, or it refuses to publish the stashed file.
    pub async fn publish_stashed(
        &self,
        request: &UploadRequest,
        file_key: &str,
    ) -> Result<UploadSuccess, UploadError> {
        let token = self.csrf_token().await?;
        let status = self.stashed_upload(request, &token, file_key, true).await?;
        upload_success(status, request)
    }

    async fn upload_part(
        &self,
        request: &UploadRequest,
        part: Part,
    ) -> Result<UploadSuccess, UploadError> {
        let token = self.csrf_token().await?;
        let fields = upload_fields(request, &token);
        let status = self.send_multipart(&fields, "file", part).await?;
        let status = self.handle_warnings(request, &token, status, None).await?;
        upload_success(status, request)
    }

    async fn send_multipart(
        &self,
        fields: &[(String, String)],
        name: &str,
        part: Part,
    ) -> Result<UploadStatus, UploadError> {
        let form = multipart_form(fields, name, part);
        let builder = self.client.post(self.api_url.clone()).multipart(form);
        let builder = self.authorize(builder, "POST", &[])?;
        let answer = self.send(builder).await?;
        parse_upload(&answer)
    }

    async fn upload_bytes_chunked(
        &self,
        bytes: Vec<u8>,
        size: u64,
        chunk_size: u64,
        request: UploadRequest,
    ) -> Result<UploadSuccess, UploadError> {
        let mut upload = ChunkUpload::start(self, &request, size).await?;
        let chunk_len = usize::try_from(chunk_size).unwrap_or(usize::MAX).max(1);
        for chunk in bytes.chunks(chunk_len) {
            upload.send(chunk.to_vec()).await?;
        }
        upload.finish().await
    }

    async fn upload_file_chunked(
        &self,
        path: &Path,
        size: u64,
        chunk_size: u64,
        request: UploadRequest,
    ) -> Result<UploadSuccess, UploadError> {
        let mut file = tokio::fs::File::open(path)
            .await
            .map_err(|source| file_error(path, source))?;
        let mut upload = ChunkUpload::start(self, &request, size).await?;
        let mut offset = 0u64;
        while offset < size {
            let this_len = usize::try_from((size - offset).min(chunk_size))
                .map_err(|_| UploadError::ChunkTooLarge(chunk_size))?;
            let mut buffer = vec![0u8; this_len];
            file.read_exact(&mut buffer)
                .await
                .map_err(|source| file_error(path, source))?;
            upload.send(buffer).await?;
            offset += this_len as u64;
        }
        upload.finish().await
    }

    async fn commit_stashed(
        &self,
        request: &UploadRequest,
        token: &str,
        initial_file_key: &str,
    ) -> Result<UploadSuccess, UploadError> {
        let status = self
            .stashed_upload(
                request,
                token,
                initial_file_key,
                request.sends_ignorewarnings(),
            )
            .await?;
        let status = self
            .handle_warnings(request, token, status, Some(initial_file_key))
            .await?;
        upload_success(status, request)
    }

    /// Applies the blocking-warning policy to an upload that came back with
    /// warnings, publishing the stash when the caller ignores warnings and no
    /// blocking warning is present.
    async fn handle_warnings(
        &self,
        request: &UploadRequest,
        token: &str,
        mut status: UploadStatus,
        fallback_file_key: Option<&str>,
    ) -> Result<UploadStatus, UploadError> {
        if status.result == "Warning" && !request.blocking_warnings.is_empty() {
            if has_blocking_warning(request, &status) {
                return Err(UploadError::Upload(upload_failure(status)));
            }
            if request.ignore_warnings {
                let file_key = status
                    .filekey
                    .take()
                    .or_else(|| fallback_file_key.map(str::to_string))
                    .ok_or(UploadError::MissingFileKey)?;
                status = self.stashed_upload(request, token, &file_key, true).await?;
            }
        }
        Ok(status)
    }

    async fn stashed_upload(
        &self,
        request: &UploadRequest,
        token: &str,
        file_key: &str,
        ignore_warnings: bool,
    ) -> Result<UploadStatus, UploadError> {
        let fields = stashed_fields(request, token, file_key, ignore_warnings);
        let answer = self.post_form(&fields).await?;
        parse_upload(&answer)
    }

    async fn csrf_token(&self) -> Result<String, UploadError> {
        let params = [
            param("action", "query"),
            param("meta", "tokens"),
            param("type", "csrf"),
            param("format", "json"),
        ];
        let answer = self.post_form(&params).await?;
        answer
            .pointer("/query/tokens/csrftoken")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| UploadError::MissingToken {
                body: answer.to_string(),
            })
    }

    async fn post_form(&self, params: &[(String, String)]) -> Result<Value, UploadError> {
        let builder = self.client.post(self.api_url.clone()).form(params);
        let builder = self.authorize(builder, "POST", params)?;
        self.send(builder).await
    }

    fn authorize(
        &self,
        builder: RequestBuilder,
        method: &str,
        params: &[(String, String)],
    ) -> Result<RequestBuilder, UploadError> {
        Ok(match &self.credentials {
            Credentials::OAuth1(oauth) => builder.header(
                AUTHORIZATION,
                oauth.authorization_header(method, self.api_url.as_str(), params)?,
            ),
            Credentials::Bearer(token) => builder.bearer_auth(token),
            Credentials::None => builder,
        })
    }

    async fn send(&self, builder: RequestBuilder) -> Result<Value, UploadError> {
        let response = builder.send().await?;
        let status = response.status();
        let body = response.text().await?;
        Ok(ApiResponseError::parse(status, &body)?)
    }
}

/// A chunked upload in progress.
struct ChunkUpload<'a> {
    uploader: &'a Uploader,
    request: &'a UploadRequest,
    token: String,
    size: u64,
    offset: u64,
    file_key: Option<String>,
    index: usize,
}

impl<'a> ChunkUpload<'a> {
    async fn start(
        uploader: &'a Uploader,
        request: &'a UploadRequest,
        size: u64,
    ) -> Result<Self, UploadError> {
        let token = uploader.csrf_token().await?;
        Ok(Self {
            uploader,
            request,
            token,
            size,
            offset: 0,
            file_key: None,
            index: 0,
        })
    }

    async fn upload_chunk(&self, chunk: Vec<u8>) -> Result<UploadStatus, UploadError> {
        let mut fields = common_fields(self.request);
        fields.extend([
            param("filesize", self.size),
            param("offset", self.offset),
            param("stash", 1),
            param("ignorewarnings", 1),
            param("token", &self.token),
        ]);
        if let Some(file_key) = self.file_key.as_deref() {
            fields.push(param("filekey", file_key));
        }

        let part = Part::bytes(chunk).file_name(format!("chunk-{}", self.index));
        self.uploader.send_multipart(&fields, "chunk", part).await
    }

    async fn send(&mut self, chunk: Vec<u8>) -> Result<(), UploadError> {
        let chunk_len = chunk.len() as u64;
        let is_last = self.offset + chunk_len >= self.size;
        let status = self.upload_chunk(chunk).await?;

        let result_ok = if is_last {
            matches!(status.result.as_str(), "Success" | "Continue" | "Warning")
        } else {
            status.result == "Continue"
        };
        if !result_ok {
            return Err(UploadError::UnexpectedChunkResult {
                result: status.result,
            });
        }

        let expected_offset = self.offset + chunk_len;
        if let Some(offset) = status.offset
            && offset != expected_offset
        {
            return Err(UploadError::UnexpectedChunkOffset {
                expected: expected_offset,
                actual: offset,
            });
        }

        self.file_key = Some(
            status
                .filekey
                .or_else(|| self.file_key.take())
                .ok_or(UploadError::MissingFileKey)?,
        );
        self.offset = expected_offset;
        self.index += 1;
        Ok(())
    }

    async fn finish(self) -> Result<UploadSuccess, UploadError> {
        let file_key = self.file_key.ok_or(UploadError::MissingFileKey)?;
        self.uploader
            .commit_stashed(self.request, &self.token, &file_key)
            .await
    }
}

/// Builds a multipart form from text fields and one file part.
fn multipart_form(fields: &[(String, String)], name: &str, part: Part) -> Form {
    let form = fields.iter().fold(Form::new(), |form, (key, value)| {
        form.text(key.clone(), value.clone())
    });
    form.part(name.to_owned(), part)
}

/// The action, format, assertion and file name shared by upload requests.
fn common_fields(request: &UploadRequest) -> Vec<(String, String)> {
    vec![
        param("action", "upload"),
        param("format", "json"),
        param("assert", "user"),
        param("filename", request.filename.as_str()),
    ]
}

/// The parameters shared by every upload request.
fn base_fields(request: &UploadRequest) -> Vec<(String, String)> {
    let mut fields = common_fields(request);
    fields.push(param("comment", &request.comment));
    fields.push(param("text", &request.text));
    if !request.tags.is_empty() {
        fields.push(param("tags", request.tags.join("|")));
    }
    fields
}

/// The parameters MediaWiki needs for a first, unchunked upload request.
fn upload_fields(request: &UploadRequest, token: &str) -> Vec<(String, String)> {
    let mut fields = base_fields(request);
    fields.push(param("token", token));
    if request.sends_ignorewarnings() {
        fields.push(param("ignorewarnings", 1));
    }
    fields
}

/// The parameters for publishing a file that MediaWiki stashed, either after
/// warnings or after a chunked upload. The file is identified by `file_key`;
/// there is no file part.
fn stashed_fields(
    request: &UploadRequest,
    token: &str,
    file_key: &str,
    ignore_warnings: bool,
) -> Vec<(String, String)> {
    let mut fields = base_fields(request);
    fields.push(param("token", token));
    fields.push(param("filekey", file_key));
    if ignore_warnings {
        fields.push(param("ignorewarnings", 1));
    }
    fields
}

#[derive(Debug, Deserialize)]
struct UploadStatus {
    #[serde(default)]
    result: String,
    filename: Option<String>,
    filekey: Option<String>,
    offset: Option<u64>,
    #[serde(default)]
    warnings: BTreeMap<String, Value>,
}

fn parse_upload(answer: &Value) -> Result<UploadStatus, UploadError> {
    let upload = answer
        .get("upload")
        .filter(|upload| !upload.is_null())
        .ok_or_else(|| UploadError::MissingUpload {
            body: answer.to_string(),
        })?;
    UploadStatus::deserialize(upload).map_err(|source| UploadError::MalformedUpload {
        source,
        value: upload.clone(),
    })
}

fn upload_success(
    status: UploadStatus,
    request: &UploadRequest,
) -> Result<UploadSuccess, UploadError> {
    if status.result != "Success" {
        return Err(UploadError::Upload(upload_failure(status)));
    }
    Ok(UploadSuccess {
        filename: status
            .filename
            .unwrap_or_else(|| request.filename.as_str().to_string()),
        warnings: status.warnings,
    })
}

fn upload_failure(status: UploadStatus) -> UploadFailure {
    UploadFailure {
        result: status.result,
        warnings: status.warnings,
        file_key: status.filekey,
    }
}

fn has_blocking_warning(request: &UploadRequest, status: &UploadStatus) -> bool {
    request
        .blocking_warnings
        .iter()
        .any(|key| warning_is_present(status.warnings.get(key)))
}

/// Warnings that are present and say something. MediaWiki represents a
/// duplicate list as an array; an empty list means there was no duplicate.
/// A key that is present otherwise counts as a warning, as in the PHP tools.
fn warning_is_present(value: Option<&Value>) -> bool {
    match value {
        None => false,
        Some(Value::Array(values)) => !values.is_empty(),
        Some(Value::Object(values)) => !values.is_empty(),
        Some(_) => true,
    }
}

fn file_error(path: &Path, source: std::io::Error) -> UploadError {
    UploadError::File {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filename::FileName;
    use serde_json::json;

    fn request() -> UploadRequest {
        UploadRequest::new(FileName::new("Example.jpg").expect("name"))
    }

    #[test]
    fn ignore_warnings_without_checks_is_sent() {
        let fields = upload_fields(&request().ignore_warnings(), "token");
        assert!(fields.contains(&("ignorewarnings".to_string(), "1".to_string())));
    }

    #[test]
    fn respect_warnings_removes_ignorewarnings() {
        let request = request().ignore_warnings().respect_warnings();
        let fields = upload_fields(&request, "token");
        assert!(!fields.iter().any(|(key, _)| key == "ignorewarnings"));
    }

    #[test]
    fn blocking_warnings_prevent_ignorewarnings_in_the_first_request() {
        let fields = upload_fields(&request().ignore_warnings().block_duplicates(), "token");
        assert!(!fields.iter().any(|(key, _)| key == "ignorewarnings"));
    }

    #[test]
    fn stashed_fields_carry_the_file_key_and_no_file() {
        let fields = stashed_fields(&request(), "token", "file-key", true);
        assert!(!fields.iter().any(|(key, _)| key == "file"));
        assert!(fields.contains(&("filekey".to_string(), "file-key".to_string())));
        assert!(fields.contains(&("ignorewarnings".to_string(), "1".to_string())));
    }

    #[test]
    fn change_tags_are_sent_once() {
        let request = request().tags(["flickr2commons", "flickr2commons", ""]);
        assert_eq!(request.tags, vec!["flickr2commons".to_string()]);
        let fields = upload_fields(&request, "token");
        assert!(fields.contains(&("tags".to_string(), "flickr2commons".to_string())));
        let fields = stashed_fields(&request, "token", "file-key", false);
        assert!(fields.contains(&("tags".to_string(), "flickr2commons".to_string())));
    }

    #[test]
    fn no_tags_means_no_parameter() {
        let fields = upload_fields(&request(), "token");
        assert!(!fields.iter().any(|(key, _)| key == "tags"));
    }

    #[test]
    fn accepts_warning_slices() {
        let request = request().blocking_warnings(["duplicate", "duplicate"]);
        assert_eq!(request.blocking_warnings, vec!["duplicate".to_string()]);
    }

    #[test]
    fn chunk_size_zero_disables_chunking() {
        assert!(request().chunk_size(0).chunk_size.is_none());
        assert_eq!(request().chunked().chunk_size, Some(DEFAULT_CHUNK_SIZE));
    }

    #[test]
    fn warning_values_are_present_as_in_php() {
        assert!(!warning_is_present(None));
        assert!(!warning_is_present(Some(&json!([]))));
        assert!(!warning_is_present(Some(&json!({}))));
        assert!(warning_is_present(Some(&json!(null))));
        assert!(warning_is_present(Some(&json!(""))));
        assert!(warning_is_present(Some(&json!(false))));
        assert!(warning_is_present(Some(&json!(["Other.jpg"]))));
        assert!(warning_is_present(Some(&json!("Other.jpg"))));
        assert!(warning_is_present(Some(&json!(true))));
    }

    #[test]
    fn filename_is_normalized() {
        let request = UploadRequest::new(FileName::new("example image.jpg").expect("name"));
        assert_eq!(request.filename().as_str(), "Example_image.jpg");
    }

    #[test]
    fn tags_are_trimmed_and_deduplicated() {
        let request = request().tags([" flickr2commons ", "", "flickr2commons", "other"]);
        assert_eq!(request.tags, ["flickr2commons", "other"]);
    }

    #[test]
    fn block_duplicates_adds_both_warning_keys_once() {
        let request = request()
            .blocking_warnings(["duplicate"])
            .block_duplicates()
            .block_duplicates();
        assert_eq!(
            request.blocking_warnings,
            ["duplicate", "duplicate-archive"]
        );
    }

    #[test]
    fn chunk_size_is_the_threshold_not_a_limit() {
        let sized = request().chunk_size(10);
        assert_eq!(sized.chunk_size_for(10), None);
        assert_eq!(sized.chunk_size_for(11), Some(10));
        assert_eq!(request().chunk_size_for(1_000_000), None);
    }

    #[test]
    fn common_and_base_fields_carry_request_data() {
        let request = request().comment("a comment").text("== Summary ==");
        assert_eq!(
            common_fields(&request),
            vec![
                ("action".to_string(), "upload".to_string()),
                ("format".to_string(), "json".to_string()),
                ("assert".to_string(), "user".to_string()),
                ("filename".to_string(), "Example.jpg".to_string()),
            ]
        );
        let fields = base_fields(&request);
        assert!(fields.contains(&("comment".to_string(), "a comment".to_string())));
        assert!(fields.contains(&("text".to_string(), "== Summary ==".to_string())));
    }

    #[test]
    fn parse_upload_reads_the_upload_object() {
        let status = parse_upload(&json!({
            "upload": {
                "result": "Warning",
                "filename": "Other.jpg",
                "filekey": "key",
                "offset": 12,
                "warnings": {"exists": "Other.jpg"}
            }
        }))
        .expect("status");
        assert_eq!(status.result, "Warning");
        assert_eq!(status.filename.as_deref(), Some("Other.jpg"));
        assert_eq!(status.filekey.as_deref(), Some("key"));
        assert_eq!(status.offset, Some(12));
        assert!(status.warnings.contains_key("exists"));
    }

    #[test]
    fn parse_upload_rejects_missing_or_malformed_uploads() {
        assert!(matches!(
            parse_upload(&json!({})),
            Err(UploadError::MissingUpload { .. })
        ));
        assert!(matches!(
            parse_upload(&json!({"upload": null})),
            Err(UploadError::MissingUpload { .. })
        ));
        assert!(matches!(
            parse_upload(&json!({"upload": "not an object"})),
            Err(UploadError::MalformedUpload { .. })
        ));
        assert!(matches!(
            parse_upload(&json!({"upload": {"offset": "not a number"}})),
            Err(UploadError::MalformedUpload { .. })
        ));
    }

    #[test]
    fn upload_success_uses_the_returned_or_requested_name() {
        let status = |filename: Option<&str>| UploadStatus {
            result: "Success".to_string(),
            filename: filename.map(str::to_string),
            filekey: None,
            offset: None,
            warnings: BTreeMap::new(),
        };
        assert_eq!(
            upload_success(status(Some("Stored.jpg")), &request())
                .expect("success")
                .filename,
            "Stored.jpg"
        );
        assert_eq!(
            upload_success(status(None), &request())
                .expect("success")
                .filename,
            "Example.jpg"
        );
    }

    #[test]
    fn upload_success_rejects_non_success_results() {
        let status = UploadStatus {
            result: "Warning".to_string(),
            filename: None,
            filekey: None,
            offset: None,
            warnings: BTreeMap::from([("exists".to_string(), json!("Other.jpg"))]),
        };
        match upload_success(status, &request()) {
            Err(UploadError::Upload(failure)) => {
                assert_eq!(failure.result, "Warning");
                assert!(failure.warnings.contains_key("exists"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn blocking_warnings_ignore_empty_collections() {
        fn status(warnings: Value) -> UploadStatus {
            serde_json::from_value(json!({"result": "Warning", "warnings": warnings}))
                .expect("status")
        }
        let request = request().block_duplicates();
        assert!(!has_blocking_warning(
            &request,
            &status(json!({"duplicate": []}))
        ));
        assert!(!has_blocking_warning(
            &request,
            &status(json!({"duplicate": {}}))
        ));
        assert!(has_blocking_warning(
            &request,
            &status(json!({"duplicate": ["Other.jpg"]}))
        ));
        assert!(has_blocking_warning(
            &request,
            &status(json!({"duplicate-archive": "Old.jpg"}))
        ));
        assert!(!has_blocking_warning(
            &request,
            &status(json!({"was-deleted": "Example.jpg"}))
        ));
    }

    #[test]
    fn uploader_rejects_invalid_urls_and_defaults_to_commons() {
        let result = Uploader::new("not a url", "test/1.0", crate::Credentials::None);
        assert!(matches!(result, Err(UploadError::InvalidUrl(_))));

        let uploader = Uploader::commons("test/1.0", crate::Credentials::None).expect("commons");
        assert_eq!(uploader.api_url().as_str(), COMMONS_API);
    }

    #[test]
    fn uploader_redacts_credentials_in_debug() {
        let uploader = Uploader::new(
            "https://example.org/w/api.php",
            "test/1.0",
            crate::Credentials::bearer("secret-token"),
        )
        .expect("uploader");
        let debug = format!("{uploader:?}");
        assert!(!debug.contains("secret-token"));
        assert!(debug.contains("example.org"));
        assert!(debug.contains("/w/api.php"));
    }
}
