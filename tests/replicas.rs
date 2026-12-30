//! Integration tests for the Toolforge replica checks.
//!
//! These need Toolforge replica credentials and network access, so they are
//! ignored by default. Run them on Toolforge with:
//!
//! ```sh
//! cargo test --features toolforge-replicas --test replicas -- --ignored
//! ```

#![cfg(feature = "toolforge-replicas")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use mediawiki_upload::FileName;
use mediawiki_upload::wikimedia::{CommonsClient, CommonsReplicas, FileFacts, bytes_facts};

#[tokio::test]
#[ignore = "requires Toolforge replica credentials and network access"]
async fn checks_a_known_commons_file_through_the_replicas() {
    let filename = FileName::new("Example.jpg").expect("file name");
    let client = CommonsClient::new("mediawiki_upload-test/1.0").expect("Commons client");
    let page = client.file_page(&filename).await.expect("file page");
    let existing = page.file.expect("Example.jpg should exist on Commons");
    let facts = FileFacts {
        size: existing.size,
        sha1: existing.sha1,
    };

    let check = CommonsReplicas::new()
        .expect("replica pool")
        .check(&filename, &facts)
        .await
        .expect("replica check");

    assert!(check.page_exists);
    assert!(check.same_as_existing());
    assert!(
        check
            .duplicates
            .iter()
            .any(|file| file.name == existing.name)
    );
    assert_eq!(check.size, existing.size);
    assert_eq!(check.sha1, existing.sha1);
    assert_eq!(check.max_upload_size, None);
}

#[tokio::test]
#[ignore = "requires Toolforge replica credentials and network access"]
async fn finds_no_rows_for_an_unused_file_name() {
    let filename =
        FileName::new("Mediawiki_upload_coverage_test_unused_file_name.jpg").expect("file name");
    let facts = bytes_facts(b"mediawiki_upload replica coverage test 2026-12-30");

    let check = CommonsReplicas::new()
        .expect("replica pool")
        .check(&filename, &facts)
        .await
        .expect("replica check");

    assert!(!check.page_exists);
    assert!(check.existing_file.is_none());
    assert!(check.duplicates.is_empty());
    assert!(check.deleted_duplicates.is_empty());
    assert!(!check.was_deleted);
    assert!(check.is_free());
}
