//! `dynamicApps.app [appId]`: one app's config, releases, pool deployment spec,
//! and tokens. It creates the app's namespace and pool, decides which release
//! serves, and publishes the active deployment spec to the Engine pool for
//! Gantry (`envoy-supervisor`) to execute.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use rivetkit::{action, Action, Actor, ActorKeySegment, Ctx, Handles};
use rivetkit_client::{Client, GetOptions};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::engine::{
	is_engine_error, BuildSource, DeploymentConfig, DeploymentLimits, Engine, EngineError, Grant,
	GrantTarget, NamespaceCreate, PoolConfig, TokenRequest,
};
use crate::error::user_error;
use crate::names::{
	is_app_namespace, namespace, numbered_namespace, validate_app_id, AppHttp, LOGS_ACTOR,
	MAX_NAMESPACE_NUMBER, POOL, RELEASE_ACTOR,
};
use crate::release::{
	compute_release_id, source_bytes, validate_source, FileContent, Release, SourceFiles,
	PACKAGE_NAME,
};
use crate::temp_store::ReleaseUrl;

/// The releases an app keeps. One more drops the oldest that is not active.
pub const MAX_RELEASES: usize = 20;
const DEFAULT_TOKEN_SECONDS: u64 = 900;
const MAX_TOKEN_SECONDS: u64 = 86_400;
const MAX_ENV_BYTES: usize = 32 * 1024;
const MIN_MEMORY_MB: u32 = 64;
const MAX_MEMORY_MB: u32 = 2048;
/// Reserve memory for the launcher and sidecar outside the V8 heap.
const DEFAULT_CONTAINER_MEMORY_OVERHEAD_MB: u32 = 384;
const MIN_CONTAINER_MEMORY_MB: u32 = 512;
/// Default cgroup v2 CPU cap (1 vCPU) published in `deployment.limits`.
const DEFAULT_CPU_MILLICORES: u32 = 1000;
/// How long after a preview failed to delete itself it tries again.
const EXPIRE_RETRY_MS: i64 = 3_600_000;

/// Whether an app's code may open connections out of its VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
	Allow,
	Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VmConfig {
	/// The JavaScript heap of each of the app's VMs.
	pub memory_mb: u32,
	pub network: Network,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
	/// Plain values every process of the app gets. Not for secrets.
	pub env: BTreeMap<String, String>,
	pub vm: VmConfig,
}

impl Default for AppConfig {
	fn default() -> Self {
		Self {
			env: BTreeMap::new(),
			vm: VmConfig {
				memory_mb: 128,
				network: Network::Deny,
			},
		}
	}
}

/// Any part of a config. What is left out keeps its value. `env` is replaced
/// whole.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConfigInput {
	#[serde(default)]
	pub env: Option<BTreeMap<String, String>>,
	#[serde(default)]
	pub vm: Option<VmInput>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VmInput {
	#[serde(default)]
	pub memory_mb: Option<u32>,
	#[serde(default)]
	pub network: Option<Network>,
}

/// What `create` takes: a config, and for a preview what to fork.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateInput {
	#[serde(default)]
	pub env: Option<BTreeMap<String, String>>,
	#[serde(default)]
	pub vm: Option<VmInput>,
	/// Experimental. Makes the app a preview: its namespace starts as a copy
	/// of this one, with the same actors and their data.
	#[serde(default)]
	pub experimental_fork_from: Option<ForkFrom>,
}

/// Experimental. The namespace a preview is forked from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ForkFrom {
	/// Another app's namespace, or one that Services' config allows.
	pub namespace: String,
	/// The pool the namespace's actors use. A forked actor stays in the pool
	/// it was made in, so the preview's nodes must be of that pool.
	#[serde(default)]
	pub pool: Option<String>,
}

impl AppConfig {
	/// This config with `input` laid over it, checked.
	fn merged(&self, input: ConfigInput) -> Result<Self> {
		let mut config = self.clone();
		if let Some(env) = input.env {
			config.env = env;
		}
		let vm = input.vm.unwrap_or_default();
		config.vm.memory_mb = vm.memory_mb.unwrap_or(config.vm.memory_mb);
		config.vm.network = vm.network.unwrap_or(config.vm.network);
		config.validate()?;
		Ok(config)
	}

	fn validate(&self) -> Result<()> {
		let mut env_bytes = 0;
		for (key, value) in &self.env {
			// These names carry what Dynamic Apps and RivetKit tell the app.
			if key.starts_with("RIVET") || key == "NODE_ENV" {
				return Err(user_error(
					"reserved_env_key",
					format!("env key {key} is reserved"),
				));
			}
			let named = key
				.bytes()
				.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
				&& key
					.bytes()
					.next()
					.is_some_and(|byte| !byte.is_ascii_digit());
			if !named || value.contains('\0') {
				return Err(user_error(
					"invalid_env",
					format!("env key {key:?} must be letters, digits and '_', and its value must hold no NUL"),
				));
			}
			env_bytes += key.len() + value.len();
		}
		if env_bytes > MAX_ENV_BYTES {
			return Err(user_error(
				"env_too_large",
				format!("env is {env_bytes} bytes; the most is {MAX_ENV_BYTES}"),
			));
		}
		if !(MIN_MEMORY_MB..=MAX_MEMORY_MB).contains(&self.vm.memory_mb) {
			return Err(user_error(
				"invalid_config",
				format!("vm.memoryMb must be {MIN_MEMORY_MB} to {MAX_MEMORY_MB}"),
			));
		}
		Ok(())
	}
}

/// One release an app knows, and how its build stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseRecord {
	pub id: String,
	pub created_at_ms: i64,
	pub release: Release,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppState {
	/// When `create` finished. Unset until then.
	pub created_at_ms: Option<i64>,
	pub config: AppConfig,
	/// Oldest first.
	pub releases: Vec<ReleaseRecord>,
	pub active_release: Option<String>,
	/// Rises when the app's pool deployment version must advance: on `activate`,
	/// and when `env` or `vm` config changes.
	pub generation: u64,
	/// Set when `delete` starts. From then on every action but `delete` is refused.
	#[serde(default)]
	pub deleting: bool,
	/// The pool as Dynamic Apps last put it. Unset for an app made before
	/// it was kept, which gets its pool put again on convergence.
	#[serde(default)]
	pub pool: Option<PoolConfig>,
	/// The app's namespace. Unset means the first one of its ID, as in an app
	/// made before IDs could be used again.
	#[serde(default)]
	pub namespace: Option<String>,
	/// The name of the app's pool. Unset means `POOL`.
	#[serde(default)]
	pub pool_name: Option<String>,
	/// Experimental. The namespace a preview was forked from.
	#[serde(default)]
	pub forked_from: Option<String>,
	/// Experimental. When a preview deletes itself. Each deploy moves it.
	#[serde(default)]
	pub expires_at_ms: Option<i64>,
}

impl AppState {
	fn release(&self, id: &str) -> Option<&Release> {
		self.releases
			.iter()
			.find(|record| record.id == id)
			.map(|record| &record.release)
	}

	/// Experimental. Whether this is a preview past its end.
	fn expired(&self, now: i64) -> bool {
		self.expires_at_ms.is_some_and(|at| at <= now)
	}

	/// Makes `id` the release that serves. The generation rises even when
	/// it already was, so Gantry drains old VMs and boots fresh ones.
	fn activate(&mut self, id: &str) {
		self.active_release = Some(id.to_owned());
		self.generation += 1;
	}

	/// Drops the oldest releases over the limit and returns their ids. The
	/// active release and `keep` stay.
	fn trim_releases(&mut self, keep: &str) -> Vec<String> {
		let mut dropped = Vec::new();
		while self.releases.len() > MAX_RELEASES {
			let Some(index) = self.releases.iter().position(|record| {
				record.id != keep && self.active_release.as_deref() != Some(&record.id)
			}) else {
				break;
			};
			dropped.push(self.releases.remove(index).id);
		}
		dropped
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppView {
	pub id: String,
	pub config: AppConfig,
	pub active_release: Option<String>,
	pub generation: u64,
	pub created_at: i64,
	/// Where the app answers HTTP. `None` when Services has no domain for apps.
	pub url: Option<String>,
	/// The namespace and the pool of the app's actors.
	pub namespace: String,
	pub pool: String,
	/// Experimental. Set for a preview.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub experimental_preview: Option<PreviewView>,
}

/// Experimental. What a preview was forked from, and when it deletes itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewView {
	pub forked_from: String,
	pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseView {
	pub id: String,
	/// `building`, `built`, `active` or `failed`.
	pub status: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub size_bytes: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub error: Option<BuildError>,
	pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildError {
	pub code: String,
	pub message: String,
}

impl ReleaseView {
	fn new(record: &ReleaseRecord, active: Option<&str>) -> Self {
		let (status, size_bytes, error) = match &record.release {
			Release::Queued | Release::Building => ("building", None, None),
			Release::Built { size_bytes, .. } if active == Some(&record.id) => {
				("active", Some(*size_bytes), None)
			}
			Release::Built { size_bytes, .. } => ("built", Some(*size_bytes), None),
			Release::Failed { code, message } => (
				"failed",
				None,
				Some(BuildError {
					code: code.clone(),
					message: message.clone(),
				}),
			),
		};
		Self {
			id: record.id.clone(),
			status: status.to_owned(),
			size_bytes,
			error,
			created_at: record.created_at_ms,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeState {
	/// Registered on the pool, not connected yet.
	Booting,
	/// Connected to the Engine and serving the pool.
	Ready,
	/// Draining actors and HTTP requests before exiting.
	Draining,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeView {
	pub id: String,
	pub state: NodeState,
	pub release: String,
	pub age_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusView {
	/// `empty` has no release, `idle` no node, `starting` a node that is not
	/// ready yet, `running` a ready node.
	pub state: String,
	pub active_release: Option<String>,
	pub generation: u64,
	pub nodes: Vec<NodeView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActorToken {
	pub token: String,
	pub actor_id: String,
	/// The app's namespace, which a client needs beside the token.
	pub namespace: String,
	pub expires_at: i64,
}

/// Calls to `dynamicApps.release` actors. `ClientReleases` in the service.
#[async_trait]
pub(crate) trait Releases: Send + Sync + 'static {
	/// Starts the build of `files` as this release.
	async fn build(
		&self,
		app_id: &str,
		release_id: &str,
		files: &BTreeMap<String, Vec<u8>>,
	) -> Result<Release>;
	/// Marks this release built from a package another app's release built.
	async fn adopt(
		&self,
		app_id: &str,
		release_id: &str,
		digest: &str,
		size_bytes: u64,
		entry: &str,
	) -> Result<Release>;
	/// A release that was never deployed is an error.
	async fn get(&self, app_id: &str, release_id: &str) -> Result<Release>;
	async fn destroy(&self, app_id: &str, release_id: &str);
}

pub(crate) struct ClientReleases(pub(crate) Client);

impl ClientReleases {
	fn key(app_id: &str, release_id: &str) -> Vec<String> {
		vec![app_id.to_owned(), release_id.to_owned()]
	}
}

#[async_trait]
impl Releases for ClientReleases {
	async fn build(
		&self,
		app_id: &str,
		release_id: &str,
		files: &BTreeMap<String, Vec<u8>>,
	) -> Result<Release> {
		let files: SourceFiles = files
			.iter()
			.map(|(path, bytes)| (path.clone(), FileContent::from_bytes(bytes)))
			.collect();
		let release = self
			.0
			.get_or_create(
				RELEASE_ACTOR,
				Self::key(app_id, release_id),
				Default::default(),
			)?
			.action("build", vec![json!({ "files": files })])
			.await?;
		Ok(serde_json::from_value(release)?)
	}

	async fn adopt(
		&self,
		app_id: &str,
		release_id: &str,
		digest: &str,
		size_bytes: u64,
		entry: &str,
	) -> Result<Release> {
		let release = self
			.0
			.get_or_create(
				RELEASE_ACTOR,
				Self::key(app_id, release_id),
				Default::default(),
			)?
			.action(
				"adopt",
				vec![json!({ "digest": digest, "sizeBytes": size_bytes, "entry": entry })],
			)
			.await?;
		Ok(serde_json::from_value(release)?)
	}

	async fn get(&self, app_id: &str, release_id: &str) -> Result<Release> {
		let release = self
			.0
			.get(
				RELEASE_ACTOR,
				Self::key(app_id, release_id),
				GetOptions::default(),
			)?
			.action("get", vec![json!({})])
			.await?;
		Ok(serde_json::from_value(release)?)
	}

	async fn destroy(&self, app_id: &str, release_id: &str) {
		let destroyed = match self.0.get(
			RELEASE_ACTOR,
			Self::key(app_id, release_id),
			GetOptions::default(),
		) {
			Ok(release) => release.action("destroy", vec![json!({})]).await.map(|_| ()),
			Err(error) => Err(error),
		};
		if let Err(error) = destroyed {
			tracing::debug!(?error, app_id, release_id, "release was not destroyed");
		}
	}
}

/// Where an app's state is kept: the actor's state in the service.
pub(crate) trait Store: Send + Sync {
	fn get(&self) -> AppState;
	/// Changes the state in one step, so two changes never mix.
	fn change(&self, change: &mut dyn FnMut(&mut AppState));
}

/// What the app calls. The service's clients here; stubs in tests.
pub(crate) struct Deps {
	pub(crate) engine: Arc<dyn Engine>,
	pub(crate) releases: Arc<dyn Releases>,
	/// The Gantry supervisor pool assigned to this app's Engine pool.
	pub(crate) supervisor_pool: String,
	/// Where Gantry downloads a built release `.aospkg`.
	pub(crate) release_url: ReleaseUrl,
	/// Where apps answer HTTP.
	pub(crate) http: Option<AppHttp>,
	/// Experimental. The namespaces a preview may fork beside those of apps.
	pub(crate) fork_namespaces: Vec<String>,
	/// Experimental. How long a preview lasts after its last deploy.
	pub(crate) preview_ttl_ms: i64,
	pub(crate) now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
}

/// One app, as its actor's actions see it.
pub(crate) struct App<'a> {
	pub(crate) app_id: &'a str,
	pub(crate) deps: &'a Deps,
	pub(crate) store: &'a dyn Store,
	/// Held by every action that changes the config, releases, or Engine pool,
	/// so they run one at a time.
	pub(crate) change: &'a tokio::sync::Mutex<()>,
}

/// What `deploy` takes: the app's files, or a built release of another app.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deploy {
	#[serde(default)]
	pub source: Option<SourceFiles>,
	#[serde(default)]
	pub from: Option<DeployFrom>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeployFrom {
	pub app: String,
	pub release: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActorTokenInput {
	pub actor: ActorRef,
	#[serde(default)]
	pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActorRef {
	pub name: String,
	pub key: Vec<String>,
}

impl App<'_> {
	pub(crate) fn now(&self) -> i64 {
		(self.deps.now_ms)()
	}

	pub(crate) fn namespace(&self) -> String {
		self.store
			.get()
			.namespace
			.unwrap_or_else(|| namespace(self.app_id))
	}

	pub(crate) fn pool_name(&self) -> String {
		self.store
			.get()
			.pool_name
			.unwrap_or_else(|| POOL.to_owned())
	}

	/// Changes the state and returns what `change` returns.
	pub(crate) fn change_state<R>(&self, change: impl FnOnce(&mut AppState) -> R) -> R {
		let mut change = Some(change);
		let mut out = None;
		self.store.change(&mut |state| {
			if let Some(change) = change.take() {
				out = Some(change(state));
			}
		});
		out.expect("the store runs the change once")
	}

	/// The state of an app that `create` made, whether or not `delete` has
	/// started on it.
	fn existing(&self) -> Result<AppState> {
		let state = self.store.get();
		if state.created_at_ms.is_none() {
			return Err(user_error(
				"app_not_found",
				format!("app {} does not exist", self.app_id),
			));
		}
		Ok(state)
	}

	/// The state of an app that `create` made and that is not being deleted.
	pub(crate) fn created(&self) -> Result<AppState> {
		let state = self.existing()?;
		if state.deleting {
			return Err(user_error(
				"app_deleting",
				format!("app {} is being deleted", self.app_id),
			));
		}
		Ok(state)
	}

	fn view(&self, state: &AppState) -> AppView {
		AppView {
			id: self.app_id.to_owned(),
			config: state.config.clone(),
			active_release: state.active_release.clone(),
			generation: state.generation,
			created_at: state.created_at_ms.unwrap_or_default(),
			url: self.deps.http.as_ref().map(|http| http.url(self.app_id)),
			namespace: self.namespace(),
			pool: self.pool_name(),
			experimental_preview: state.forked_from.clone().zip(state.expires_at_ms).map(
				|(forked_from, expires_at)| PreviewView {
					forked_from,
					expires_at,
				},
			),
		}
	}

	fn release_view(&self, state: &AppState, id: &str) -> Result<ReleaseView> {
		state
			.releases
			.iter()
			.find(|record| record.id == id)
			.map(|record| ReleaseView::new(record, state.active_release.as_deref()))
			.with_context(|| format!("release {id} is not recorded"))
	}

	/// Project the active release into the proposed Engine pool configuration.
	fn pool_config(&self, state: &AppState) -> Result<PoolConfig> {
		let deployment = match state.active_release.as_deref() {
			Some(release_id) => match state.release(release_id) {
				Some(Release::Built { digest, entry, .. }) => {
					let url = (self.deps.release_url)(digest)?;
					let sha256 = digest.strip_prefix("sha256:").unwrap_or(digest).to_owned();
					let v8_heap_mb = state.config.vm.memory_mb;
					let memory_mb = v8_heap_mb
						.saturating_add(DEFAULT_CONTAINER_MEMORY_OVERHEAD_MB)
						.max(MIN_CONTAINER_MEMORY_MB);
					Some(DeploymentConfig {
						source: BuildSource::Url { url, sha256 },
						entry: format!("/opt/agentos/pkgs/{PACKAGE_NAME}/{release_id}/{entry}"),
						version: state.generation,
						env: state.config.env.clone(),
						// The proposed pool format cannot carry the app network policy yet.
						limits: DeploymentLimits {
							memory_mb,
							v8_heap_mb,
							cpu_millicores: DEFAULT_CPU_MILLICORES,
						},
					})
				}
				_ => None,
			},
			None => None,
		};
		Ok(PoolConfig {
			supervisor: self.deps.supervisor_pool.clone(),
			drain_on_version_upgrade: true,
			hostnames: self
				.deps
				.http
				.as_ref()
				.map(|http| vec![http.hostname(self.app_id)]),
			deployment,
		})
	}

	/// Publishes `pool` onto the Engine, translating `pool.hostname_taken` once
	/// for every caller (`create`, `update`, `activate`, `deploy`, `release_built`).
	async fn put_pool(&self, namespace: &str, pool_name: &str, pool: &PoolConfig) -> Result<()> {
		self.deps
			.engine
			.put_pool(namespace, pool_name, pool)
			.await
			.map_err(|error| {
				if is_engine_error(&error, "pool", "hostname_taken") {
					user_error(
						"hostname_taken",
						format!(
							"the hostname of app {} belongs to another pool",
							self.app_id
						),
					)
				} else {
					error
				}
			})
	}

	async fn put_pool_for(&self, state: &AppState) -> Result<PoolConfig> {
		let pool = self.pool_config(state)?;
		self.put_pool(&self.namespace(), &self.pool_name(), &pool)
			.await?;
		Ok(pool)
	}

	/// Maps definite Engine pool-configuration rejections to existing redacted
	/// error codes. Ambiguous or transient errors return `None` so callers keep
	/// them retryable instead of marking a release failed.
	fn pool_rejection(&self, error: &anyhow::Error) -> Option<(&'static str, String)> {
		if is_engine_error(error, "pool", "invalid") {
			return Some((
				"build_failed",
				"The package was built, but the Engine rejected the pool configuration.".to_owned(),
			));
		}
		error
			.downcast_ref::<rivet_error::RivetError>()
			.filter(|error| error.group() == "user" && error.code() == "hostname_taken")
			.and_then(|error| error.message.clone())
			.map(|message| ("hostname_taken", message))
	}

	fn map_deploy_rejection(&self, error: anyhow::Error) -> anyhow::Error {
		match self.pool_rejection(&error) {
			Some((code, message)) => user_error(code, message),
			None => error,
		}
	}

	/// Whether a preview may be forked from this namespace. Services holds a
	/// token for every namespace of the cluster, so what its callers may copy
	/// is decided here: the namespaces of apps, and those its config lists.
	fn may_fork(&self, fork: &ForkFrom) -> Result<()> {
		let listed = self.deps.fork_namespaces.contains(&fork.namespace);
		if listed || is_app_namespace(&fork.namespace) {
			return Ok(());
		}
		Err(user_error(
			"fork_not_allowed",
			format!(
				"namespace {} may not be forked; add it to DYNAMIC_APPS_EXPERIMENTAL_FORK_NAMESPACES in Rivet Services",
				fork.namespace
			),
		))
	}

	/// Creates the app's namespace and returns its name. The Engine never
	/// gives a name out twice, so an ID that had an app before gets the next
	/// number.
	async fn create_namespace(&self, fork: Option<&ForkFrom>) -> Result<String> {
		let parent = fork.map(|fork| fork.namespace.as_str());
		for number in 1..=MAX_NAMESPACE_NUMBER {
			let name = numbered_namespace(self.app_id, number);
			match self.deps.engine.create_namespace(&name, parent).await {
				Ok(NamespaceCreate::Ready) => return Ok(name),
				Ok(NamespaceCreate::Taken) => {}
				// The Engine says why it does not fork the namespace.
				Err(error) if fork.is_some() => {
					let refused = error
						.downcast_ref::<EngineError>()
						.filter(|error| error.group == "namespace" && error.status < 500)
						.map(|refused| refused.message.clone());
					return Err(match refused {
						Some(message) => user_error("fork_refused", message),
						None => error,
					});
				}
				Err(error) => return Err(error),
			}
		}
		Err(user_error(
			"app_id_taken",
			format!(
				"app id {} belonged to {MAX_NAMESPACE_NUMBER} apps that were deleted; use another",
				self.app_id
			),
		))
	}

	pub(crate) async fn create(&self, input: CreateInput) -> Result<AppView> {
		let _change = self.change.lock().await;
		validate_app_id(self.app_id)?;
		let mut state = self.store.get();
		if state.created_at_ms.is_some() {
			return Err(user_error(
				"app_exists",
				format!("app {} already exists", self.app_id),
			));
		}
		let CreateInput {
			env,
			vm,
			experimental_fork_from: fork,
		} = input;
		state.config = AppConfig::default().merged(ConfigInput { env, vm })?;
		if let Some(fork) = &fork {
			self.may_fork(fork)?;
		}
		let config = state.config.clone();
		self.change_state(|state| {
			state.config = config;
		});

		let namespace = self.create_namespace(fork.as_ref()).await?;
		let pool_name = fork.as_ref().and_then(|fork| fork.pool.clone());
		let pool = self.pool_config(&state)?;
		self.put_pool(&namespace, pool_name.as_deref().unwrap_or(POOL), &pool)
			.await?;
		let now = self.now();
		let expires_at_ms = fork.as_ref().map(|_| now + self.deps.preview_ttl_ms);
		let state = self.change_state(|state| {
			state.created_at_ms = Some(now);
			state.pool = Some(pool);
			state.namespace = Some(namespace);
			state.pool_name = pool_name;
			state.forked_from = fork.map(|fork| fork.namespace);
			state.expires_at_ms = expires_at_ms;
			state.clone()
		});
		Ok(self.view(&state))
	}

	/// Puts the app's pool again when it differs from what was last put, as
	/// after Services started with another domain or supervisor pool. An app
	/// whose pool was put by an older build is put once.
	pub(crate) async fn converge_pool(&self) {
		let _change = self.change.lock().await;
		let state = self.store.get();
		if state.created_at_ms.is_none() || state.deleting {
			return;
		}
		let pool = match self.pool_config(&state) {
			Ok(pool) => pool,
			Err(error) => {
				tracing::warn!(
					?error,
					app_id = self.app_id,
					"the app's pool config could not be built"
				);
				return;
			}
		};
		if state.pool.as_ref() == Some(&pool) {
			return;
		}
		let put = self
			.deps
			.engine
			.put_pool(&self.namespace(), &self.pool_name(), &pool)
			.await;
		match put {
			Ok(()) => {
				tracing::info!(
					app_id = self.app_id,
					"put the app's pool again with the current settings"
				);
				self.change_state(|state| state.pool = Some(pool));
			}
			Err(error) => {
				tracing::warn!(
					?error,
					app_id = self.app_id,
					"the app's pool was not put again"
				)
			}
		}
	}

	pub(crate) async fn update(&self, input: ConfigInput) -> Result<AppView> {
		let _change = self.change.lock().await;
		let state = self.created()?;
		let config = state.config.merged(input)?;
		// A running VM keeps the memory and env it started with, so Gantry
		// rolls VMs when either changes via a bumped deployment version.
		let swap = config.vm != state.config.vm || config.env != state.config.env;
		let mut next = state.clone();
		next.config = config;
		if swap {
			next.generation += 1;
		}
		let pool = if swap && next.active_release.is_some() {
			Some(self.put_pool_for(&next).await?)
		} else {
			None
		};
		let state = self.change_state(|state| {
			state.config = next.config;
			state.generation = next.generation;
			if let Some(pool) = pool {
				state.pool = Some(pool);
			}
			state.clone()
		});
		Ok(self.view(&state))
	}

	pub(crate) fn get(&self) -> Result<AppView> {
		Ok(self.view(&self.created()?))
	}

	/// Removes everything Dynamic Apps keeps for the app and archives its
	/// namespace. The actor destroys itself afterwards. A delete that failed
	/// part way is finished by calling it again. An app whose namespace has
	/// previews is refused and keeps running.
	pub(crate) async fn delete(&self) -> Result<()> {
		let _change = self.change.lock().await;
		let again = self.existing()?.deleting;
		self.change_state(|state| state.deleting = true);
		// The Engine looks for forks before it looks for nodes, so asking
		// first finds a preview while the app is still whole.
		let first = self.deps.engine.delete_namespace(&self.namespace()).await;
		if let Err(error) = &first {
			if is_engine_error(error, "namespace", "has_forks") {
				self.change_state(|state| state.deleting = again);
				return Err(user_error(
					"app_has_previews",
					format!(
						"app {} has previews, which read its data; delete them first",
						self.app_id
					),
				));
			}
		}
		let state = self.store.get();
		for record in &state.releases {
			self.deps.releases.destroy(self.app_id, &record.id).await;
		}
		if first.is_err() {
			self.deps.engine.delete_namespace(&self.namespace()).await?;
		}
		self.change_state(|state| *state = AppState::default());
		Ok(())
	}

	/// Deploys a release. A preview lasts its whole time again after it.
	pub(crate) async fn deploy(&self, input: Deploy) -> Result<ReleaseView> {
		let release = self.deploy_release(input).await?;
		let expires_at_ms = self.now() + self.deps.preview_ttl_ms;
		self.change_state(|state| {
			if state.forked_from.is_some() {
				state.expires_at_ms = Some(expires_at_ms);
			}
		});
		Ok(release)
	}

	async fn deploy_release(&self, input: Deploy) -> Result<ReleaseView> {
		match (input.source, input.from) {
			(Some(source), None) => self.deploy_source(source).await,
			(None, Some(from)) => self.promote(from).await,
			_ => Err(user_error(
				"invalid_deploy",
				"deploy takes either source or from",
			)),
		}
	}

	/// Activates a release already recorded as `Built`, publishing the bumped
	/// generation to the Engine before changing state.
	async fn activate_existing(&self, mut next: AppState, id: &str) -> Result<ReleaseView> {
		next.activate(id);
		let pool = self.put_pool_for(&next).await?;
		let state = self.change_state(|state| {
			state.activate(id);
			state.pool = Some(pool);
			state.clone()
		});
		self.release_view(&state, id)
	}

	async fn deploy_source(&self, source: SourceFiles) -> Result<ReleaseView> {
		let files = source_bytes(source)?;
		validate_source(&files)?;
		let id = compute_release_id(&files);
		let _change = self.change.lock().await;
		let state = self.created()?;
		// The same source again: there is nothing to build.
		if let Some(Release::Built { .. }) = state.release(&id) {
			return self
				.activate_existing(state, &id)
				.await
				.map_err(|error| self.map_deploy_rejection(error));
		}
		// A failed or rejected publish can leave an immutable package in the
		// release actor. Reuse it before asking to build the same source again.
		let release = match state.release(&id) {
			Some(Release::Queued | Release::Building | Release::Failed { .. }) => {
				let release = self.deps.releases.get(self.app_id, &id).await?;
				if matches!(release, Release::Built { .. } | Release::Building) {
					release
				} else {
					self.deps.releases.build(self.app_id, &id, &files).await?
				}
			}
			// Avoid an extra RPC on fresh deploys; only check the release actor
			// if starting the build failed (e.g., an already-adopted package).
			_ => match self.deps.releases.build(self.app_id, &id, &files).await {
				Ok(release) => release,
				Err(error) => match self.deps.releases.get(self.app_id, &id).await {
					Ok(release @ Release::Built { .. }) => release,
					_ => return Err(error),
				},
			},
		};
		let view = self.record_build(&id, release).await?;
		if let Some(error) = view.error {
			return Err(user_error(&error.code, error.message));
		}
		Ok(view)
	}

	/// Takes a release another app built, without building it again.
	async fn promote(&self, from: DeployFrom) -> Result<ReleaseView> {
		validate_app_id(&from.app)?;
		let found = self
			.deps
			.releases
			.get(&from.app, &from.release)
			.await
			.map_err(|error| {
				tracing::debug!(?error, "the release to promote was not read");
				user_error(
					"release_not_found",
					format!("app {} has no release {}", from.app, from.release),
				)
			})?;
		let Release::Built {
			digest,
			size_bytes,
			entry,
		} = found
		else {
			return Err(user_error(
				"release_not_built",
				format!("release {} of app {} is not built", from.release, from.app),
			));
		};
		let _change = self.change.lock().await;
		self.created()?;
		let release = self
			.deps
			.releases
			.adopt(self.app_id, &from.release, &digest, size_bytes, &entry)
			.await?;
		self.record(&from.release, release)
			.await
			.map_err(|error| self.map_deploy_rejection(error))
	}

	/// Records a build outcome, turning definite Engine pool rejections into a
	/// redacted `Failed` record without replacing the active release.
	async fn record_build(&self, id: &str, release: Release) -> Result<ReleaseView> {
		match self.record(id, release).await {
			Ok(view) => Ok(view),
			Err(error) => {
				let Some((code, message)) = self.pool_rejection(&error) else {
					return Err(error);
				};
				self.record(
					id,
					Release::Failed {
						code: code.to_owned(),
						message,
					},
				)
				.await
			}
		}
	}

	/// Leave a completed build pending until the Engine accepts its deployment.
	/// A failed publish can then be retried by the build notice or a release poll.
	async fn record(&self, id: &str, release: Release) -> Result<ReleaseView> {
		let mut next = self.store.get();
		let activate = matches!(release, Release::Built { .. });
		match next.releases.iter_mut().find(|record| record.id == id) {
			Some(record) => record.release = release,
			None => next.releases.push(ReleaseRecord {
				id: id.to_owned(),
				created_at_ms: self.now(),
				release,
			}),
		}
		if activate {
			next.activate(id);
			next.pool = Some(self.put_pool_for(&next).await?);
		}
		let dropped = next.trim_releases(id);
		let view = self.release_view(&next, id)?;
		self.change_state(|state| {
			state.releases = next.releases;
			if activate {
				state.active_release = next.active_release;
				state.generation = next.generation;
				state.pool = next.pool;
			}
		});
		for dropped in dropped {
			self.deps.releases.destroy(self.app_id, &dropped).await;
		}
		Ok(view)
	}

	/// A build ended. Reads how from the release itself. A notice for a
	/// release the app is not waiting on changes nothing, so a late or
	/// repeated one cannot undo a later `activate`.
	pub(crate) async fn release_built(&self, id: &str) -> Result<()> {
		let _change = self.change.lock().await;
		let state = self.store.get();
		if state.created_at_ms.is_none() || state.deleting {
			return Ok(());
		}
		if !matches!(state.release(id), Some(Release::Queued | Release::Building)) {
			return Ok(());
		}
		let release = self.deps.releases.get(self.app_id, id).await?;
		self.record_build(id, release).await?;
		Ok(())
	}

	/// The app's releases, newest first.
	pub(crate) async fn releases(&self) -> Result<Vec<ReleaseView>> {
		let state = self.created()?;
		for record in &state.releases {
			// A build's last notice can be lost. Asking again finds how it ended.
			if matches!(record.release, Release::Queued | Release::Building) {
				if let Err(error) = self.release_built(&record.id).await {
					tracing::warn!(?error, release_id = record.id, "release was not read");
				}
			}
		}
		let state = self.store.get();
		Ok(state
			.releases
			.iter()
			.rev()
			.map(|record| ReleaseView::new(record, state.active_release.as_deref()))
			.collect())
	}

	pub(crate) async fn activate(&self, id: &str) -> Result<ReleaseView> {
		let _change = self.change.lock().await;
		let state = self.created()?;
		match state.release(id) {
			Some(Release::Built { .. }) => {}
			Some(_) => {
				return Err(user_error(
					"release_not_built",
					format!("release {id} is not built"),
				))
			}
			None => {
				return Err(user_error(
					"release_not_found",
					format!("app {} has no release {id}", self.app_id),
				))
			}
		}
		self.activate_existing(state, id).await
	}

	/// A token that reaches one actor of the app and nothing else. Getting
	/// the actor's ID creates the actor, which can start a node via Gantry.
	pub(crate) async fn actor_token(&self, input: ActorTokenInput) -> Result<ActorToken> {
		self.created()?;
		let ttl = input.ttl_seconds.unwrap_or(DEFAULT_TOKEN_SECONDS);
		if ttl == 0 || ttl > MAX_TOKEN_SECONDS {
			return Err(user_error(
				"invalid_ttl",
				format!("ttlSeconds must be 1 to {MAX_TOKEN_SECONDS}"),
			));
		}
		if input.actor.name.is_empty() {
			return Err(user_error("invalid_actor", "actor.name must not be empty"));
		}
		let namespace = self.namespace();
		// A grant names an actor by its ID, not by its name and key.
		let actor_id = self
			.deps
			.engine
			.get_or_create_actor(
				&namespace,
				&self.pool_name(),
				&input.actor.name,
				&input.actor.key,
			)
			.await?;
		let token = self
			.deps
			.engine
			.create_token(&TokenRequest {
				namespace: namespace.clone(),
				duration: ttl,
				grants: vec![Grant::new(
					"actor_gateway",
					GrantTarget::Id(actor_id.clone()),
					&["read"],
				)],
			})
			.await?;
		Ok(ActorToken {
			token,
			actor_id,
			namespace,
			expires_at: self.now() + ttl as i64 * 1000,
		})
	}

	/// Reports the app's release state and live pool nodes from the Engine.
	pub(crate) async fn status(&self) -> Result<StatusView> {
		let state = self.created()?;
		let Some(active) = state.active_release.clone() else {
			return Ok(StatusView {
				state: "empty".to_owned(),
				active_release: None,
				generation: state.generation,
				nodes: Vec::new(),
			});
		};
		let pool_nodes = self
			.deps
			.engine
			.list_pool_nodes(&self.namespace(), &self.pool_name())
			.await?;
		let nodes: Vec<NodeView> = pool_nodes
			.into_iter()
			.map(|node| {
				let node_state = if node.stopping {
					NodeState::Draining
				} else if node.connected {
					NodeState::Ready
				} else {
					NodeState::Booting
				};
				// Gantry owns VM lifecycle, so node birth timestamps are not
				// tracked in Services; release reflects the active release.
				NodeView {
					id: node.key,
					state: node_state,
					release: active.clone(),
					age_ms: 0,
				}
			})
			.collect();
		let ready = nodes.iter().any(|node| node.state == NodeState::Ready);
		let app_state = match (nodes.is_empty(), ready) {
			(true, _) => "idle",
			(false, false) => "starting",
			(false, true) => "running",
		};
		Ok(StatusView {
			state: app_state.to_owned(),
			active_release: Some(active),
			generation: state.generation,
			nodes,
		})
	}
}

pub(crate) fn now_ms() -> i64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map_or(0, |elapsed| elapsed.as_millis() as i64)
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = Result<T>> + Send>>;

pub struct AppActor {
	change: tokio::sync::Mutex<()>,
}

struct CtxStore(Ctx<AppActor>);

impl Store for CtxStore {
	fn get(&self) -> AppState {
		self.0.state().clone()
	}

	fn change(&self, change: &mut dyn FnMut(&mut AppState)) {
		// The guard saves the state when it is dropped.
		change(&mut self.0.state_mut());
	}
}

/// What one action needs to act on its app.
struct Parts {
	app_id: String,
	deps: Deps,
	store: CtxStore,
}

impl Parts {
	fn new(ctx: &Ctx<AppActor>) -> Result<Self> {
		let [ActorKeySegment::String(app_id)] = ctx.key().as_slice() else {
			return Err(user_error("invalid_key", "an app's key is [appId]"));
		};
		let shared = crate::shared()?;
		let client = ctx.client()?;
		Ok(Self {
			app_id: app_id.clone(),
			deps: Deps {
				engine: shared.engine.clone(),
				releases: Arc::new(ClientReleases(client)),
				supervisor_pool: shared.config.supervisor_pool.clone(),
				release_url: shared.store.url_fn(),
				http: shared.config.http.clone(),
				fork_namespaces: shared.config.experimental_fork_namespaces.clone(),
				preview_ttl_ms: shared.config.experimental_preview_ttl_ms as i64,
				now_ms: Arc::new(now_ms),
			},
			store: CtxStore(ctx.clone()),
		})
	}

	fn app<'a>(&'a self, actor: &'a AppActor) -> App<'a> {
		App {
			app_id: &self.app_id,
			deps: &self.deps,
			store: &self.store,
			change: &actor.change,
		}
	}
}

/// Reads an action's one argument as an object. An action's arguments
/// arrive as an array, and a struct whose fields are all optional would
/// otherwise take that array as its fields in order: `[{}]` as an empty `env`.
fn from_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
	D: serde::Deserializer<'de>,
	T: serde::de::DeserializeOwned,
{
	let object = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
	serde_json::from_value(object.into()).map_err(serde::de::Error::custom)
}

/// Makes the app: its namespace and its pool.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Create(#[serde(deserialize_with = "from_object")] pub CreateInput);

impl Action for Create {
	type Output = AppView;
	const NAME: &'static str = "create";
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Update(#[serde(deserialize_with = "from_object")] pub ConfigInput);

impl Action for Update {
	type Output = AppView;
	const NAME: &'static str = "update";
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Get {}

impl Action for Get {
	type Output = AppView;
	const NAME: &'static str = "get";
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delete {}

impl Action for Delete {
	type Output = ();
	const NAME: &'static str = "delete";
}

impl Action for Deploy {
	type Output = ReleaseView;
	const NAME: &'static str = "deploy";
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListReleases {}

impl Action for ListReleases {
	type Output = Vec<ReleaseView>;
	const NAME: &'static str = "releases";
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Activate {
	pub id: String,
}

impl Action for Activate {
	type Output = ReleaseView;
	const NAME: &'static str = "activate";
}

impl Action for ActorTokenInput {
	type Output = ActorToken;
	const NAME: &'static str = "actorToken";
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {}

impl Action for Status {
	type Output = StatusView;
	const NAME: &'static str = "status";
}

/// Experimental. Scheduled for when a preview ends.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expire {}

impl Action for Expire {
	type Output = ();
	const NAME: &'static str = "expire";
}

/// From a release actor: its build ended.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReleaseBuilt {
	pub release_id: String,
}

impl Action for ReleaseBuilt {
	type Output = ();
	const NAME: &'static str = "releaseBuilt";
}

#[async_trait]
impl Actor for AppActor {
	type State = AppState;
	type Input = ();
	type Actions = (
		Create,
		Update,
		Get,
		Delete,
		Deploy,
		ListReleases,
		Activate,
		ActorTokenInput,
		Status,
		Expire,
		ReleaseBuilt,
	);
	type Events = ();
	type Queue = ();
	type ConnParams = ();
	type ConnState = ();
	type Action = action::Raw;

	async fn create_state(_ctx: &Ctx<Self>, _input: Self::Input) -> Result<Self::State> {
		Ok(AppState::default())
	}

	async fn create(_ctx: &Ctx<Self>) -> Result<Self> {
		Ok(Self {
			change: tokio::sync::Mutex::new(()),
		})
	}

	async fn on_start(self: Arc<Self>, ctx: Ctx<Self>) -> Result<()> {
		// Re-sync the pool when Services starts with a changed domain or
		// supervisor pool, or if a previous put failed transiently.
		let actor = self.clone();
		let task_ctx = ctx.clone();
		ctx.wait_until(async move {
			if let Ok(parts) = Parts::new(&task_ctx) {
				parts.app(&actor).converge_pool().await;
			}
		});
		Ok(())
	}
}

impl AppActor {
	/// Experimental. Schedules the end of a preview.
	async fn schedule_expiry(&self, ctx: &Ctx<Self>) {
		let Some(at) = ctx.state().expires_at_ms else {
			return;
		};
		if let Err(error) = ctx.schedule().at(at, Expire::NAME, &[]).await {
			tracing::warn!(?error, "the preview's end was not scheduled");
		}
	}

	/// Deletes the app, its logs and this actor.
	async fn remove(self: &Arc<Self>, ctx: &Ctx<Self>) -> Result<()> {
		let parts = Parts::new(ctx)?;
		parts.app(self).delete().await?;
		// The app's logs go with it.
		let logs = ctx.client().and_then(|client| {
			client.get(
				LOGS_ACTOR,
				vec![parts.app_id.clone()],
				GetOptions::default(),
			)
		});
		let destroyed = match logs {
			Ok(logs) => logs.action("destroy", vec![json!({})]).await.map(|_| ()),
			Err(error) => Err(error),
		};
		if let Err(error) = destroyed {
			tracing::debug!(?error, "the app's logs were not destroyed");
		}
		ctx.destroy()
	}
}

impl Handles<Create> for AppActor {
	type Future = BoxFuture<AppView>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, action: Create) -> Self::Future {
		Box::pin(async move {
			let app = Parts::new(&ctx)?.app(&self).create(action.0).await?;
			self.schedule_expiry(&ctx).await;
			Ok(app)
		})
	}
}

impl Handles<Update> for AppActor {
	type Future = BoxFuture<AppView>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, action: Update) -> Self::Future {
		Box::pin(async move { Parts::new(&ctx)?.app(&self).update(action.0).await })
	}
}

impl Handles<Get> for AppActor {
	type Future = BoxFuture<AppView>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, _action: Get) -> Self::Future {
		Box::pin(async move { Parts::new(&ctx)?.app(&self).get() })
	}
}

impl Handles<Delete> for AppActor {
	type Future = BoxFuture<()>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, _action: Delete) -> Self::Future {
		Box::pin(async move { self.remove(&ctx).await })
	}
}

impl Handles<Deploy> for AppActor {
	type Future = BoxFuture<ReleaseView>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, action: Deploy) -> Self::Future {
		Box::pin(async move {
			let release = Parts::new(&ctx)?.app(&self).deploy(action).await?;
			self.schedule_expiry(&ctx).await;
			Ok(release)
		})
	}
}

impl Handles<ListReleases> for AppActor {
	type Future = BoxFuture<Vec<ReleaseView>>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, _action: ListReleases) -> Self::Future {
		Box::pin(async move { Parts::new(&ctx)?.app(&self).releases().await })
	}
}

impl Handles<Activate> for AppActor {
	type Future = BoxFuture<ReleaseView>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, action: Activate) -> Self::Future {
		Box::pin(async move { Parts::new(&ctx)?.app(&self).activate(&action.id).await })
	}
}

impl Handles<ActorTokenInput> for AppActor {
	type Future = BoxFuture<ActorToken>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, action: ActorTokenInput) -> Self::Future {
		Box::pin(async move { Parts::new(&ctx)?.app(&self).actor_token(action).await })
	}
}

impl Handles<Status> for AppActor {
	type Future = BoxFuture<StatusView>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, _action: Status) -> Self::Future {
		Box::pin(async move { Parts::new(&ctx)?.app(&self).status().await })
	}
}

impl Handles<Expire> for AppActor {
	type Future = BoxFuture<()>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, _action: Expire) -> Self::Future {
		Box::pin(async move {
			// A deploy since this was scheduled moved the end, and scheduled
			// another of these for it.
			if !ctx.state().expired(now_ms()) {
				return Ok(());
			}
			tracing::info!(key = ?ctx.key(), "a preview reached its end; deleting it");
			if let Err(error) = self.remove(&ctx).await {
				tracing::warn!(?error, "an ended preview was not deleted");
				ctx.schedule()
					.at(now_ms() + EXPIRE_RETRY_MS, Expire::NAME, &[])
					.await?;
			}
			Ok(())
		})
	}
}

impl Handles<ReleaseBuilt> for AppActor {
	type Future = BoxFuture<()>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, action: ReleaseBuilt) -> Self::Future {
		Box::pin(async move {
			Parts::new(&ctx)?
				.app(&self)
				.release_built(&action.release_id)
				.await
		})
	}
}

#[cfg(test)]
#[path = "../tests/unit/app.rs"]
mod tests;
