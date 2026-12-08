#![forbid(unsafe_code)]

//! Dynamic Apps for Rivet Services: the actors that own apps and the HTTP
//! routes in front of them. Services registers the actors and mounts the
//! router, the way it does for `rivet-durable-streams`.

mod app;
mod engine;
mod error;
mod logs;
mod names;
mod nodes;
mod release;
mod routes;
mod sql;
mod temp_store;
mod vms;

use std::sync::{Arc, OnceLock};

use anyhow::Result;
use async_trait::async_trait;
use axum::Router;
use futures_util::stream::BoxStream;
use rivetkit::{ActorConfig, Registry};
use rivetkit_client::Client;

pub use app::{
	ActorToken, AppActor, AppConfig, AppState, AppView, ConfigInput, Network, ReleaseView,
	Resolved, StatusView, VmConfig, MAX_RELEASES,
};
pub use engine::{
	Engine, EngineClient, EngineError, Grant, GrantTarget, PoolConfig, PoolNode, ScaleUpConfig,
	TokenRequest,
};
pub use logs::{LogBatch, LogEntry, LogRow, LogsActor};
pub use names::{namespace, validate_app_id, APP_ACTOR, LOGS_ACTOR, POOL, RELEASE_ACTOR};
pub use nodes::{Node, NodeState, ScaleUp};
pub use release::{FileContent, Release, ReleaseActor, SourceFiles};
pub use temp_store::TempS3Config;

/// The default of `DynamicAppsConfig::node_idle_exit_ms`. An actor sleeps
/// after its own idle timeout first, so a node lasts that long plus this
/// after its last call. A minute keeps the VM through gaps between calls of
/// up to a minute and a half with RivetKit's default actor sleep timeout, at
/// the cost of one idle VM per app for that minute.
pub const DEFAULT_NODE_IDLE_EXIT_MS: u64 = 60_000;

/// The default of `DynamicAppsConfig::node_replace_age_ms`: early enough that
/// a node is gone before it is 23 hours old, an hour before its token ends.
pub const DEFAULT_NODE_REPLACE_AGE_MS: u64 = 23 * 3_600_000 - 2 * 60_000;

/// Experimental. The default of
/// `DynamicAppsConfig::experimental_node_actor_hint`: half the awake actors
/// one node ran on the default heap, because a node keeps filling after it
/// has asked for another.
pub const DEFAULT_EXPERIMENTAL_NODE_ACTOR_HINT: u32 = 900;

/// Experimental. The default of `DynamicAppsConfig::experimental_max_nodes`.
pub const DEFAULT_EXPERIMENTAL_MAX_NODES: u32 = 4;

const MESSAGE_BYTES: u32 = 1024 * 1024;
const SOURCE_MESSAGE_BYTES: u32 = 8 * 1024 * 1024;

/// The names of the actors `register` adds.
pub const ACTOR_NAMES: &[&str] = &[APP_ACTOR, LOGS_ACTOR, RELEASE_ACTOR];

#[derive(Clone)]
pub struct DynamicAppsConfig {
	/// The Engine's API. `RIVET_ENDPOINT` in Services.
	pub engine_endpoint: String,
	/// A credential that may create namespaces and pools and mint tokens.
	pub engine_token: String,
	/// Where the Engine reaches Services.
	pub services_url: String,
	/// TEMP: the S3 bucket built releases are kept in until the Files API
	/// ships. Without one no release can be built.
	pub temp_release_store: Option<TempS3Config>,
	/// The namespace and pool the Dynamic Apps actors of Services run in.
	pub services_namespace: String,
	pub services_pool: String,
	/// How long an app's node runs no actor before its process exits and its
	/// VM goes. The app's next actor call boots it again.
	pub node_idle_exit_ms: u64,
	/// How old a node gets before another node replaces it. A node's token
	/// lasts 24 hours. Tests shorten it.
	pub node_replace_age_ms: u64,
	/// Experimental. The number of actors at which a node asks for another
	/// node of its app. It is a hint: nothing stops a node from taking more.
	/// 0 sets no hint, and every app stays on one node.
	pub experimental_node_actor_hint: u32,
	/// Experimental. The most nodes an app gets that way.
	pub experimental_max_nodes: u32,
	pub stateless: Arc<dyn StatelessHttp>,
}

/// One HTTP request for a stateless VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatelessRequest {
	pub method: String,
	/// The path and query, starting with `/`.
	pub path: String,
	pub headers: Vec<(String, String)>,
	pub body: Vec<u8>,
}

pub struct StatelessResponse {
	pub status: u16,
	pub headers: Vec<(String, String)>,
	/// The body in the order the app wrote it.
	pub body: BoxStream<'static, Result<Vec<u8>>>,
}

/// Runs HTTP requests on stateless VMs. Services implements it with its
/// stateless agentOS VMs, so this crate does not depend on Services.
#[async_trait]
pub trait StatelessHttp: Send + Sync + 'static {
	/// Sends `request` to the VM for `spec`, booting it when there is none.
	/// `spec` is `{ config, command, args, env, port }` with `config` in the
	/// `agentOS` actor's config shape.
	async fn fetch(
		&self,
		spec: &serde_json::Value,
		request: StatelessRequest,
	) -> Result<StatelessResponse>;
}

/// What the actors and routes of this process share. Set once, by
/// `dynamic_apps_router`.
pub(crate) struct Shared {
	pub(crate) config: DynamicAppsConfig,
	pub(crate) engine: Arc<dyn Engine>,
	pub(crate) store: Arc<temp_store::TempReleaseStore>,
}

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

pub(crate) fn shared() -> Result<Arc<Shared>> {
	SHARED.get().cloned().ok_or_else(|| {
		anyhow::anyhow!(
			"Dynamic Apps is not configured: build dynamic_apps_router before serving actors"
		)
	})
}

/// Sends one batch of a stateless VM's output to the logs of the app its
/// `app` label names. `batch` is an agentOS `LogBatch` as JSON.
pub async fn append_logs(client: &Client, batch: serde_json::Value) -> Result<()> {
	let Some(app_id) = batch["labels"]["app"].as_str() else {
		anyhow::bail!("the log batch has no app label");
	};
	client
		.get_or_create(LOGS_ACTOR, vec![app_id.to_owned()], Default::default())?
		.action("append", vec![batch])
		.await?;
	Ok(())
}

/// Adds the Dynamic Apps actors to a service registry.
pub fn register(registry: &mut Registry) {
	registry.register_actor_with::<AppActor>(
		APP_ACTOR,
		ActorConfig {
			has_state: true,
			// `deploy` carries the app's source.
			max_incoming_message_size: SOURCE_MESSAGE_BYTES,
			..ActorConfig::default()
		},
	);
	registry.register_actor_with::<ReleaseActor>(
		RELEASE_ACTOR,
		ActorConfig {
			has_state: true,
			// A source is at most 4 MiB, and bytes grow by a third in JSON.
			max_incoming_message_size: SOURCE_MESSAGE_BYTES,
			..ActorConfig::default()
		},
	);
	registry.register_actor_with::<LogsActor>(
		LOGS_ACTOR,
		ActorConfig {
			has_database: true,
			// One batch can carry a VM's whole burst of output.
			max_incoming_message_size: MESSAGE_BYTES,
			..ActorConfig::default()
		},
	);
}

/// Returns the Dynamic Apps routes, to be nested at `/dynamic-apps/v1`. The
/// first call also gives this process's Dynamic Apps actors their config.
pub fn dynamic_apps_router(client: Client, config: DynamicAppsConfig) -> Router {
	let engine: Arc<dyn Engine> = Arc::new(EngineClient::new(
		config.engine_endpoint.clone(),
		config.engine_token.clone(),
	));
	let store = Arc::new(temp_store::TempReleaseStore::new(
		config.temp_release_store.as_ref(),
	));
	let routes = Arc::new(routes::Routes {
		apps: Arc::new(routes::ClientApps {
			client,
			engine_endpoint: config.engine_endpoint.clone(),
			services_namespace: config.services_namespace.clone(),
			services_pool: config.services_pool.clone(),
		}),
		engine: engine.clone(),
		stateless: config.stateless.clone(),
		engine_endpoint: config.engine_endpoint.clone(),
		release_url: store.url_fn(),
		now_ms: Arc::new(app::now_ms),
		resolved: Default::default(),
		tokens: Default::default(),
	});
	let _ = SHARED.set(Arc::new(Shared {
		config,
		engine,
		store,
	}));
	routes::router(routes)
}
