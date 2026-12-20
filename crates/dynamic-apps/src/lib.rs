#![forbid(unsafe_code)]

//! Dynamic Apps for Rivet Services: the actors that own apps and the route
//! the Engine asks for an app's node at. Services registers the actors and mounts the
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
use axum::Router;
use rivetkit::{ActorConfig, Registry};
use rivetkit_client::Client;

pub use app::{
	ActorToken, AppActor, AppConfig, AppState, AppView, ConfigInput, CreateInput, ForkFrom,
	Network, PreviewView, ReleaseView, StatusView, VmConfig, MAX_RELEASES,
};
pub use engine::{
	Engine, EngineClient, EngineError, Grant, GrantTarget, NamespaceCreate, PoolConfig, PoolNode,
	ScaleUpConfig, TokenRequest,
};
pub use logs::{LogBatch, LogEntry, LogRow, LogsActor};
pub use names::{namespace, validate_app_id, AppHttp, APP_ACTOR, LOGS_ACTOR, POOL, RELEASE_ACTOR};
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
/// `DynamicAppsConfig::experimental_preview_ttl_ms`: a preview nobody deletes
/// keeps the data it was forked from in storage, so it ends by itself.
pub const DEFAULT_EXPERIMENTAL_PREVIEW_TTL_MS: u64 = 7 * 24 * 3_600_000;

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
	/// Where apps answer HTTP. Without it they answer none.
	pub http: Option<AppHttp>,
	/// How long an app's node runs no actor and serves no HTTP request before
	/// its process exits and its VM goes. The app's next call boots it again.
	pub node_idle_exit_ms: u64,
	/// How old a node gets before another node replaces it. A node's token
	/// lasts 24 hours. Tests shorten it.
	pub node_replace_age_ms: u64,
	/// Experimental. The namespaces a preview may be forked from, beside the
	/// namespaces of apps. `engine_token` reaches every namespace of the
	/// cluster, and who may call Dynamic Apps may copy each one listed here.
	pub experimental_fork_namespaces: Vec<String>,
	/// Experimental. How long after its last deploy a preview deletes itself.
	pub experimental_preview_ttl_ms: u64,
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
	let _ = SHARED.set(Arc::new(Shared {
		config,
		engine,
		store,
	}));
	routes::router(Arc::new(routes::ClientApps(client)))
}
