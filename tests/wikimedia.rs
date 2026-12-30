//! Integration tests for the Wikimedia Commons API checks.

#![cfg(feature = "wikimedia")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use mediawiki_upload::ApiResponseError;
use mediawiki_upload::FileName;
use mediawiki_upload::wikimedia::{
    CommonsClient, FileFacts, Sha1Hash, WikimediaError, bytes_facts,
};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const HEX: &str = "a84d2a201166a7db1d3fdba63dece1b1d068e2f3";

fn client(server: &MockServer) -> CommonsClient {
    let http = reqwest::Client::builder()
        .user_agent("mediawiki_upload-test/1.0")
        .build()
        .expect("client");
    CommonsClient::with_client_and_url(http, format!("{}/w/api.php", server.uri()))
        .expect("CommonsClient")
}

#[tokio::test]
async fn checks_commons_through_the_api() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("titles", "File:Example.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "pages": [{
                    "title": "File:Example.jpg",
                    "imageinfo": [{
                        "size": 10,
                        "sha1": HEX,
                        "mime": "image/jpeg",
                        "url": "https://upload.wikimedia.org/example.jpg"
                    }]
                }]
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("list", "allimages"))
        .and(query_param("aisha1", HEX))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "allimages": [{
                    "name": "Other.jpg",
                    "size": 10,
                    "sha1": HEX,
                    "mime": "image/jpeg"
                }]
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("list", "filearchive"))
        .and(query_param("fasha1", HEX))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "filearchive": [{
                    "name": "Old.jpg",
                    "size": "10",
                    "sha1": HEX
                }]
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("list", "logevents"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"logevents": [{"title": "File:Example.jpg"}]}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("meta", "siteinfo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "general": {"maxuploadsize": 1000, "minuploadchunksize": 1024}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let filename = FileName::new("Example.jpg").expect("name");
    let facts = FileFacts {
        size: 10,
        sha1: Sha1Hash::from_hex(HEX).expect("sha1"),
    };
    let check = client(&server)
        .check(&filename, &facts)
        .await
        .expect("check");

    assert!(check.page_exists);
    assert_eq!(
        check.existing_file.as_ref().map(|file| file.name.as_str()),
        Some("Example.jpg")
    );
    assert_eq!(check.duplicates.len(), 1);
    assert_eq!(check.duplicates[0].name, "Other.jpg");
    assert_eq!(check.deleted_duplicates.len(), 1);
    assert_eq!(check.deleted_duplicates[0].name, "Old.jpg");
    assert!(check.was_deleted);
    assert_eq!(check.max_upload_size, Some(1000));
    assert!(check.same_as_existing());
    assert!(!check.is_free());
    assert!(check.needs_review());
    assert!(check.size_allowed());
}

#[tokio::test]
async fn reports_api_errors() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "error": {"code": "invalidsha1hash", "info": "The SHA1 hash provided is not valid."}
        })))
        .mount(&server)
        .await;

    let error = client(&server)
        .files_with_sha1(Sha1Hash::from_hex(HEX).expect("sha1"))
        .await
        .expect_err("API error");
    assert!(error.to_string().contains("invalidsha1hash"));
}

#[tokio::test]
async fn malformed_imageinfo_is_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("titles", "File:Example.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "pages": [{
                    "title": "File:Example.jpg",
                    "imageinfo": [{"mime": "image/jpeg"}]
                }]
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let filename = FileName::new("Example.jpg").expect("name");
    let error = client(&server)
        .file_page(&filename)
        .await
        .expect_err("malformed imageinfo");
    assert!(matches!(error, WikimediaError::Unexpected { .. }));
}

#[tokio::test]
async fn malformed_deletion_log_is_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("list", "logevents"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"logevents": "not-an-array"}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let filename = FileName::new("Example.jpg").expect("name");
    let error = client(&server)
        .was_deleted(&filename)
        .await
        .expect_err("malformed logevents");
    assert!(matches!(error, WikimediaError::Unexpected { .. }));
}

#[test]
fn bytes_facts_are_hex_sha1() {
    let facts = bytes_facts(b"test bytes");
    assert_eq!(facts.size, 10);
    assert_eq!(facts.sha1.to_hex().len(), 40);
}

#[tokio::test]
async fn file_page_reports_missing_and_empty_pages() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("titles", "File:Missing.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"pages": [{"title": "File:Missing.jpg", "missing": true}]}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("titles", "File:Empty.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"pages": [{"title": "File:Empty.jpg"}]}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    let missing = client
        .file_page(&FileName::new("Missing.jpg").expect("name"))
        .await
        .expect("page");
    assert!(!missing.exists);
    assert!(missing.file.is_none());

    let empty = client
        .file_page(&FileName::new("Empty.jpg").expect("name"))
        .await
        .expect("page");
    assert!(empty.exists);
    assert!(empty.file.is_none());
}

#[tokio::test]
async fn empty_file_lists_are_not_errors() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("list", "allimages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("list", "filearchive"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"filearchive": []}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("list", "logevents"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"logevents": null}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    let sha1 = Sha1Hash::from_hex(HEX).expect("sha1");
    assert!(
        client
            .files_with_sha1(sha1)
            .await
            .expect("allimages")
            .is_empty()
    );
    assert!(
        client
            .deleted_files_with_sha1(sha1)
            .await
            .expect("filearchive")
            .is_empty()
    );
    assert!(
        !client
            .was_deleted(&FileName::new("Example.jpg").expect("name"))
            .await
            .expect("logevents")
    );
}

#[tokio::test]
async fn site_info_handles_missing_or_invalid_general() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("meta", "siteinfo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"general": {"maxuploadsize": "nope", "minuploadchunksize": 2048}}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let info = client(&server).site_info().await.expect("site info");
    assert_eq!(info.max_upload_size, None);
    assert_eq!(info.min_upload_chunk_size, Some(2048));
}

#[tokio::test]
async fn site_info_without_general_is_empty() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("meta", "siteinfo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let info = client(&server).site_info().await.expect("site info");
    assert_eq!(info.max_upload_size, None);
    assert_eq!(info.min_upload_chunk_size, None);
}

#[tokio::test]
async fn non_array_imageinfo_is_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"pages": [{"title": "File:Example.jpg", "imageinfo": "nope"}]}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let error = client(&server)
        .file_page(&FileName::new("Example.jpg").expect("name"))
        .await
        .expect_err("malformed imageinfo");
    assert!(matches!(error, WikimediaError::Unexpected { .. }));
}

#[tokio::test]
async fn http_errors_are_reported_as_api_response_errors() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .respond_with(ResponseTemplate::new(503).set_body_string("service unavailable"))
        .expect(1)
        .mount(&server)
        .await;

    let error = client(&server).site_info().await.expect_err("HTTP error");
    match error {
        WikimediaError::ApiResponse(ApiResponseError::HttpStatus { status, .. }) => {
            assert_eq!(status.as_u16(), 503);
        }
        other => panic!("unexpected error: {other:?}"),
    }
}
