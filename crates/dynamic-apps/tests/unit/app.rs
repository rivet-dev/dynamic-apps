use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;

use anyhow::anyhow;
use serde_json::Value;

use super::*;
use crate::engine::PoolNode;
use crate::DEFAULT_SUPERVISOR_POOL;

fn error_code(error: &anyhow::Error) -> String {
	let error = rivet_error::RivetError::extract(error);
	format!("{}.{}", error.group(), error.code())
}

fn extracted_message(error: &anyhow::Error) -> String {
	rivet_error::RivetError::extract(error).to_string()
}

/// An Engine that records what it was asked.
#[derive(Default)]
struct StubEngine {
	calls: Mutex<Vec<String>>,
	pools: Mutex<Vec<PoolConfig>>,
	tokens: Mutex<Vec<TokenRequest>>,
	/// The keys the Engine lists as connected nodes.
	connected: Mutex<Vec<String>>,
	/// The keys the Engine lists as booting (not yet connected) nodes.
	disconnected: Mutex<Vec<String>>,
	/// The keys the Engine lists as stopping/draining nodes.
	stopping: Mutex<Vec<String>>,
	/// How many more times the Engine refuses to delete a namespace, as it
	/// does while a node of it is connected.
	delete_refusals: Mutex<u32>,
	/// The names that belong to namespaces that are gone.
	taken: Mutex<Vec<String>>,
	/// Whether the namespace has a live fork.
	forked: Mutex<bool>,
}

impl StubEngine {
	fn called(&self, call: impl Into<String>) {
		self.calls.lock().unwrap().push(call.into());
	}

	fn calls(&self) -> Vec<String> {
		self.calls.lock().unwrap().clone()
	}

	fn pools(&self) -> Vec<PoolConfig> {
		self.pools.lock().unwrap().clone()
	}
}

#[async_trait]
impl Engine for StubEngine {
	async fn create_namespace(
		&self,
		namespace: &str,
		fork_from: Option<&str>,
	) -> Result<NamespaceCreate> {
		let from = fork_from.map(|from| format!(" from {from}"));
		self.called(format!(
			"create_namespace {namespace}{}",
			from.unwrap_or_default()
		));
		Ok(
			if self
				.taken
				.lock()
				.unwrap()
				.iter()
				.any(|name| name == namespace)
			{
				NamespaceCreate::Taken
			} else {
				NamespaceCreate::Ready
			},
		)
	}

	async fn put_pool(&self, namespace: &str, name: &str, pool: &PoolConfig) -> Result<()> {
		self.called(format!("put_pool {namespace} {name}"));
		self.pools.lock().unwrap().push(pool.clone());
		Ok(())
	}

	async fn list_pool_nodes(&self, _namespace: &str, _pool: &str) -> Result<Vec<PoolNode>> {
		self.called("list_pool_nodes");
		let listed = |keys: &Mutex<Vec<String>>, connected: bool, stopping: bool| {
			keys.lock()
				.unwrap()
				.iter()
				.map(|key| PoolNode {
					key: key.clone(),
					connected,
					stopping,
				})
				.collect::<Vec<_>>()
		};
		Ok([
			listed(&self.connected, true, false),
			listed(&self.disconnected, false, false),
			listed(&self.stopping, true, true),
		]
		.concat())
	}

	async fn create_token(&self, request: &TokenRequest) -> Result<String> {
		self.tokens.lock().unwrap().push(request.clone());
		Ok("token".to_owned())
	}

	async fn get_or_create_actor(
		&self,
		namespace: &str,
		_pool: &str,
		name: &str,
		key: &[String],
	) -> Result<String> {
		self.called(format!("get_or_create_actor {namespace} {name} {key:?}"));
		Ok(format!("id-of-{name}-{}", key.join("-")))
	}

	async fn delete_namespace(&self, namespace: &str) -> Result<()> {
		self.called(format!("delete_namespace {namespace}"));
		if *self.forked.lock().unwrap() {
			return Err(EngineError {
				status: 409,
				group: "namespace".to_owned(),
				code: "has_forks".to_owned(),
				message: "the namespace has live forks".to_owned(),
			}
			.into());
		}
		let mut refusals = self.delete_refusals.lock().unwrap();
		if *refusals > 0 {
			*refusals -= 1;
			return Err(anyhow!("the namespace has connected nodes"));
		}
		Ok(())
	}
}

/// Release actors that never build: a test says how each build ended.
#[derive(Default)]
struct StubReleases {
	calls: Mutex<Vec<String>>,
	releases: Mutex<BTreeMap<(String, String), Release>>,
}

impl StubReleases {
	fn set(&self, app_id: &str, release_id: &str, release: Release) {
		self.releases
			.lock()
			.unwrap()
			.insert((app_id.to_owned(), release_id.to_owned()), release);
	}

	fn calls(&self) -> Vec<String> {
		self.calls.lock().unwrap().clone()
	}
}

#[async_trait]
impl Releases for StubReleases {
	async fn build(
		&self,
		app_id: &str,
		release_id: &str,
		_files: &BTreeMap<String, Vec<u8>>,
	) -> Result<Release> {
		self.calls
			.lock()
			.unwrap()
			.push(format!("build {app_id} {release_id}"));
		let mut releases = self.releases.lock().unwrap();
		let release = releases
			.entry((app_id.to_owned(), release_id.to_owned()))
			.or_insert(Release::Queued);
		release.begin_build()?;
		Ok(release.clone())
	}

	async fn adopt(
		&self,
		app_id: &str,
		release_id: &str,
		digest: &str,
		size_bytes: u64,
		entry: &str,
	) -> Result<Release> {
		self.calls
			.lock()
			.unwrap()
			.push(format!("adopt {app_id} {release_id} {digest}"));
		let mut releases = self.releases.lock().unwrap();
		let release = releases
			.entry((app_id.to_owned(), release_id.to_owned()))
			.or_insert(Release::Queued);
		release.adopt(digest.to_owned(), size_bytes, entry.to_owned())?;
		Ok(release.clone())
	}

	async fn get(&self, app_id: &str, release_id: &str) -> Result<Release> {
		self.releases
			.lock()
			.unwrap()
			.get(&(app_id.to_owned(), release_id.to_owned()))
			.cloned()
			.context("no such release")
	}

	async fn destroy(&self, app_id: &str, release_id: &str) {
		self.calls
			.lock()
			.unwrap()
			.push(format!("destroy {app_id} {release_id}"));
	}
}

struct MemStore(Mutex<AppState>);

impl Store for MemStore {
	fn get(&self) -> AppState {
		self.0.lock().unwrap().clone()
	}

	fn change(&self, change: &mut dyn FnMut(&mut AppState)) {
		change(&mut self.0.lock().unwrap());
	}
}

/// One app with stubs for everything it calls and a clock the test moves.
struct Harness {
	engine: Arc<StubEngine>,
	releases: Arc<StubReleases>,
	clock: Arc<AtomicI64>,
	deps: Deps,
	store: Arc<MemStore>,
	change: tokio::sync::Mutex<()>,
}

impl Harness {
	fn new() -> Self {
		let engine = Arc::new(StubEngine::default());
		let releases = Arc::new(StubReleases::default());
		let clock = Arc::new(AtomicI64::new(1_000_000));
		let now = clock.clone();
		Self {
			deps: Deps {
				engine: engine.clone(),
				releases: releases.clone(),
				supervisor_pool: DEFAULT_SUPERVISOR_POOL.to_owned(),
				release_url: Arc::new(|digest| Ok(format!("http://store.test/{digest}"))),
				http: Some(AppHttp::parse("https://apps.test").unwrap()),
				fork_namespaces: Vec::new(),
				preview_ttl_ms: 1_000,
				now_ms: Arc::new(move || now.load(Ordering::SeqCst)),
			},
			engine,
			releases,
			clock,
			store: Arc::new(MemStore(Mutex::new(AppState::default()))),
			change: tokio::sync::Mutex::new(()),
		}
	}

	fn app(&self) -> App<'_> {
		App {
			app_id: "acme",
			deps: &self.deps,
			store: &*self.store,
			change: &self.change,
		}
	}

	fn state(&self) -> AppState {
		self.store.get()
	}

	/// Deploys a source that differs by `name`, ends its build as `built`
	/// says, and returns the release's id.
	async fn deploy(&self, name: &str, built: bool) -> String {
		let view = self.app().deploy(source(name)).await.unwrap();
		assert_eq!(view.status, "building");
		let release = if built {
			Release::Built {
				digest: format!("sha256:{name}"),
				size_bytes: 42,
				entry: "dist/main.mjs".to_owned(),
			}
		} else {
			Release::Failed {
				code: "install_failed".to_owned(),
				message: "npm install exited with code 1".to_owned(),
			}
		};
		self.releases.set("acme", &view.id, release);
		self.app().release_built(&view.id).await.unwrap();
		view.id
	}
}

fn source(name: &str) -> Deploy {
	Deploy {
		source: Some(SourceFiles::from([
			(
				"package.json".to_owned(),
				FileContent::Text("{}".to_owned()),
			),
			(
				"index.ts".to_owned(),
				FileContent::Text(format!("export const name = {name:?};")),
			),
		])),
		from: None,
	}
}

fn env(pairs: &[(&str, &str)]) -> ConfigInput {
	ConfigInput {
		env: Some(
			pairs
				.iter()
				.map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
				.collect(),
		),
		..ConfigInput::default()
	}
}

/// What `create` takes to make a preview of this namespace.
fn fork_of(namespace: &str, pool: Option<&str>) -> CreateInput {
	CreateInput {
		experimental_fork_from: Some(ForkFrom {
			namespace: namespace.to_owned(),
			pool: pool.map(str::to_owned),
		}),
		..CreateInput::default()
	}
}

#[tokio::test]
async fn a_changed_domain_or_supervisor_converges_the_pool() {
	let mut harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	assert_eq!(harness.engine.pools().len(), 1);
	// Converging with unchanged settings puts nothing.
	harness.app().converge_pool().await;
	assert_eq!(harness.engine.pools().len(), 1);

	// Services starts again with another domain and supervisor pool.
	// Convergence puts the pool again, once.
	harness.deps.http = Some(AppHttp::parse("https://other.test").unwrap());
	harness.deps.supervisor_pool = "gantry-eu".to_owned();
	harness.app().converge_pool().await;
	harness.app().converge_pool().await;
	let pools = harness.engine.pools();
	assert_eq!(pools.len(), 2);
	assert_eq!(pools[1].supervisor, "gantry-eu");
	assert_eq!(pools[1].hostnames, Some(vec!["acme.other.test".to_owned()]));
	assert_eq!(harness.state().pool.as_ref(), Some(&pools[1]));

	// An app that is being deleted is left alone.
	harness.deps.http = None;
	harness.store.change(&mut |state| state.deleting = true);
	harness.app().converge_pool().await;
	assert_eq!(harness.engine.pools().len(), 2);
}

#[tokio::test]
async fn without_a_domain_an_app_has_no_url_and_its_pool_no_hostname() {
	let mut harness = Harness::new();
	harness.deps.http = None;
	let app = harness.app().create(CreateInput::default()).await.unwrap();
	assert_eq!(app.url, None);
	assert_eq!(harness.engine.pools()[0].hostnames, None);
}

#[tokio::test]
async fn an_id_whose_app_was_deleted_gets_the_next_namespace() {
	let harness = Harness::new();
	*harness.engine.taken.lock().unwrap() = vec![
		"dynamic-app-acme".to_owned(),
		"dynamic-app2-acme".to_owned(),
	];
	let app = harness.app().create(CreateInput::default()).await.unwrap();
	assert_eq!(app.namespace, "dynamic-app3-acme");
	assert_eq!(app.url.as_deref(), Some("https://acme.apps.test"));
	harness.app().delete().await.unwrap();
	assert_eq!(
		harness.engine.calls().last().unwrap(),
		"delete_namespace dynamic-app3-acme"
	);
}

#[tokio::test]
async fn a_preview_forks_only_what_it_may() {
	let mut harness = Harness::new();
	harness.deps.fork_namespaces = vec!["production".to_owned()];
	// Services' token reaches every namespace. Its callers do not.
	for namespace in ["default", "production-2", "dynamic-app", "dynamic-apps-x"] {
		let error = harness
			.app()
			.create(fork_of(namespace, None))
			.await
			.unwrap_err();
		assert_eq!(error_code(&error), "user.fork_not_allowed", "{namespace}");
	}
	assert!(harness.engine.calls().is_empty());

	let app = harness
		.app()
		.create(fork_of("production", Some("workers")))
		.await
		.unwrap();
	assert_eq!(
		harness.engine.calls(),
		[
			"create_namespace dynamic-app-acme from production",
			"put_pool dynamic-app-acme workers"
		]
	);
	// The forked actors stay in their pool, so the app's nodes are of it.
	assert_eq!(app.pool, "workers");
	let preview = app.experimental_preview.unwrap();
	assert_eq!(preview.forked_from, "production");
	assert_eq!(preview.expires_at, 1_000_000 + 1_000);

	// A preview of another app needs no setting.
	let harness = Harness::new();
	let app = harness
		.app()
		.create(fork_of("dynamic-app2-shop", None))
		.await
		.unwrap();
	assert_eq!(app.pool, "default");
}

#[tokio::test]
async fn a_deploy_moves_the_end_of_a_preview_and_only_of_a_preview() {
	let harness = Harness::new();
	harness
		.app()
		.create(fork_of("dynamic-app-shop", None))
		.await
		.unwrap();
	assert!(!harness.state().expired(1_000_999));
	assert!(harness.state().expired(1_001_000));
	harness.clock.store(1_000_500, Ordering::SeqCst);
	harness.deploy("a", true).await;
	assert!(!harness.state().expired(1_001_000));
	assert!(harness.state().expired(1_001_500));

	let harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	harness.deploy("a", true).await;
	assert_eq!(harness.state().expires_at_ms, None);
	assert!(!harness.state().expired(i64::MAX));
}

#[tokio::test]
async fn an_app_with_previews_is_not_deleted_and_keeps_running() {
	let harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	harness.deploy("a", true).await;
	let before = harness.state();

	*harness.engine.forked.lock().unwrap() = true;
	let error = harness.app().delete().await.unwrap_err();
	assert_eq!(error_code(&error), "user.app_has_previews");
	// Nothing was stopped or removed.
	assert_eq!(harness.state(), before);
	assert!(!harness
		.releases
		.calls()
		.iter()
		.any(|call| call.starts_with("destroy")));

	*harness.engine.forked.lock().unwrap() = false;
	harness.app().delete().await.unwrap();
}

#[tokio::test]
async fn create_refuses_reserved_env_keys() {
	let harness = Harness::new();
	for key in ["RIVET_TOKEN", "RIVETKIT_RUNTIME", "NODE_ENV"] {
		let error = harness
			.app()
			.create(created_with(env(&[(key, "x")])))
			.await
			.unwrap_err();
		assert_eq!(error_code(&error), "user.reserved_env_key", "{key}");
	}
	let error = harness
		.app()
		.create(created_with(env(&[("A-B", "x")])))
		.await
		.unwrap_err();
	assert_eq!(error_code(&error), "user.invalid_env");
	// A refused create asks the Engine for nothing, and there is no app yet.
	assert!(harness.engine.calls().is_empty());
	assert_eq!(
		error_code(&harness.app().get().unwrap_err()),
		"user.app_not_found"
	);

	let app = harness
		.app()
		.create(created_with(env(&[("LOG_LEVEL", "info")])))
		.await
		.unwrap();
	assert_eq!(app.id, "acme");
	assert_eq!(app.config.env["LOG_LEVEL"], "info");
	assert_eq!(app.config.vm.memory_mb, 128);
	assert_eq!(app.config.vm.network, Network::Deny);
	assert_eq!(app.created_at, 1_000_000);
	assert_eq!(
		harness.engine.calls(),
		[
			"create_namespace dynamic-app-acme",
			"put_pool dynamic-app-acme default"
		]
	);
	let pool = harness.engine.pools()[0].clone();
	assert_eq!(pool.supervisor, DEFAULT_SUPERVISOR_POOL);
	assert!(pool.drain_on_version_upgrade);
	assert_eq!(pool.hostnames, Some(vec!["acme.apps.test".to_owned()]));
	assert_eq!(pool.deployment, None);
	assert_eq!(app.url.as_deref(), Some("https://acme.apps.test"));
	assert_eq!(app.namespace, "dynamic-app-acme");

	// An update is held to the same rule, and an app is made once.
	let error = harness
		.app()
		.update(env(&[("NODE_ENV", "x")]))
		.await
		.unwrap_err();
	assert_eq!(error_code(&error), "user.reserved_env_key");
	let error = harness
		.app()
		.create(CreateInput::default())
		.await
		.unwrap_err();
	assert_eq!(error_code(&error), "user.app_exists");
}

fn created_with(config: ConfigInput) -> CreateInput {
	CreateInput {
		env: config.env,
		vm: config.vm,
		experimental_fork_from: None,
	}
}

#[tokio::test]
async fn config_values_are_bounded() {
	let harness = Harness::new();
	for memory_mb in [8, 4096] {
		let input = CreateInput {
			vm: Some(VmInput {
				memory_mb: Some(memory_mb),
				network: None,
			}),
			..CreateInput::default()
		};
		let error = harness.app().create(input).await.unwrap_err();
		assert_eq!(error_code(&error), "user.invalid_config");
	}
	let big = "x".repeat(MAX_ENV_BYTES);
	let error = harness
		.app()
		.create(created_with(env(&[("A", &big)])))
		.await
		.unwrap_err();
	assert_eq!(error_code(&error), "user.env_too_large");
}

#[tokio::test]
async fn a_failed_build_leaves_the_active_release_and_pool_alone() {
	let harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	let good = harness.deploy("good", true).await;
	let before = harness.state();
	assert_eq!(before.active_release.as_deref(), Some(good.as_str()));
	assert_eq!(before.generation, 1);
	let pools_before = harness.engine.pools().len();

	let bad = harness.deploy("bad", false).await;
	let after = harness.state();
	assert_eq!(after.active_release, before.active_release);
	assert_eq!(after.generation, before.generation);
	assert_eq!(harness.engine.pools().len(), pools_before);
	let releases = harness.app().releases().await.unwrap();
	assert_eq!(
		releases
			.iter()
			.map(|release| (release.id.as_str(), release.status.as_str()))
			.collect::<Vec<_>>(),
		[(bad.as_str(), "failed"), (good.as_str(), "active")]
	);
	assert_eq!(releases[0].error.as_ref().unwrap().code, "install_failed");
	assert_eq!(releases[1].size_bytes, Some(42));

	// A release that is not built cannot serve.
	let error = harness.app().activate(&bad).await.unwrap_err();
	assert_eq!(error_code(&error), "user.release_not_built");
	let error = harness.app().activate("nope").await.unwrap_err();
	assert_eq!(error_code(&error), "user.release_not_found");
}

#[tokio::test]
async fn a_failed_pool_publish_keeps_the_previous_release_active_until_retry() {
	let mut harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	let previous = harness.deploy("old", true).await;
	let pending = harness.app().deploy(source("new")).await.unwrap();
	harness.releases.set(
		"acme",
		&pending.id,
		Release::Built {
			digest: "sha256:new".to_owned(),
			size_bytes: 1,
			entry: "dist/main.mjs".to_owned(),
		},
	);

	let unavailable = Arc::new(std::sync::atomic::AtomicBool::new(true));
	let failed = unavailable.clone();
	let engine = crate::engine::tests::StubEngine::start(move |_| {
		if failed.load(Ordering::SeqCst) {
			(503, json!({}))
		} else {
			(200, json!({}))
		}
	})
	.await;
	harness.deps.engine = Arc::new(crate::EngineClient::new(&engine.url, "management-token"));
	let app = harness.app();
	assert!(app.release_built(&pending.id).await.is_err());
	let releases = app.releases().await.unwrap();
	assert_eq!(releases[0].status, "building");
	assert_eq!(releases[1].status, "active");
	let before = app.get().unwrap();
	assert_eq!(before.active_release, Some(previous));
	assert_eq!(before.generation, 1);

	unavailable.store(false, Ordering::SeqCst);
	let releases = app.releases().await.unwrap();
	assert_eq!(releases[0].id, pending.id);
	assert_eq!(releases[0].status, "active");
	app.release_built(&pending.id).await.unwrap();
	assert_eq!(app.get().unwrap().generation, 2);
}

#[tokio::test]
async fn a_rejected_deployment_stops_polling_and_can_be_published_again() {
	let mut harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	let previous = harness.deploy("old", true).await;
	let pending = harness.app().deploy(source("new")).await.unwrap();
	harness.releases.set(
		"acme",
		&pending.id,
		Release::Built {
			digest: "sha256:new".to_owned(),
			size_bytes: 1,
			entry: "dist/main.mjs".to_owned(),
		},
	);
	let engine = crate::engine::tests::StubEngine::start(|_| {
		(
			400,
			json!({"group":"pool","code":"invalid","message":"private value"}),
		)
	})
	.await;
	harness.deps.engine = Arc::new(crate::EngineClient::new(&engine.url, "management-token"));
	let releases = harness.app().releases().await.unwrap();
	assert_eq!(releases[0].status, "failed");
	let error = releases[0].error.as_ref().unwrap();
	assert!(error.message.contains("pool configuration"));
	assert!(!error.message.contains("private value"));
	assert_eq!(releases[1].id, previous);
	assert_eq!(releases[1].status, "active");

	let fixed = crate::engine::tests::StubEngine::start(|_| (200, json!({}))).await;
	harness.deps.engine = Arc::new(crate::EngineClient::new(&fixed.url, "management-token"));
	assert_eq!(harness.app().releases().await.unwrap(), releases);
	let retry = harness.app().deploy(source("new")).await.unwrap();
	assert_eq!(retry.id, pending.id);
	assert_eq!(retry.status, "active");
	assert_eq!(harness.app().get().unwrap().generation, 2);
}

fn built(name: &str) -> Release {
	Release::Built {
		digest: format!("sha256:{name}"),
		size_bytes: 1,
		entry: "dist/main.mjs".to_owned(),
	}
}

/// Returns a real HTTP stub Engine backed by a mutable `(status, body)` answer.
async fn stub_http_engine(
	initial: (u16, Value),
) -> (
	Arc<Mutex<(u16, Value)>>,
	crate::engine::tests::StubEngine,
	Arc<dyn Engine>,
) {
	let response = Arc::new(Mutex::new(initial));
	let current = response.clone();
	let engine =
		crate::engine::tests::StubEngine::start(move |_| current.lock().unwrap().clone()).await;
	let client: Arc<dyn Engine> =
		Arc::new(crate::EngineClient::new(&engine.url, "management-token"));
	(response, engine, client)
}

#[tokio::test]
async fn rejected_or_failed_publish_preserves_usable_state_and_preview_ttl() {
	let mut harness = Harness::new();
	harness
		.app()
		.create(fork_of("dynamic-app-shop", None))
		.await
		.unwrap();
	let first = harness.deploy("first", true).await;
	let second = harness.deploy("second", true).await;
	// A stale build notice for an older already-built release never reactivates it.
	harness.app().release_built(&first).await.unwrap();
	let usable_app = harness.app().get().unwrap();
	let usable_releases = harness.app().releases().await.unwrap();
	assert_eq!(usable_app.active_release.as_deref(), Some(second.as_str()));
	assert_eq!(usable_app.generation, 2);

	let (response, _engine, client) = stub_http_engine((
		400,
		json!({"group":"pool","code":"invalid","message":"private value"}),
	))
	.await;
	harness.deps.engine = client;
	// Advance clock so any accidental preview TTL extension is visible.
	harness.clock.store(1_000_500, Ordering::SeqCst);

	for (status, body, deploy_code) in [
		(
			400u16,
			json!({"group":"pool","code":"invalid","message":"private value"}),
			Some("user.build_failed"),
		),
		(503u16, json!({}), None),
	] {
		*response.lock().unwrap() = (status, body);
		for error in [
			harness
				.app()
				.update(env(&[("API_KEY", "next")]))
				.await
				.unwrap_err(),
			harness.app().activate(&first).await.unwrap_err(),
		] {
			assert!(!extracted_message(&error).contains("private value"));
		}
		let error = harness.app().deploy(source("first")).await.unwrap_err();
		if let Some(code) = deploy_code {
			assert_eq!(error_code(&error), code);
		}
		assert!(!extracted_message(&error).contains("private value"));
		assert_eq!(harness.app().get().unwrap(), usable_app);
		assert_eq!(harness.app().releases().await.unwrap(), usable_releases);
	}

	// Ambiguous failures keep a pending release retryable without shifting state or TTL.
	let pending = harness.app().deploy(source("third")).await.unwrap();
	harness.releases.set("acme", &pending.id, built("third"));
	let builds_before = harness.releases.calls().len();
	let before_retry = harness.app().get().unwrap();
	harness.clock.store(1_000_800, Ordering::SeqCst);

	*response.lock().unwrap() = (
		403,
		json!({"group":"auth","code":"forbidden","message":"token expired"}),
	);
	assert_eq!(
		harness.app().releases().await.unwrap()[0].status,
		"building"
	);

	*response.lock().unwrap() = (503, json!({}));
	assert!(harness.app().deploy(source("third")).await.is_err());
	assert_eq!(harness.releases.calls().len(), builds_before);
	assert_eq!(harness.app().get().unwrap(), before_retry);
	assert_eq!(
		harness.app().releases().await.unwrap()[0].status,
		"building"
	);

	// Definite rejections record `failed` (redacted) without replacing active state or TTL.
	*response.lock().unwrap() = (
		400,
		json!({"group":"pool","code":"invalid","message":"private value"}),
	);
	let error = harness.app().deploy(source("third")).await.unwrap_err();
	assert_eq!(error_code(&error), "user.build_failed");
	assert!(!extracted_message(&error).contains("private value"));
	assert_eq!(harness.app().get().unwrap(), before_retry);
	assert_eq!(harness.app().releases().await.unwrap()[0].status, "failed");

	// Recovery lets update, prior activation, and built-package retry succeed.
	*response.lock().unwrap() = (200, json!({}));
	let updated = harness
		.app()
		.update(env(&[("API_KEY", "next")]))
		.await
		.unwrap();
	assert_eq!(updated.generation, 3);
	assert_eq!(
		harness.app().activate(&first).await.unwrap().status,
		"active"
	);
	let active = harness.app().deploy(source("third")).await.unwrap();
	assert_eq!(
		(active.id.as_str(), active.status.as_str()),
		(pending.id.as_str(), "active")
	);
	assert_eq!(harness.releases.calls().len(), builds_before);
	assert_eq!(harness.app().get().unwrap().generation, 5);

	// `pool.hostname_taken` stops polling on builds and maps on update/activate.
	let conflict = harness.app().deploy(source("conflict")).await.unwrap();
	harness
		.releases
		.set("acme", &conflict.id, built("conflict"));
	*response.lock().unwrap() = (
		409,
		json!({"group":"pool","code":"hostname_taken","message":"other pool"}),
	);
	let releases = harness.app().releases().await.unwrap();
	assert_eq!(releases[0].status, "failed");
	assert_eq!(releases[0].error.as_ref().unwrap().code, "hostname_taken");
	assert_eq!(
		error_code(
			&harness
				.app()
				.update(env(&[("API_KEY", "v2")]))
				.await
				.unwrap_err()
		),
		"user.hostname_taken"
	);

	// A fresh build returning `Built` immediately uses the same rejection handling.
	struct ImmediateBuild(Arc<StubReleases>);
	#[async_trait]
	impl Releases for ImmediateBuild {
		async fn build(
			&self,
			app_id: &str,
			release_id: &str,
			_: &BTreeMap<String, Vec<u8>>,
		) -> Result<Release> {
			let release = built("sync");
			self.0.set(app_id, release_id, release.clone());
			Ok(release)
		}
		async fn adopt(&self, app_id: &str, id: &str, d: &str, s: u64, e: &str) -> Result<Release> {
			self.0.adopt(app_id, id, d, s, e).await
		}
		async fn get(&self, app_id: &str, id: &str) -> Result<Release> {
			self.0.get(app_id, id).await
		}
		async fn destroy(&self, app_id: &str, id: &str) {
			self.0.destroy(app_id, id).await;
		}
	}
	harness.deps.releases = Arc::new(ImmediateBuild(harness.releases.clone()));
	*response.lock().unwrap() = (
		400,
		json!({"group":"pool","code":"invalid","message":"private value"}),
	);
	let error = harness.app().deploy(source("sync")).await.unwrap_err();
	assert_eq!(error_code(&error), "user.build_failed");
	assert!(!extracted_message(&error).contains("private value"));
	assert_eq!(harness.app().releases().await.unwrap()[0].status, "failed");
	assert_eq!(
		harness.app().get().unwrap().active_release.as_deref(),
		Some(pending.id.as_str())
	);
}

#[tokio::test]
async fn failed_promotion_and_cross_app_rejection_preserve_isolation_and_repromotion() {
	let releases = Arc::new(StubReleases::default());
	let prod_response = Arc::new(Mutex::new((200u16, json!({}))));
	let current_prod = prod_response.clone();
	let engine = crate::engine::tests::StubEngine::start(move |request| {
		if request.method == "POST" && request.path == "/namespaces" {
			let name = request.body["name"].as_str().unwrap_or_default();
			return (
				200,
				json!({ "namespace": { "name": name, "status": "live" } }),
			);
		}
		if request.path.contains("namespace=dynamic-app-prod") {
			return current_prod.lock().unwrap().clone();
		}
		(200, json!({}))
	})
	.await;
	let deps = Deps {
		engine: Arc::new(crate::EngineClient::new(&engine.url, "management-token")),
		releases: releases.clone(),
		supervisor_pool: DEFAULT_SUPERVISOR_POOL.to_owned(),
		release_url: Arc::new(|digest| Ok(format!("http://store.test/{digest}"))),
		http: Some(AppHttp::parse("https://apps.test").unwrap()),
		fork_namespaces: Vec::new(),
		preview_ttl_ms: 1_000,
		now_ms: Arc::new(|| 1_000_000),
	};
	let (staging_store, prod_store) = (
		MemStore(Mutex::new(AppState::default())),
		MemStore(Mutex::new(AppState::default())),
	);
	let (staging_change, prod_change) = (tokio::sync::Mutex::new(()), tokio::sync::Mutex::new(()));
	let staging = App {
		app_id: "staging",
		deps: &deps,
		store: &staging_store,
		change: &staging_change,
	};
	let prod = App {
		app_id: "prod",
		deps: &deps,
		store: &prod_store,
		change: &prod_change,
	};
	let promote = |release: &str| Deploy {
		source: None,
		from: Some(DeployFrom {
			app: "staging".to_owned(),
			release: release.to_owned(),
		}),
	};

	staging.create(CreateInput::default()).await.unwrap();
	prod.create(CreateInput::default()).await.unwrap();
	let v1 = staging.deploy(source("v1")).await.unwrap().id;
	releases.set("staging", &v1, built("v1"));
	staging.release_built(&v1).await.unwrap();
	let prod_v0 = prod.deploy(source("prod-v0")).await.unwrap().id;
	releases.set("prod", &prod_v0, built("prod-v0"));
	prod.release_built(&prod_v0).await.unwrap();
	let prod_before = prod.get().unwrap();

	// Rejecting `prod` keeps `prod` on `prod_v0` while `staging` deploys `v2` cleanly.
	*prod_response.lock().unwrap() = (
		400,
		json!({"group":"pool","code":"invalid","message":"private value"}),
	);
	let error = prod.deploy(promote(&v1)).await.unwrap_err();
	assert_eq!(error_code(&error), "user.build_failed");
	assert!(!extracted_message(&error).contains("private value"));
	let v2 = staging.deploy(source("v2")).await.unwrap().id;
	releases.set("staging", &v2, built("v2"));
	staging.release_built(&v2).await.unwrap();
	assert_eq!(
		staging.get().unwrap().active_release.as_deref(),
		Some(v2.as_str())
	);
	assert_eq!(prod.get().unwrap(), prod_before);

	// After failed adopt, deploying `source("v1")` directly reuses the adopted release.
	*prod_response.lock().unwrap() = (200, json!({}));
	assert_eq!(prod.deploy(source("v1")).await.unwrap().status, "active");
	assert_eq!(prod.deploy(promote(&v2)).await.unwrap().status, "active");
	assert_eq!(prod.get().unwrap().generation, 3);

	// Re-promoting prior `v1` fails safely on 503 and activates cleanly once accepted.
	*prod_response.lock().unwrap() = (503, json!({}));
	assert!(prod.deploy(promote(&v1)).await.is_err());
	assert_eq!(
		prod.get().unwrap().active_release.as_deref(),
		Some(v2.as_str())
	);
	assert_eq!(prod.get().unwrap().generation, 3);

	*prod_response.lock().unwrap() = (200, json!({}));
	let re_promoted = prod.deploy(promote(&v1)).await.unwrap();
	assert_eq!(
		(re_promoted.id.as_str(), re_promoted.status.as_str()),
		(v1.as_str(), "active")
	);
	assert_eq!(prod.get().unwrap().generation, 4);
}

#[tokio::test]
async fn a_lost_build_notice_is_found_by_asking_and_syncs_the_pool() {
	let harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	let view = harness.app().deploy(source("a")).await.unwrap();
	// The build ends, and the release's notice never arrives.
	harness.releases.set(
		"acme",
		&view.id,
		Release::Built {
			digest: "sha256:a".to_owned(),
			size_bytes: 1,
			entry: "dist/main.mjs".to_owned(),
		},
	);
	let releases = harness.app().releases().await.unwrap();
	assert_eq!(releases[0].status, "active");
	assert_eq!(harness.state().generation, 1);
	let last_pool = harness.engine.pools().pop().unwrap();
	assert_eq!(
		last_pool.deployment,
		Some(DeploymentConfig {
			source: BuildSource::Url {
				url: "http://store.test/sha256:a".to_owned(),
				sha256: "a".to_owned(),
			},
			entry: format!("/opt/agentos/pkgs/dynamic-app/{}/dist/main.mjs", view.id),
			version: 1,
			env: BTreeMap::new(),
			limits: DeploymentLimits {
				memory_mb: 512,
				v8_heap_mb: 128,
				cpu_millicores: 1000,
			},
		})
	);

	// A repeated notice does not activate again.
	harness.app().release_built(&view.id).await.unwrap();
	assert_eq!(harness.state().generation, 1);
}

#[tokio::test]
async fn the_twenty_first_release_drops_the_oldest_inactive_one() {
	let harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	let mut ids = Vec::new();
	for index in 0..MAX_RELEASES {
		ids.push(harness.deploy(&format!("r{index}"), true).await);
	}
	assert_eq!(harness.state().releases.len(), MAX_RELEASES);
	// Roll back to the oldest, so it is the active one.
	harness.app().activate(&ids[0]).await.unwrap();

	let newest = harness.app().deploy(source("one-more")).await.unwrap();
	let kept: Vec<String> = harness
		.state()
		.releases
		.iter()
		.map(|record| record.id.clone())
		.collect();
	assert_eq!(kept.len(), MAX_RELEASES);
	assert!(kept.contains(&ids[0]), "the active release stays");
	assert!(!kept.contains(&ids[1]), "the oldest inactive one goes");
	assert!(kept.contains(&ids[2]));
	assert_eq!(kept.last(), Some(&newest.id));
	assert!(harness
		.releases
		.calls()
		.contains(&format!("destroy acme {}", ids[1])));
}

#[tokio::test]
async fn activate_raises_the_generation_and_publishes_deployment_even_for_an_older_release() {
	let harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	let first = harness.deploy("first", true).await;
	let second = harness.deploy("second", true).await;
	assert_eq!(harness.state().generation, 2);
	assert_eq!(
		harness.state().active_release.as_deref(),
		Some(second.as_str())
	);

	let view = harness.app().activate(&first).await.unwrap();
	assert_eq!(view.status, "active");
	assert_eq!(
		harness.state().active_release.as_deref(),
		Some(first.as_str())
	);
	assert_eq!(harness.state().generation, 3);
	let rolled_back = harness.engine.pools().pop().unwrap().deployment.unwrap();
	assert_eq!(rolled_back.version, 3);
	assert_eq!(
		rolled_back.source,
		BuildSource::Url {
			url: "http://store.test/sha256:first".to_owned(),
			sha256: "first".to_owned(),
		}
	);
	assert_eq!(
		rolled_back.entry,
		format!("/opt/agentos/pkgs/dynamic-app/{first}/dist/main.mjs")
	);

	// Activating the release that already serves still bumps version on the pool.
	harness.app().activate(&first).await.unwrap();
	assert_eq!(harness.state().generation, 4);
	assert_eq!(
		harness
			.engine
			.pools()
			.pop()
			.unwrap()
			.deployment
			.unwrap()
			.version,
		4
	);

	// The same source deployed again is activated without a build and synced to the pool.
	let builds = harness.releases.calls().len();
	let view = harness.app().deploy(source("second")).await.unwrap();
	assert_eq!((view.id, view.status.as_str()), (second.clone(), "active"));
	assert_eq!(harness.releases.calls().len(), builds);
	assert_eq!(harness.state().generation, 5);
	let redeployed = harness.engine.pools().pop().unwrap().deployment.unwrap();
	assert_eq!(redeployed.version, 5);
	assert_eq!(
		redeployed.entry,
		format!("/opt/agentos/pkgs/dynamic-app/{second}/dist/main.mjs")
	);
}

#[tokio::test]
async fn promotion_adopts_the_digest_without_a_build_and_publishes_to_the_pool() {
	let harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	harness.releases.set(
		"acme-staging",
		"0123456789abcdef",
		Release::Built {
			digest: "sha256:staging".to_owned(),
			size_bytes: 99,
			entry: "dist/main.mjs".to_owned(),
		},
	);
	harness
		.releases
		.set("acme-staging", "fedcba9876543210", Release::Building);
	let from = |release: &str| Deploy {
		source: None,
		from: Some(DeployFrom {
			app: "acme-staging".to_owned(),
			release: release.to_owned(),
		}),
	};

	let view = harness
		.app()
		.deploy(from("0123456789abcdef"))
		.await
		.unwrap();
	assert_eq!(view.id, "0123456789abcdef");
	assert_eq!(view.status, "active");
	assert_eq!(view.size_bytes, Some(99));
	assert_eq!(
		harness.releases.calls(),
		["adopt acme 0123456789abcdef sha256:staging"]
	);
	assert_eq!(harness.state().generation, 1);
	let promoted = harness.engine.pools().pop().unwrap().deployment.unwrap();
	assert_eq!(promoted.version, 1);
	assert_eq!(
		promoted.source,
		BuildSource::Url {
			url: "http://store.test/sha256:staging".to_owned(),
			sha256: "staging".to_owned(),
		}
	);
	assert_eq!(
		promoted.entry,
		"/opt/agentos/pkgs/dynamic-app/0123456789abcdef/dist/main.mjs"
	);

	let error = harness
		.app()
		.deploy(from("fedcba9876543210"))
		.await
		.unwrap_err();
	assert_eq!(error_code(&error), "user.release_not_built");
	let error = harness
		.app()
		.deploy(from("0000000000000000"))
		.await
		.unwrap_err();
	assert_eq!(error_code(&error), "user.release_not_found");
	let error = harness.app().deploy(Deploy::default()).await.unwrap_err();
	assert_eq!(error_code(&error), "user.invalid_deploy");
}

#[tokio::test]
async fn a_changed_env_or_vm_updates_the_pool_deployment() {
	let harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	harness.deploy("a", true).await;
	assert_eq!(harness.state().generation, 1);
	// Pool put once on create, and once when release "a" became active.
	assert_eq!(harness.engine.pools().len(), 2);

	// Updating env bumps generation and publishes the new deployment to the pool.
	let app = harness.app().update(env(&[("A", "1")])).await.unwrap();
	assert_eq!(app.generation, 2);
	let pool = harness.engine.pools().pop().unwrap();
	let deployment = pool.deployment.unwrap();
	assert_eq!(deployment.version, 2);
	assert_eq!(deployment.env.get("A").map(String::as_str), Some("1"));
	assert_eq!(deployment.limits.v8_heap_mb, 128);
	assert_eq!(deployment.limits.memory_mb, 512);

	// Updating VM limits bumps generation and publishes updated limits.
	let app = harness
		.app()
		.update(ConfigInput {
			vm: Some(VmInput {
				memory_mb: Some(512),
				network: Some(Network::Allow),
			}),
			..ConfigInput::default()
		})
		.await
		.unwrap();
	assert_eq!(app.generation, 3);
	assert_eq!(app.config.env["A"], "1");
	assert_eq!(harness.engine.pools().len(), 4);
	let deployment = harness.engine.pools().pop().unwrap().deployment.unwrap();
	assert_eq!(deployment.version, 3);
	assert_eq!(deployment.limits.v8_heap_mb, 512);
	assert_eq!(deployment.limits.memory_mb, 896);
	assert_eq!(deployment.limits.cpu_millicores, 1000);

	// The same values again change nothing and do not put the pool again.
	let app = harness.app().update(env(&[("A", "1")])).await.unwrap();
	assert_eq!(app.generation, 3);
	assert_eq!(harness.engine.pools().len(), 4);
}

#[tokio::test]
async fn an_actor_token_grants_the_gateway_of_one_actor() {
	let harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	let input = |ttl_seconds| ActorTokenInput {
		actor: ActorRef {
			name: "chat".to_owned(),
			key: vec!["room-1".to_owned()],
		},
		ttl_seconds,
	};

	let token = harness.app().actor_token(input(None)).await.unwrap();
	assert_eq!(token.token, "token");
	assert_eq!(token.actor_id, "id-of-chat-room-1");
	assert_eq!(token.namespace, "dynamic-app-acme");
	assert_eq!(token.expires_at, 1_000_000 + 900_000);
	assert_eq!(
		harness.engine.tokens.lock().unwrap()[0],
		TokenRequest {
			namespace: "dynamic-app-acme".to_owned(),
			duration: 900,
			grants: vec![Grant::new(
				"actor_gateway",
				GrantTarget::Id("id-of-chat-room-1".to_owned()),
				&["read"]
			)],
		}
	);

	harness
		.app()
		.actor_token(input(Some(86_400)))
		.await
		.unwrap();
	for ttl in [0, 86_401] {
		let error = harness
			.app()
			.actor_token(input(Some(ttl)))
			.await
			.unwrap_err();
		assert_eq!(error_code(&error), "user.invalid_ttl");
	}
}

#[tokio::test]
async fn status_follows_the_active_release_and_engine_pool_nodes() {
	let harness = Harness::new();
	harness
		.app()
		.create(created_with(env(&[("LOG_LEVEL", "info")])))
		.await
		.unwrap();
	assert_eq!(harness.app().status().await.unwrap().state, "empty");

	let id = harness.deploy("a", true).await;
	let status = harness.app().status().await.unwrap();
	assert_eq!(status.state, "idle");
	assert_eq!(status.active_release.as_deref(), Some(id.as_str()));
	assert!(status.nodes.is_empty());

	// A node that is registered but not yet connected reports "starting".
	*harness.engine.disconnected.lock().unwrap() = vec!["vm-1".to_owned()];
	let status = harness.app().status().await.unwrap();
	assert_eq!(status.state, "starting");
	assert_eq!(status.nodes.len(), 1);
	assert_eq!(status.nodes[0].id, "vm-1");
	assert_eq!(status.nodes[0].state, NodeState::Booting);

	// Once connected, the app reports "running"; stopping nodes report "draining".
	*harness.engine.disconnected.lock().unwrap() = Vec::new();
	*harness.engine.connected.lock().unwrap() = vec!["vm-2".to_owned()];
	*harness.engine.stopping.lock().unwrap() = vec!["vm-1".to_owned()];
	let status = harness.app().status().await.unwrap();
	assert_eq!(status.state, "running");
	assert_eq!(
		status
			.nodes
			.iter()
			.map(|node| (node.id.as_str(), node.state))
			.collect::<Vec<_>>(),
		[("vm-2", NodeState::Ready), ("vm-1", NodeState::Draining)]
	);
}

#[tokio::test]
async fn delete_removes_the_releases_and_the_namespace() {
	let harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	let id = harness.deploy("a", true).await;

	harness.app().delete().await.unwrap();
	assert!(harness
		.releases
		.calls()
		.contains(&format!("destroy acme {id}")));
	assert_eq!(
		harness.engine.calls().last().unwrap(),
		"delete_namespace dynamic-app-acme"
	);
	assert_eq!(
		error_code(&harness.app().get().unwrap_err()),
		"user.app_not_found"
	);
}

#[tokio::test]
async fn a_delete_that_failed_is_finished_by_calling_it_again() {
	let harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	let id = harness.deploy("a", true).await;

	// Asked once before the app's releases are destroyed, and once after.
	*harness.engine.delete_refusals.lock().unwrap() = 2;
	assert!(harness.app().delete().await.is_err());
	// The app is neither there nor gone, and only `delete` takes it further.
	assert!(harness.state().deleting);
	for error in [
		harness.app().get().unwrap_err(),
		harness.app().status().await.unwrap_err(),
		harness
			.app()
			.update(ConfigInput::default())
			.await
			.unwrap_err(),
		harness.app().activate(&id).await.unwrap_err(),
		harness.app().deploy(source("b")).await.unwrap_err(),
	] {
		assert_eq!(error_code(&error), "user.app_deleting");
	}
	let error = harness
		.app()
		.create(CreateInput::default())
		.await
		.unwrap_err();
	assert_eq!(error_code(&error), "user.app_exists");

	harness.app().delete().await.unwrap();
	assert_eq!(
		harness.engine.calls().last().unwrap(),
		"delete_namespace dynamic-app-acme"
	);
	assert_eq!(harness.state(), AppState::default());
	assert_eq!(
		error_code(&harness.app().delete().await.unwrap_err()),
		"user.app_not_found"
	);
}

#[test]
fn actions_decode_from_the_arguments_clients_send() {
	fn decode<T: serde::de::DeserializeOwned>(args: Value) -> T {
		rivetkit::action::decode_positional(&rivetkit::action::encode_positional(&args).unwrap())
			.unwrap()
	}

	// An empty config is not an empty `env`: an update with it changes nothing.
	let create: Create = decode(json!([{}]));
	assert_eq!(create.0, CreateInput::default());
	let create: Create = decode(json!([{
		"experimentalForkFrom": { "namespace": "production", "pool": "workers" },
	}]));
	assert_eq!(create.0, fork_of("production", Some("workers")));
	let update: Update = decode(json!([{ "env": { "A": "1" } }]));
	assert_eq!(update.0.env.unwrap()["A"], "1");
	let update: Update = decode(json!([{
		"env": { "A": "1" },
		"vm": { "network": "allow" },
	}]));
	assert_eq!(update.0.vm.unwrap().network, Some(Network::Allow));

	let deploy: Deploy = decode(json!([{ "source": { "index.ts": "export {}" } }]));
	assert!(deploy.source.unwrap().contains_key("index.ts"));
	let deploy: Deploy = decode(json!([{ "from": { "app": "a", "release": "r" } }]));
	assert_eq!(deploy.from.unwrap().release, "r");

	let activate: Activate = decode(json!([{ "id": "r" }]));
	assert_eq!(activate.id, "r");
	let token: ActorTokenInput = decode(json!([{
		"actor": { "name": "chat", "key": ["room-1"] },
		"ttlSeconds": 60,
	}]));
	assert_eq!(token.ttl_seconds, Some(60));
	let built: ReleaseBuilt = decode(json!([{ "releaseId": "r" }]));
	assert_eq!(built.release_id, "r");
	decode::<Get>(json!([{}]));
	decode::<Status>(json!([{}]));
}
