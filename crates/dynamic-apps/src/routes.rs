//! The HTTP routes of Dynamic Apps: requests to an app, and the Engine's
//! request for a node when an actor of an app finds none or, experimentally,
//! when a node of the app reaches the actor hint.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use rivetkit_client::{Client, ClientConfig, GetOptions};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::app::Resolved;
use crate::engine::{Engine, Grant, GrantTarget, TokenRequest};
use crate::error::remote_code;
use crate::names::{namespace, validate_app_id, APP_ACTOR, LOGS_ACTOR};
use crate::nodes::{exempt_endpoint, network_permission, ScaleUp, APP_PORT};
use crate::release::PACKAGE_NAME;
use crate::temp_store::ReleaseUrl;
use crate::{StatelessHttp, StatelessRequest};

/// The largest request body `fetch` takes.
pub(crate) const MAX_BODY_BYTES: usize = 512 * 1024;
/// How long what an app resolved to is reused for the same caller.
const RESOLVE_CACHE_MS: i64 = 5_000;
/// The longest token the Engine mints, and how long one is used: a VM's
/// token is part of what names the VM, so a new token is a new VM.
const CLIENT_TOKEN_SECONDS: u64 = 86_400;
const CLIENT_TOKEN_KEEP_MS: i64 = 23 * 3_600_000;

/// Why a call to an app's actor did not answer.
#[derive(Debug)]
pub(crate) enum AppsError {
	/// There is no such app, or it has no active release.
	NotFound,
	/// The caller's token or key was not accepted.
	Refused,
	/// The app has no node and could not get one in time.
	NoNode(String),
	Failed(anyhow::Error),
}

/// Calls to `dynamicApps.app` actors. `ClientApps` in the service.
#[async_trait]
pub(crate) trait Apps: Send + Sync + 'static {
	/// Asks the app, as the caller that holds `token`, what runs its
	/// active release.
	async fn resolve(&self, app_id: &str, token: &str) -> Result<Resolved, AppsError>;
	/// Asks the app for a node. Answers once one has connected to the
	/// Engine, or at once for a load request.
	async fn scale_up(&self, app_id: &str, input: ScaleUp) -> Result<(), AppsError>;
}

pub(crate) struct ClientApps {
	/// Services' own client.
	pub(crate) client: Client,
	pub(crate) engine_endpoint: String,
	pub(crate) services_namespace: String,
	pub(crate) services_pool: String,
}

fn apps_error(error: anyhow::Error) -> AppsError {
	let text = format!("{error:#}");
	match remote_code(&error) {
		Some((group, code, message)) => match (group.as_str(), code.as_str()) {
			// An app that is being deleted is gone for a request to it, and
			// so is one whose actor `delete` is destroying.
			("user", "app_not_found" | "app_deleting" | "no_active_release")
			| ("actor", "not_found" | "destroying") => AppsError::NotFound,
			("user", "forbidden") | ("auth", _) => AppsError::Refused,
			("user", "node_unavailable") => AppsError::NoNode(message),
			(_, "forbidden" | "unauthorized") => AppsError::Refused,
			_ => AppsError::Failed(error),
		},
		None if text.contains("action failed: 401") || text.contains("action failed: 403") => {
			AppsError::Refused
		}
		None => AppsError::Failed(error),
	}
}

#[async_trait]
impl Apps for ClientApps {
	async fn resolve(&self, app_id: &str, token: &str) -> Result<Resolved, AppsError> {
		// The Engine decides whether this token may call the app.
		let client = Client::new(
			ClientConfig::new(self.engine_endpoint.clone())
				.token(token)
				.namespace(self.services_namespace.clone())
				.pool_name(self.services_pool.clone())
				.header(header::AUTHORIZATION.as_str(), format!("Bearer {token}"))
				.disable_metadata_lookup(true),
		);
		let resolved = async {
			client
				.get(APP_ACTOR, vec![app_id.to_owned()], GetOptions::default())?
				.action("resolve", vec![json!({})])
				.await
		}
		.await
		.map_err(apps_error)?;
		serde_json::from_value(resolved)
			.context("decode what the app resolved to")
			.map_err(AppsError::Failed)
	}

	async fn scale_up(&self, app_id: &str, input: ScaleUp) -> Result<(), AppsError> {
		async {
			self.client
				.get(APP_ACTOR, vec![app_id.to_owned()], GetOptions::default())?
				.action("scaleUp", vec![serde_json::to_value(input)?])
				.await
		}
		.await
		.map(|_| ())
		.map_err(apps_error)
	}
}

type TokenHash = [u8; 32];

pub(crate) struct Routes {
	pub(crate) apps: Arc<dyn Apps>,
	pub(crate) engine: Arc<dyn Engine>,
	pub(crate) stateless: Arc<dyn StatelessHttp>,
	pub(crate) engine_endpoint: String,
	pub(crate) release_url: ReleaseUrl,
	pub(crate) now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
	/// What each app resolved to for each caller, and when.
	pub(crate) resolved: Mutex<HashMap<(String, TokenHash), (i64, Resolved)>>,
	/// The token the VMs of each app's release run with, and when it was
	/// minted. Held while one is minted, so a release gets one token.
	pub(crate) tokens: tokio::sync::Mutex<HashMap<(String, String), (i64, String)>>,
}

impl Routes {
	async fn resolve(&self, app_id: &str, token: &str) -> Result<Resolved, AppsError> {
		let key = (app_id.to_owned(), Sha256::digest(token).into());
		let now = (self.now_ms)();
		if let Some((at, resolved)) = self.resolved.lock().expect("resolve cache lock").get(&key) {
			if now - at < RESOLVE_CACHE_MS {
				tracing::debug!(step = "fetch.resolved", app_id, cached = true, "cold path");
				return Ok(resolved.clone());
			}
		}
		let resolved = self.apps.resolve(app_id, token).await?;
		tracing::debug!(
			step = "fetch.resolved",
			app_id,
			cached = false,
			elapsed_ms = (self.now_ms)() - now,
			"cold path"
		);
		let mut cache = self.resolved.lock().expect("resolve cache lock");
		cache.retain(|_, (at, _)| now - *at < RESOLVE_CACHE_MS);
		cache.insert(key, (now, resolved.clone()));
		Ok(resolved)
	}

	/// The token the app's code in a stateless VM reaches its actors with.
	async fn client_token(&self, app_id: &str, release: &str) -> Result<String> {
		let key = (app_id.to_owned(), release.to_owned());
		let now = (self.now_ms)();
		let mut tokens = self.tokens.lock().await;
		if let Some((at, token)) = tokens.get(&key) {
			if now - at < CLIENT_TOKEN_KEEP_MS {
				return Ok(token.clone());
			}
		}
		let token = self
			.engine
			.create_token(&TokenRequest {
				namespace: namespace(app_id),
				duration: CLIENT_TOKEN_SECONDS,
				// What a RivetKit client needs to find, create and call the
				// app's own actors, and nothing that manages the namespace.
				grants: vec![
					Grant::new("actor", GrantTarget::Any, &["create", "list", "read"]),
					Grant::new("actor_gateway", GrantTarget::Any, &["create", "read"]),
				],
			})
			.await
			.context("mint the app's client token")?;
		tokens.retain(|_, (at, _)| now - *at < CLIENT_TOKEN_KEEP_MS);
		tokens.insert(key, (now, token.clone()));
		Ok(token)
	}

	/// The stateless VM that serves this release of the app.
	async fn spec(&self, app_id: &str, resolved: &Resolved) -> Result<Value> {
		let token = self.client_token(app_id, &resolved.release).await?;
		let mut env = resolved.env.clone();
		for (name, value) in [
			("RIVET_ENDPOINT", self.engine_endpoint.as_str()),
			("RIVET_NAMESPACE", &namespace(app_id)),
			("RIVET_TOKEN", &token),
			// The VM serves HTTP. It is not a node, so it runs no actors.
			("RIVET_RUN_ENVOY", "0"),
			("RIVETKIT_RUNTIME", "wasm"),
			("PORT", &APP_PORT.to_string()),
		] {
			env.insert(name.to_owned(), value.to_owned());
		}
		let digest = &resolved.digest;
		Ok(json!({
			"config": {
				"limits": { "jsRuntime": {
					"v8HeapLimitMb": resolved.vm.memory_mb,
					"cpuTimeLimitMs": 0,
				} },
				"permissions": { "network": network_permission(resolved.vm.network) },
				"networkExemptEndpoint": exempt_endpoint(&self.engine_endpoint)?,
				"software": [{
					"url": (self.release_url)(digest)?,
					"digest": digest,
				}],
				"logSink": {
					"actor": { "name": LOGS_ACTOR, "key": [app_id] },
					"action": "append",
					"labels": { "app": app_id, "source": "http", "release": resolved.release },
				},
			},
			"command": "node",
			"args": [format!(
				"/opt/agentos/pkgs/{PACKAGE_NAME}/{}/{}",
				resolved.release, resolved.entry
			)],
			"env": env,
			"port": APP_PORT,
		}))
	}
}

pub(crate) fn router(routes: Arc<Routes>) -> Router {
	Router::new()
		.route("/apps/{app_id}/fetch", any(fetch))
		.route("/apps/{app_id}/fetch/", any(fetch))
		.route("/apps/{app_id}/fetch/{*path}", any(fetch))
		.route("/apps/{app_id}/scale-up", post(scale_up))
		.with_state(routes)
}

fn refuse(status: StatusCode, code: &str, message: &str) -> Response {
	(status, Json(json!({ "code": code, "message": message }))).into_response()
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
	let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
	let token = value
		.strip_prefix("Bearer ")
		.or_else(|| value.strip_prefix("bearer "))?;
	(!token.is_empty()).then_some(token)
}

/// Headers that belong to one connection, not to the request or response.
fn hop_by_hop(name: &HeaderName) -> bool {
	[
		header::CONNECTION,
		header::TRANSFER_ENCODING,
		header::UPGRADE,
		header::TE,
		header::TRAILER,
		header::PROXY_AUTHENTICATE,
		header::PROXY_AUTHORIZATION,
		HeaderName::from_static("keep-alive"),
	]
	.contains(name)
}

/// Sends one HTTP request to the app, on a stateless VM of this process.
async fn fetch(
	State(routes): State<Arc<Routes>>,
	Path(params): Path<Vec<String>>,
	request: Request,
) -> Response {
	let app_id = params.first().map(String::as_str).unwrap_or_default();
	let started = std::time::Instant::now();
	tracing::debug!(step = "fetch.route_in", app_id, method = %request.method(), "cold path");
	let Some(token) = bearer(request.headers()).map(str::to_owned) else {
		return refuse(
			StatusCode::UNAUTHORIZED,
			"unauthorized",
			"a bearer token is required",
		);
	};
	if validate_app_id(app_id).is_err() {
		return refuse(StatusCode::NOT_FOUND, "app_not_found", "no such app");
	}
	let resolved = match routes.resolve(app_id, &token).await {
		Ok(resolved) => resolved,
		Err(AppsError::Refused) => {
			return refuse(
				StatusCode::UNAUTHORIZED,
				"unauthorized",
				"the token may not call this app",
			)
		}
		Err(AppsError::NotFound) => {
			return refuse(
				StatusCode::NOT_FOUND,
				"no_active_release",
				"the app does not exist or has no active release",
			)
		}
		Err(AppsError::NoNode(reason)) => {
			tracing::warn!(reason, app_id, "the app was not resolved");
			return refuse(
				StatusCode::BAD_GATEWAY,
				"resolve_failed",
				"the app could not be reached",
			);
		}
		Err(AppsError::Failed(error)) => {
			tracing::warn!(?error, app_id, "the app was not resolved");
			return refuse(
				StatusCode::BAD_GATEWAY,
				"resolve_failed",
				"the app could not be reached",
			);
		}
	};

	// What follows `/fetch` is the path the app sees. The query is kept.
	let uri = request.uri();
	let prefix_len = uri
		.path()
		.find("/fetch")
		.map_or(0, |at| at + "/fetch".len());
	let mut path = uri.path()[prefix_len..].to_owned();
	if path.is_empty() {
		path.push('/');
	}
	if let Some(query) = uri.query() {
		path.push('?');
		path.push_str(query);
	}
	let method = request.method().as_str().to_owned();
	let headers = request
		.headers()
		.iter()
		// The caller's token is for Rivet. The app's code never sees it.
		.filter(|(name, _)| {
			!hop_by_hop(name)
				&& ![header::AUTHORIZATION, header::HOST, header::CONTENT_LENGTH].contains(name)
		})
		.filter_map(|(name, value)| {
			Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
		})
		.collect();
	let Ok(body) = axum::body::to_bytes(request.into_body(), MAX_BODY_BYTES).await else {
		return refuse(
			StatusCode::PAYLOAD_TOO_LARGE,
			"body_too_large",
			"the request body is over 512 KiB",
		);
	};

	let response = async {
		let spec = routes.spec(app_id, &resolved).await?;
		routes
			.stateless
			.fetch(
				&spec,
				StatelessRequest {
					method,
					path,
					headers,
					body: body.to_vec(),
				},
			)
			.await
	}
	.await;
	let response = match response {
		Ok(response) => response,
		Err(error) => {
			tracing::warn!(?error, app_id, "the app did not answer");
			return refuse(
				StatusCode::BAD_GATEWAY,
				"app_unavailable",
				"the app did not answer",
			);
		}
	};
	tracing::debug!(
		step = "fetch.route_out",
		app_id,
		status = response.status,
		elapsed_ms = started.elapsed().as_millis() as u64,
		"cold path"
	);
	// Only a debug build of the log names the first body chunk.
	let mut first_byte = tracing::enabled!(tracing::Level::DEBUG).then(|| app_id.to_owned());
	let mut out = Response::new(Body::from_stream(response.body.map(move |chunk| {
		if let Some(app_id) = first_byte.take() {
			tracing::debug!(
				step = "fetch.first_byte",
				app_id,
				elapsed_ms = started.elapsed().as_millis() as u64,
				"cold path"
			);
		}
		chunk.map(Bytes::from)
	})));
	*out.status_mut() = StatusCode::from_u16(response.status).unwrap_or(StatusCode::BAD_GATEWAY);
	for (name, value) in response.headers {
		let (Ok(name), Ok(value)) = (
			HeaderName::try_from(name.as_str()),
			HeaderValue::try_from(value.as_str()),
		) else {
			continue;
		};
		// The body is sent as it arrives, so its framing is this server's.
		if !hop_by_hop(&name) && name != header::CONTENT_LENGTH {
			out.headers_mut().append(name, value);
		}
	}
	out
}

#[derive(Deserialize)]
struct ScaleUpQuery {
	#[serde(default)]
	key: String,
}

/// What the route reads of the Engine's body. The rest names the actor,
/// which changes nothing: every actor of an app shares the app's nodes.
#[derive(Default, Deserialize)]
struct ScaleUpBody {
	/// Experimental. `load` when a node asks because it reached the pool's
	/// actor hint. A request for an actor that found no node has none.
	#[serde(default)]
	reason: Option<String>,
	/// The node that asks.
	#[serde(default)]
	node: Option<String>,
}

/// The Engine found no node for an actor of the app. The answer comes once
/// a node of the app has connected to the Engine, because the Engine looks
/// for a node again as soon as it has the answer, and the actor's callers
/// are told the pool has no node when it finds none then.
///
/// Experimental: a load request, from a node that reached the pool's actor
/// hint, is answered at once. The app boots one more node after the answer.
async fn scale_up(
	State(routes): State<Arc<Routes>>,
	Path(app_id): Path<String>,
	Query(query): Query<ScaleUpQuery>,
	body: Bytes,
) -> Response {
	if validate_app_id(&app_id).is_err() {
		return refuse(StatusCode::NOT_FOUND, "app_not_found", "no such app");
	}
	// The app's actor checks the key. A request with none never reaches it.
	if query.key.is_empty() {
		return refuse(StatusCode::FORBIDDEN, "forbidden", "the key is wrong");
	}
	let started = std::time::Instant::now();
	tracing::debug!(step = "scale_up.route_in", app_id, "cold path");
	// A body that does not parse is a request for an actor that found no node.
	let body: ScaleUpBody = serde_json::from_slice(&body).unwrap_or_default();
	// The app's actor logs a load request once it has checked the key.
	let load = (body.reason.as_deref() == Some("load")).then(|| body.node.unwrap_or_default());
	let input = ScaleUp {
		key: query.key,
		load,
	};
	let response = match routes.apps.scale_up(&app_id, input).await {
		Ok(()) => StatusCode::OK.into_response(),
		Err(AppsError::Refused) => refuse(StatusCode::FORBIDDEN, "forbidden", "the key is wrong"),
		Err(AppsError::NotFound) => refuse(StatusCode::NOT_FOUND, "app_not_found", "no such app"),
		Err(AppsError::NoNode(reason)) => {
			tracing::warn!(reason, app_id, "the app's node did not come up");
			refuse(StatusCode::SERVICE_UNAVAILABLE, "node_unavailable", &reason)
		}
		Err(AppsError::Failed(error)) => {
			tracing::warn!(?error, app_id, "the scale-up request was not taken");
			refuse(
				StatusCode::BAD_GATEWAY,
				"app_unavailable",
				"the app could not be reached",
			)
		}
	};
	tracing::debug!(
		step = "scale_up.route_out",
		app_id,
		status = response.status().as_u16(),
		elapsed_ms = started.elapsed().as_millis() as u64,
		"cold path"
	);
	response
}

#[cfg(test)]
#[path = "../tests/unit/routes.rs"]
mod tests;
