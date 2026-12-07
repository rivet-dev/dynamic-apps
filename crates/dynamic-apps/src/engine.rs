//! The parts of the Engine's management API that Dynamic Apps calls.

use std::fmt;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::names::POOL;

const RETRY_AFTER: Duration = Duration::from_millis(200);
const NODES_PAGE: u32 = 100;

/// The pool settings Dynamic Apps owns. Sent whole on every put.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PoolConfig {
	pub slots_per_node: u32,
	pub headroom_slots: u32,
	pub drain_on_version_upgrade: bool,
	pub desired_nodes: DesiredNodesConfig,
}

/// Where the Engine sends the node count it wants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredNodesConfig {
	pub url: String,
	pub timeout_ms: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Pool {
	pub slots_per_node: Option<u32>,
	#[serde(default)]
	pub headroom_slots: u32,
	pub desired_nodes: Option<DesiredNodesConfig>,
	/// What the pool counts now. Absent while the Engine cannot count.
	#[serde(skip)]
	pub stats: Option<PoolStats>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct PoolStats {
	pub nodes: u32,
	pub actors: u32,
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
	/// Creates the namespace. One that already exists is left as it is.
	async fn create_namespace(&self, namespace: &str) -> Result<()>;
	async fn put_pool(&self, namespace: &str, pool: &PoolConfig) -> Result<()>;
	async fn get_pool(&self, namespace: &str) -> Result<Pool>;
	async fn list_pool_nodes(&self, namespace: &str) -> Result<Vec<PoolNode>>;
	/// Mints a token and returns it.
	async fn create_token(&self, request: &TokenRequest) -> Result<String>;
	/// Returns the ID of the actor with this name and key, creating it if needed.
	async fn get_or_create_actor(
		&self,
		namespace: &str,
		name: &str,
		key: &[String],
	) -> Result<String>;
	/// Archives the namespace. The Engine refuses while a node of it is connected.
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
	async fn create_namespace(&self, namespace: &str) -> Result<()> {
		let created = self
			.send::<Value>(
				Method::POST,
				"/namespaces",
				Some(&json!({ "name": namespace })),
			)
			.await;
		match created {
			Err(error) if is_engine_error(&error, "namespace", "name_not_unique") => Ok(()),
			result => result.map(|_| ()),
		}
	}

	async fn put_pool(&self, namespace: &str, pool: &PoolConfig) -> Result<()> {
		self.send::<Value>(
			Method::PUT,
			&format!("/pools/{POOL}?{}", query(namespace)),
			Some(&serde_json::to_value(pool)?),
		)
		.await
		.map(|_| ())
	}

	async fn get_pool(&self, namespace: &str) -> Result<Pool> {
		#[derive(Deserialize)]
		struct Response {
			pool: Pool,
			// The counts come beside the pool's settings, not inside them.
			stats: Option<PoolStats>,
		}
		let response: Response = self
			.send(
				Method::GET,
				&format!("/pools/{POOL}?{}", query(namespace)),
				None,
			)
			.await?;
		Ok(Pool {
			stats: response.stats,
			..response.pool
		})
	}

	async fn list_pool_nodes(&self, namespace: &str) -> Result<Vec<PoolNode>> {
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
				"/pools/{POOL}/nodes?{}&limit={NODES_PAGE}",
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
		name: &str,
		key: &[String],
	) -> Result<String> {
		let response: Value = self
			.send(
				Method::PUT,
				&format!("/actors?{}", query(namespace)),
				Some(&json!({ "name": name, "key": actor_key(key), "pool": POOL })),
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
mod tests;
