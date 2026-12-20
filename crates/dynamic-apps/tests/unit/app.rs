use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;

use serde_json::Value;

use super::*;
use crate::engine::PoolNode;

pub(crate) fn error_code(error: &anyhow::Error) -> String {
	let error = rivet_error::RivetError::extract(error);
	format!("{}.{}", error.group(), error.code())
}

/// An Engine that records what it was asked.
#[derive(Default)]
pub(crate) struct StubEngine {
	pub(crate) calls: Mutex<Vec<String>>,
	pub(crate) pools: Mutex<Vec<PoolConfig>>,
	pub(crate) tokens: Mutex<Vec<TokenRequest>>,
	/// The keys the Engine lists as connected nodes.
	pub(crate) connected: Mutex<Vec<String>>,
	/// The keys the Engine still lists, of nodes that lost their connection.
	pub(crate) disconnected: Mutex<Vec<String>>,
	/// How many more times the Engine refuses to delete a namespace, as it
	/// does while a node of it is connected.
	pub(crate) delete_refusals: Mutex<u32>,
	/// The names that belong to namespaces that are gone.
	pub(crate) taken: Mutex<Vec<String>>,
	/// Whether the namespace has a live fork.
	pub(crate) forked: Mutex<bool>,
}

impl StubEngine {
	fn called(&self, call: impl Into<String>) {
		self.calls.lock().unwrap().push(call.into());
	}

	pub(crate) fn calls(&self) -> Vec<String> {
		self.calls.lock().unwrap().clone()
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
		let listed = |keys: &Mutex<Vec<String>>, connected: bool| {
			keys.lock()
				.unwrap()
				.iter()
				.map(|key| PoolNode {
					key: key.clone(),
					connected,
					stopping: false,
				})
				.collect::<Vec<_>>()
		};
		Ok([
			listed(&self.connected, true),
			listed(&self.disconnected, false),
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
pub(crate) struct StubReleases {
	pub(crate) calls: Mutex<Vec<String>>,
	pub(crate) releases: Mutex<BTreeMap<(String, String), Release>>,
}

impl StubReleases {
	pub(crate) fn set(&self, app_id: &str, release_id: &str, release: Release) {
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
		self.set(app_id, release_id, Release::Building);
		Ok(Release::Building)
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
		let release = Release::Built {
			digest: digest.to_owned(),
			size_bytes,
			entry: entry.to_owned(),
		};
		self.set(app_id, release_id, release.clone());
		Ok(release)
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

/// One call to a VM actor.
#[derive(Debug, Clone)]
pub(crate) struct VmCall {
	pub(crate) key: Vec<String>,
	/// The config the VM is created with when it does not exist.
	pub(crate) config: Option<Value>,
	pub(crate) action: String,
	pub(crate) input: Value,
}

/// VMs that record every call and answer each from `answer`.
pub(crate) struct StubVms {
	pub(crate) calls: Mutex<Vec<VmCall>>,
	#[allow(clippy::type_complexity)]
	pub(crate) answer: Box<dyn Fn(&VmCall) -> Result<Value> + Send + Sync>,
}

impl Default for StubVms {
	fn default() -> Self {
		Self::new(|_| Ok(json!({})))
	}
}

impl StubVms {
	pub(crate) fn new(answer: impl Fn(&VmCall) -> Result<Value> + Send + Sync + 'static) -> Self {
		Self {
			calls: Mutex::new(Vec::new()),
			answer: Box::new(answer),
		}
	}

	pub(crate) fn calls(&self) -> Vec<VmCall> {
		self.calls.lock().unwrap().clone()
	}
}

#[async_trait]
impl Vms for StubVms {
	async fn call(
		&self,
		key: &[String],
		config: Option<&Value>,
		action: &str,
		input: Value,
	) -> Result<Value> {
		let call = VmCall {
			key: key.to_vec(),
			config: config.cloned(),
			action: action.to_owned(),
			input,
		};
		let answer = (self.answer)(&call);
		self.calls.lock().unwrap().push(call);
		answer
	}
}

pub(crate) struct MemStore(pub(crate) Mutex<AppState>);

impl Store for MemStore {
	fn get(&self) -> AppState {
		self.0.lock().unwrap().clone()
	}

	fn change(&self, change: &mut dyn FnMut(&mut AppState)) {
		change(&mut self.0.lock().unwrap());
	}
}

/// One app with stubs for everything it calls and a clock the test moves.
pub(crate) struct Harness {
	pub(crate) engine: Arc<StubEngine>,
	pub(crate) releases: Arc<StubReleases>,
	pub(crate) vms: Arc<StubVms>,
	pub(crate) clock: Arc<AtomicI64>,
	/// How often the app waited, which moves the clock by the wait.
	pub(crate) pauses: Arc<AtomicI64>,
	/// Called after each wait with how many there have been.
	pub(crate) on_pause: OnPause,
	pub(crate) deps: Deps,
	pub(crate) store: Arc<MemStore>,
	change: tokio::sync::Mutex<()>,
	stepping: tokio::sync::Mutex<()>,
	scaling: tokio::sync::Mutex<i64>,
}

pub(crate) type OnPause = Arc<Mutex<Option<Box<dyn Fn(i64) + Send + Sync>>>>;

impl Harness {
	pub(crate) fn new() -> Self {
		Self::with_vms(StubVms::default())
	}

	pub(crate) fn with_vms(vms: StubVms) -> Self {
		let engine = Arc::new(StubEngine::default());
		let releases = Arc::new(StubReleases::default());
		let vms = Arc::new(vms);
		let clock = Arc::new(AtomicI64::new(1_000_000));
		let now = clock.clone();
		let pauses = Arc::new(AtomicI64::new(0));
		let on_pause = OnPause::default();
		let (paused_clock, paused, after_pause) = (clock.clone(), pauses.clone(), on_pause.clone());
		Self {
			deps: Deps {
				engine: engine.clone(),
				vms: vms.clone(),
				releases: releases.clone(),
				services_url: "http://services.test/".to_owned(),
				engine_endpoint: "http://engine.test:6420".to_owned(),
				release_url: Arc::new(|digest| Ok(format!("http://store.test/{digest}"))),
				node_idle_exit_ms: 60_000,
				node_replace_age_ms: crate::DEFAULT_NODE_REPLACE_AGE_MS as i64,
				http: Some(AppHttp::parse("https://apps.test").unwrap()),
				fork_namespaces: Vec::new(),
				preview_ttl_ms: 1_000,
				now_ms: Arc::new(move || now.load(Ordering::SeqCst)),
				pause: Arc::new(move |ms| {
					paused_clock.fetch_add(ms, Ordering::SeqCst);
					let count = paused.fetch_add(1, Ordering::SeqCst) + 1;
					if let Some(after_pause) = after_pause.lock().unwrap().as_ref() {
						after_pause(count);
					}
					// Other requests of the test get their turn, as they do
					// while a real wait lasts.
					Box::pin(tokio::task::yield_now())
				}),
			},
			engine,
			releases,
			vms,
			clock,
			pauses,
			on_pause,
			store: Arc::new(MemStore(Mutex::new(AppState::default()))),
			change: tokio::sync::Mutex::new(()),
			stepping: tokio::sync::Mutex::new(()),
			scaling: tokio::sync::Mutex::new(0),
		}
	}

	pub(crate) fn app(&self) -> App<'_> {
		App {
			app_id: "acme",
			deps: &self.deps,
			store: &*self.store,
			change: &self.change,
			stepping: &self.stepping,
			scaling: &self.scaling,
		}
	}

	pub(crate) fn state(&self) -> AppState {
		self.store.get()
	}

	/// Deploys a source that differs by `name`, ends its build as `built`
	/// says, and returns the release's id.
	pub(crate) async fn deploy(&self, name: &str, built: bool) -> String {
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
async fn a_changed_domain_reaches_an_existing_app_at_its_next_step() {
	let mut harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	assert_eq!(harness.engine.pools.lock().unwrap().len(), 1);
	// A step with the settings the pool was put with puts nothing.
	harness.app().step().await;
	assert_eq!(harness.engine.pools.lock().unwrap().len(), 1);

	// Services starts again with another domain. The app's next step puts
	// the pool again, once.
	harness.deps.http = Some(AppHttp::parse("https://other.test").unwrap());
	harness.app().step().await;
	harness.app().step().await;
	let pools = harness.engine.pools.lock().unwrap().clone();
	assert_eq!(pools.len(), 2);
	assert_eq!(pools[1].hostnames, Some(vec!["acme.other.test".to_owned()]));
	assert_eq!(harness.state().pool.as_ref(), Some(&pools[1]));

	// An app that is being deleted is left alone.
	harness.deps.http = None;
	harness.store.change(&mut |state| state.deleting = true);
	harness.app().step().await;
	assert_eq!(harness.engine.pools.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn without_a_domain_an_app_has_no_url_and_its_pool_no_hostname() {
	let mut harness = Harness::new();
	harness.deps.http = None;
	let app = harness.app().create(CreateInput::default()).await.unwrap();
	assert_eq!(app.url, None);
	assert_eq!(harness.engine.pools.lock().unwrap()[0].hostnames, None);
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
	assert!(harness.vms.calls().is_empty());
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
	let pool = harness.engine.pools.lock().unwrap()[0].clone();
	assert!(pool.drain_on_version_upgrade);
	// Longer than a scale-up request waits for its node, shorter than an
	// actor's caller waits.
	assert_eq!(pool.scale_up.timeout_ms, 35_000);
	assert_eq!(pool.hostnames, Some(vec!["acme.apps.test".to_owned()]));
	assert_eq!(app.url.as_deref(), Some("https://acme.apps.test"));
	assert_eq!(app.namespace, "dynamic-app-acme");
	let key = harness.state().scale_up_key;
	assert_eq!(key.len(), 64);
	assert_eq!(
		pool.scale_up.url,
		format!("http://services.test/dynamic-apps/v1/apps/acme/scale-up?key={key}")
	);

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
async fn a_failed_build_leaves_the_active_release_alone() {
	let harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	let good = harness.deploy("good", true).await;
	let before = harness.state();
	assert_eq!(before.active_release.as_deref(), Some(good.as_str()));
	assert_eq!(before.generation, 1);

	let bad = harness.deploy("bad", false).await;
	let after = harness.state();
	assert_eq!(after.active_release, before.active_release);
	assert_eq!(after.generation, before.generation);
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
async fn a_lost_build_notice_is_found_by_asking() {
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
async fn activate_raises_the_generation_even_for_an_older_release() {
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

	// Activating the release that already serves still replaces the nodes.
	harness.app().activate(&first).await.unwrap();
	assert_eq!(harness.state().generation, 4);

	// The same source deployed again is activated without a build.
	let builds = harness.releases.calls().len();
	let view = harness.app().deploy(source("second")).await.unwrap();
	assert_eq!((view.id, view.status.as_str()), (second, "active"));
	assert_eq!(harness.releases.calls().len(), builds);
	assert_eq!(harness.state().generation, 5);
}

#[tokio::test]
async fn promotion_adopts_the_digest_without_a_build() {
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
async fn a_changed_env_or_vm_swaps_the_node_and_leaves_the_pool() {
	let harness = Harness::new();
	harness.app().create(CreateInput::default()).await.unwrap();
	harness.deploy("a", true).await;
	assert_eq!(harness.state().generation, 1);

	// A connected node keeps the env and memory it started with, so the
	// node is replaced. The pool is put once, by `create`.
	let app = harness.app().update(env(&[("A", "1")])).await.unwrap();
	assert_eq!(app.generation, 2);
	let app = harness
		.app()
		.update(ConfigInput {
			vm: Some(VmInput {
				memory_mb: None,
				network: Some(Network::Allow),
			}),
			..ConfigInput::default()
		})
		.await
		.unwrap();
	assert_eq!(app.generation, 3);
	assert_eq!(app.config.env["A"], "1");
	assert_eq!(harness.engine.pools.lock().unwrap().len(), 1);

	// The same values again change nothing.
	let app = harness.app().update(env(&[("A", "1")])).await.unwrap();
	assert_eq!(app.generation, 3);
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
async fn status_follows_the_active_release() {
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

	// Asked once before the app is stopped, and once after.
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
