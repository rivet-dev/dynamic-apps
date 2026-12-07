//! TEMP: built releases are kept in an S3 bucket until the Files API ships.
//! One object per package, named by the package's digest. A VM downloads its
//! release with a signed URL, so the bucket stays private.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use rusty_s3::actions::{GetObject, PutObject};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};

use crate::release::Artifacts;

/// How long one digest keeps the same download URL. A stateless VM is found
/// by its config, URL included, so a new URL for every request would boot a
/// new VM for every request.
const URL_KEEP: Duration = Duration::from_secs(23 * 60 * 60);
/// How long a download URL works. A VM gets a URL that is up to `URL_KEEP`
/// old and is replaced within 23 h, and it may download its release again at
/// any time until then. S3 allows at most 7 days.
const URL_EXPIRES: Duration = Duration::from_secs(48 * 60 * 60);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// TEMP: the S3 bucket built releases are kept in.
#[derive(Clone)]
pub struct TempS3Config {
	/// The S3 API, such as `https://s3.us-east-1.amazonaws.com`. Objects are
	/// addressed by path: `<endpoint>/<bucket>/<key>`.
	pub endpoint: String,
	pub region: String,
	pub bucket: String,
	pub access_key_id: String,
	pub secret_access_key: String,
}

/// Gives the URL a VM downloads a built release from, by digest.
pub(crate) type ReleaseUrl = Arc<dyn Fn(&str) -> Result<String> + Send + Sync>;

struct S3 {
	bucket: Bucket,
	credentials: Credentials,
}

impl S3 {
	fn open(config: &TempS3Config) -> Result<Self> {
		let endpoint = reqwest::Url::parse(&config.endpoint).context("parse the endpoint")?;
		let bucket = Bucket::new(
			endpoint,
			UrlStyle::Path,
			config.bucket.clone(),
			config.region.clone(),
		)
		.map_err(|error| anyhow!("{error}"))?;
		Ok(Self {
			bucket,
			credentials: Credentials::new(
				config.access_key_id.clone(),
				config.secret_access_key.clone(),
			),
		})
	}
}

pub(crate) struct TempReleaseStore {
	/// The bucket, or why there is none.
	s3: Result<S3, String>,
	http: reqwest::Client,
	/// The download URL each digest was last given, and when it was signed.
	urls: Mutex<HashMap<String, (Instant, String)>>,
}

impl TempReleaseStore {
	pub(crate) fn new(config: Option<&TempS3Config>) -> Self {
		let s3 = match config {
			None => Err("no release store is configured".to_owned()),
			Some(config) => S3::open(config).map_err(|error| {
				let error = format!("the release store's settings are not usable: {error:#}");
				tracing::error!("{error}");
				error
			}),
		};
		Self {
			s3,
			http: reqwest::Client::new(),
			urls: Mutex::default(),
		}
	}

	fn s3(&self) -> Result<&S3> {
		self.s3.as_ref().map_err(|error| anyhow!("{error}"))
	}

	/// A signed URL for the package with this digest. The same digest gets
	/// the same URL for `URL_KEEP`.
	pub(crate) fn url(&self, digest: &str) -> Result<String> {
		let s3 = self.s3()?;
		let key = object_key(digest)?;
		let now = Instant::now();
		let mut urls = self.urls.lock().expect("release url lock");
		if let Some((signed_at, url)) = urls.get(digest) {
			if now.duration_since(*signed_at) < URL_KEEP {
				return Ok(url.clone());
			}
		}
		let url = GetObject::new(&s3.bucket, Some(&s3.credentials), &key)
			.sign(URL_EXPIRES)
			.to_string();
		urls.retain(|_, (signed_at, _)| now.duration_since(*signed_at) < URL_KEEP);
		urls.insert(digest.to_owned(), (now, url.clone()));
		Ok(url)
	}

	pub(crate) fn url_fn(self: &Arc<Self>) -> ReleaseUrl {
		let store = self.clone();
		Arc::new(move |digest| store.url(digest))
	}
}

#[async_trait]
impl Artifacts for TempReleaseStore {
	/// Writes the package under its digest. The same package again writes
	/// the same bytes.
	async fn put(&self, digest: &str, bytes: &[u8]) -> Result<()> {
		let s3 = self.s3()?;
		let key = object_key(digest)?;
		let url = PutObject::new(&s3.bucket, Some(&s3.credentials), &key).sign(UPLOAD_TIMEOUT);
		// The URL carries a signature, so it stays out of every error.
		let response = self
			.http
			.put(url)
			.timeout(UPLOAD_TIMEOUT)
			.body(bytes.to_vec())
			.send()
			.await
			.map_err(reqwest::Error::without_url)
			.context("upload the release")?;
		let status = response.status();
		if !status.is_success() {
			let answer = response.text().await.unwrap_or_default();
			bail!(
				"the release store refused the upload with HTTP {}: {}",
				status.as_u16(),
				answer.chars().take(300).collect::<String>()
			);
		}
		Ok(())
	}
}

/// `sha256:<64 hex>` becomes `<64 hex>.aospkg`.
fn object_key(digest: &str) -> Result<String> {
	match digest.strip_prefix("sha256:") {
		Some(hex)
			if hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
		{
			Ok(format!("{hex}.aospkg"))
		}
		_ => bail!("a release's digest is sha256:<64 lowercase hex>"),
	}
}

#[cfg(test)]
#[path = "../tests/unit/temp_store.rs"]
mod tests;
