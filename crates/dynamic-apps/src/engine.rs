//! The parts of the Engine's management API that Dynamic Apps calls.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const RETRY_AFTER: Duration = Duration::from_millis(200);
const NODES_PAGE: u32 = 100;
/// How often and how long a create asks whether the namespace serves yet. The
/// Engine itself waits 30 s before it answers with one that does not.
const NAMESPACE_POLL: Duration = Duration::from_millis(500);
const NAMESPACE_POLLS: u32 = 20;

/// Proposed pool settings sent on each deploy. Engine support is pending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolConfig {
	/// The Gantry supervisor pool that spawns and manages VMs for this app pool.
	#[serde(default)]
	pub supervisor: String,
	pub drain_on_version_upgrade: bool,
	/// The hostnames whose HTTP requests go to the pool's nodes. Left out,
	/// the pool keeps what it has.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub hostnames: Option<Vec<String>>,
	/// The active release's deployment spec for Gantry to fetch and boot.
	/// Absent until the app has a built, active release.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub deployment: Option<DeploymentConfig>,
}

/// How Gantry fetches the app's `.aospkg` package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BuildSource {
	/// v1: hosted `.aospkg` URL (signed S3 URL from `TempReleaseStore`) + hex SHA-256.
	Url { url: String, sha256: String },
}

/// Requested CPU, memory and V8 heap limits for a new app VM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentLimits {
	pub memory_mb: u32,
	pub v8_heap_mb: u32,
	pub cpu_millicores: u32,
}

/// What Gantry runs for an app's active release on its Engine pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentConfig {
	pub source: BuildSource,
	/// Entry point path inside the mounted `.aospkg` (e.g.
	/// `/opt/agentos/pkgs/dynamic-app/<release>/dist/main.mjs`).
	pub entry: String,
	/// Monotonic generation bumped on every deploy, rollback, or config change.
	/// Exposed as `RIVET_NODE_VERSION` so `drain_on_version_upgrade` rolls VMs cleanly.
	pub version: u64,
	/// Plain environment variables passed to the app's VM.
	pub env: BTreeMap<String, String>,
	pub limits: DeploymentLimits,
}

/// What became of a request to create a namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespaceCreate {
	/// It serves, and is forked from what was asked.
	Ready,
	/// The name belongs to another namespace, now or in the past. The Engine
	/// never gives a name out twice.
	Taken,
}

#[derive(Debug, Clone, Deserialize)]
struct NamespaceInfo {
	status: String,
	#[serde(default)]
	forked_from: Option<ForkedFrom>,
}

#[derive(Debug, Clone, Deserialize)]
struct ForkedFrom {
	namespace: String,
}

/// One node of a pool. `key` is the node's envoy key.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PoolNode {
	pub key: String,
	pub connected: bool,
	pub stopping: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TokenRequest {
	pub namespace: String,
	/// Seconds the token is valid for.
	pub duration: u64,
	pub grants: Vec<Grant>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Grant {
	pub resource: String,
	pub target: GrantTarget,
	pub operations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantTarget {
	Any,
	Id(String),
}

impl Grant {
	pub fn new(resource: &str, target: GrantTarget, operations: &[&str]) -> Self {
		Self {
			resource: resource.to_owned(),
			target,
			operations: operations
				.iter()
				.map(|operation| (*operation).to_owned())
				.collect(),
		}
	}
}

/// An answer from the Engine that is not a success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineError {
	pub status: u16,
	pub group: String,
	pub code: String,
	pub message: String,
}

impl EngineError {
	pub fn is(&self, group: &str, code: &str) -> bool {
		self.group == group && self.code == code
	}
}

impl fmt::Display for EngineError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"the Engine answered {} ({}.{}): {}",
			self.status, self.group, self.code, self.message
		)
	}
}

impl std::error::Error for EngineError {}

/// True when `error` is the Engine answering with this group and code.
pub fn is_engine_error(error: &anyhow::Error, group: &str, code: &str) -> bool {
	error
		.downcast_ref::<EngineError>()
		.is_some_and(|error| error.is(group, code))
}

/// The Engine calls Dynamic Apps makes. `EngineClient` in the service.
#[async_trait]
pub trait Engine: Send + Sync + 'static {
	/// Creates the namespace, as a fork of another one when asked, and
	/// returns once it serves. One that already serves and has the same
	/// parent is left as it is, so a create that was cut short can be
	/// called again.
	async fn create_namespace(
		&self,
		namespace: &str,
		fork_from: Option<&str>,
	) -> Result<NamespaceCreate>;
	async fn put_pool(&self, namespace: &str, name: &str, pool: &PoolConfig) -> Result<()>;
	async fn list_pool_nodes(&self, namespace: &str, pool: &str) -> Result<Vec<PoolNode>>;
	/// Mints a token and returns it.
	async fn create_token(&self, request: &TokenRequest) -> Result<String>;
	/// Returns the ID of the actor with this name and key, creating it if needed.
	async fn get_or_create_actor(
		&self,
		namespace: &str,
		pool: &str,
		name: &str,
		key: &[String],
	) -> Result<String>;
	/// Archives the namespace. The Engine refuses while the namespace has a
	/// live fork, which it checks first, or a connected node.
	async fn delete_namespace(&self, namespace: &str) -> Result<()>;
}

pub struct EngineClient {
	http: reqwest::Client,
	endpoint: String,
	token: String,
}

impl EngineClient {
	pub fn new(endpoint: impl Into<String>, token: impl Into<String>) -> Self {
		Self {
			http: reqwest::Client::new(),
			endpoint: endpoint.into().trim_end_matches('/').to_owned(),
			token: token.into(),
		}
	}

	/// Sends one request. A transport failure or a 5xx answer is retried once.
	async fn send<T: DeserializeOwned>(
		&self,
		method: Method,
		path: &str,
		body: Option<&Value>,
	) -> Result<T> {
		match self.send_once(method.clone(), path, body).await {
			Err(error) if retryable(&error) => {
				tokio::time::sleep(RETRY_AFTER).await;
				self.send_once(method, path, body).await
			}
			result => result,
		}
	}

	async fn send_once<T: DeserializeOwned>(
		&self,
		method: Method,
		path: &str,
		body: Option<&Value>,
	) -> Result<T> {
		let mut request = self
			.http
			.request(method.clone(), format!("{}{path}", self.endpoint))
			.bearer_auth(&self.token);
		if let Some(body) = body {
			request = request.json(body);
		}
		// The path may carry a secret in its query, so errors name only its route.
		let route = path.split('?').next().unwrap_or(path);
		let response = request
			.send()
			.await
			.map_err(reqwest::Error::without_url)
			.with_context(|| format!("send {method} {route} to the Engine"))?;
		let status = response.status();
		let text = response
			.text()
			.await
			.map_err(reqwest::Error::without_url)
			.with_context(|| format!("read the Engine's answer to {method} {route}"))?;
		if !status.is_success() {
			let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
			let field = |name: &str| body[name].as_str().unwrap_or_default().to_owned();
			return Err(EngineError {
				status: status.as_u16(),
				group: field("group"),
				code: field("code"),
				message: body["message"].as_str().map_or(text, str::to_owned),
			})
			.with_context(|| format!("{method} {route}"));
		}
		serde_json::from_str(&text)
			.with_context(|| format!("decode the Engine's answer to {method} {route}"))
	}
}

impl EngineClient {
	async fn namespace(&self, namespace: &str) -> Result<NamespaceInfo> {
		#[derive(Deserialize)]
		struct Response {
			namespaces: Vec<NamespaceInfo>,
		}
		let path = format!("/namespaces?name={}", urlencoding::encode(namespace));
		let response: Response = self.send(Method::GET, &path, None).await?;
		response
			.namespaces
			.into_iter()
			.next()
			.with_context(|| format!("the Engine does not list namespace {namespace}"))
	}
}

fn retryable(error: &anyhow::Error) -> bool {
	match error.downcast_ref::<EngineError>() {
		Some(error) => error.status >= 500,
		None => error.downcast_ref::<reqwest::Error>().is_some(),
	}
}

fn query(namespace: &str) -> String {
	format!("namespace={}", urlencoding::encode(namespace))
}

#[async_trait]
impl Engine for EngineClient {
	async fn create_namespace(
		&self,
		namespace: &str,
		fork_from: Option<&str>,
	) -> Result<NamespaceCreate> {
		#[derive(Deserialize)]
		struct Response {
			namespace: NamespaceInfo,
		}
		let mut body = json!({ "name": namespace });
		if let Some(parent) = fork_from {
			body["fork_from"] = json!(parent);
		}
		let created = self
			.send::<Response>(Method::POST, "/namespaces", Some(&body))
			.await;
		let (mut info, new) = match created {
			Ok(response) => (response.namespace, true),
			Err(error) if is_engine_error(&error, "namespace", "name_not_unique") => {
				(self.namespace(namespace).await?, false)
			}
			// A fork that failed keeps its name for good.
			Err(error) if is_engine_error(&error, "namespace", "failed") => {
				return Ok(NamespaceCreate::Taken)
			}
			Err(error) => return Err(error),
		};
		for _ in 0..NAMESPACE_POLLS {
			match info.status.as_str() {
				"live" => {
					let parent = info
						.forked_from
						.as_ref()
						.map(|from| from.namespace.as_str());
					return Ok(if parent == fork_from {
						NamespaceCreate::Ready
					} else {
						NamespaceCreate::Taken
					});
				}
				"creating" | "forking" => {}
				status if new => bail!("namespace {namespace} is {status} right after its create"),
				_ => return Ok(NamespaceCreate::Taken),
			}
			tokio::time::sleep(NAMESPACE_POLL).await;
			info = self.namespace(namespace).await?;
		}
		bail!("namespace {namespace} is still {}", info.status)
	}

	async fn put_pool(&self, namespace: &str, name: &str, pool: &PoolConfig) -> Result<()> {
		self.send::<Value>(
			Method::PUT,
			&format!("/pools/{}?{}", urlencoding::encode(name), query(namespace)),
			Some(&serde_json::to_value(pool)?),
		)
		.await
		.map(|_| ())
	}

	async fn list_pool_nodes(&self, namespace: &str, pool: &str) -> Result<Vec<PoolNode>> {
		#[derive(Deserialize)]
		struct Response {
			nodes: Vec<PoolNode>,
			pagination: Pagination,
		}
		#[derive(Deserialize)]
		struct Pagination {
			cursor: Option<String>,
		}
		let mut nodes = Vec::new();
		let mut cursor: Option<String> = None;
		loop {
			let mut path = format!(
				"/pools/{}/nodes?{}&limit={NODES_PAGE}",
				urlencoding::encode(pool),
				query(namespace)
			);
			if let Some(cursor) = &cursor {
				path.push_str(&format!("&cursor={}", urlencoding::encode(cursor)));
			}
			let page: Response = self.send(Method::GET, &path, None).await?;
			nodes.extend(page.nodes);
			cursor = page.pagination.cursor;
			if cursor.is_none() {
				return Ok(nodes);
			}
		}
	}

	async fn create_token(&self, request: &TokenRequest) -> Result<String> {
		#[derive(Deserialize)]
		struct Response {
			token: String,
		}
		let response: Response = self
			.send(
				Method::POST,
				"/auth/tokens",
				Some(&serde_json::to_value(request)?),
			)
			.await?;
		Ok(response.token)
	}

	async fn get_or_create_actor(
		&self,
		namespace: &str,
		pool: &str,
		name: &str,
		key: &[String],
	) -> Result<String> {
		let response: Value = self
			.send(
				Method::PUT,
				&format!("/actors?{}", query(namespace)),
				Some(&json!({ "name": name, "key": actor_key(key), "pool": pool })),
			)
			.await?;
		response["actor"]["actor_id"]
			.as_str()
			.map(str::to_owned)
			.context("the Engine's actor has no actor_id")
	}

	async fn delete_namespace(&self, namespace: &str) -> Result<()> {
		let archived = self
			.send::<Value>(
				Method::POST,
				&format!("/namespaces/{}/archive", urlencoding::encode(namespace)),
				None,
			)
			.await;
		match archived {
			Err(error) if is_engine_error(&error, "namespace", "not_found") => Ok(()),
			result => result.map(|_| ()),
		}
	}
}

/// An actor key in the slash form the Engine's API takes: parts joined by `/`,
/// with `\` and `/` inside a part escaped, an empty part written `\0`, and the
/// empty key written `/`.
fn actor_key(parts: &[String]) -> String {
	if parts.is_empty() {
		return "/".to_owned();
	}
	parts
		.iter()
		.map(|part| match part.as_str() {
			"" => "\\0".to_owned(),
			part => part.replace('\\', "\\\\").replace('/', "\\/"),
		})
		.collect::<Vec<_>>()
		.join("/")
}

#[cfg(test)]
#[path = "../tests/unit/engine.rs"]
pub(crate) mod tests;
