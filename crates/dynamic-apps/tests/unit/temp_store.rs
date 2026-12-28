use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri};
use axum::Router;

use super::*;

const DIGEST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const KEY: &str = "1111111111111111111111111111111111111111111111111111111111111111.aospkg";

fn store(endpoint: &str) -> TempReleaseStore {
	TempReleaseStore::new(Some(&TempS3Config {
		endpoint: endpoint.to_owned(),
		region: "us-east-1".to_owned(),
		bucket: "releases".to_owned(),
		access_key_id: "test-key".to_owned(),
		secret_access_key: "test-secret".to_owned(),
	}))
}

type Seen = Arc<Mutex<Vec<(Method, Uri, Bytes)>>>;

/// An S3 server that records every request and answers `status`.
async fn serve(status: StatusCode) -> (String, Seen) {
	let seen = Seen::default();
	let app = Router::new()
		.fallback(
			move |State(seen): State<Seen>, method: Method, uri: Uri, body: Bytes| async move {
				seen.lock().unwrap().push((method, uri, body));
				(status, "<Error><Code>AccessDenied</Code></Error>")
			},
		)
		.with_state(seen.clone());
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}", listener.local_addr().unwrap());
	tokio::spawn(async move { axum::serve(listener, app).await });
	(endpoint, seen)
}

#[test]
fn a_download_url_is_signed_and_names_the_package_by_its_digest() {
	let url = store("http://s3.test:9000").url(DIGEST).unwrap();
	let url = reqwest::Url::parse(&url).unwrap();

	assert_eq!(url.origin().ascii_serialization(), "http://s3.test:9000");
	assert_eq!(url.path(), format!("/releases/{KEY}"));
	let query = |name: &str| {
		url.query_pairs()
			.find(|(key, _)| key == name)
			.map(|(_, value)| value.into_owned())
	};
	// Two days, inside the seven S3 allows.
	assert_eq!(query("X-Amz-Expires").as_deref(), Some("172800"));
	assert!(query("X-Amz-Credential").unwrap().starts_with("test-key/"));
	assert_eq!(query("X-Amz-Signature").unwrap().len(), 64);
	// The secret signs the URL and is not in it.
	assert!(!url.as_str().contains("test-secret"));
}

#[test]
fn a_digest_keeps_its_download_url() {
	let store = store("http://s3.test:9000");
	let first = store.url(DIGEST).unwrap();
	// A second later a newly signed URL would differ.
	std::thread::sleep(Duration::from_millis(1100));

	assert_eq!(store.url(DIGEST).unwrap(), first);
	let other = DIGEST.replace('1', "2");
	assert_ne!(store.url(&other).unwrap(), first);
}

#[test]
fn a_digest_in_another_form_is_refused() {
	let store = store("http://s3.test:9000");
	for digest in [
		"",
		"sha256:",
		"sha256:../other-bucket/key",
		&DIGEST.to_uppercase(),
		&DIGEST.replace("sha256:", ""),
		&format!("{DIGEST}0"),
	] {
		assert!(store.url(digest).is_err(), "{digest:?}");
	}
}

#[tokio::test]
async fn without_a_bucket_nothing_is_stored_or_signed() {
	for store in [TempReleaseStore::new(None), store("not a url")] {
		assert!(store.url(DIGEST).is_err());
		assert!(store.put(DIGEST, b"package").await.is_err());
	}
}

#[tokio::test]
async fn a_package_is_put_under_its_digest_with_a_signed_request() {
	let (endpoint, seen) = serve(StatusCode::OK).await;

	store(&endpoint)
		.put(DIGEST, b"package bytes")
		.await
		.unwrap();

	let seen = seen.lock().unwrap();
	let [(method, uri, body)] = &seen[..] else {
		panic!("expected one request, got {}", seen.len());
	};
	assert_eq!(method, Method::PUT);
	assert_eq!(uri.path(), format!("/releases/{KEY}"));
	assert!(uri.query().unwrap().contains("X-Amz-Signature="));
	assert_eq!(&body[..], b"package bytes");
}

#[tokio::test]
async fn a_refused_upload_fails_without_showing_the_signed_url() {
	let (endpoint, _seen) = serve(StatusCode::FORBIDDEN).await;

	let error = store(&endpoint)
		.put(DIGEST, b"package bytes")
		.await
		.unwrap_err();

	let message = format!("{error:#}");
	assert!(message.contains("HTTP 403"), "{message}");
	assert!(message.contains("AccessDenied"), "{message}");
	assert!(!message.contains("X-Amz-"), "{message}");
}
