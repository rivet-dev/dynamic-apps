use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use futures_util::stream;
use tower::ServiceExt;

use super::*;
use crate::app::tests::StubEngine;
use crate::app::{Network, VmConfig};
use crate::StatelessResponse;

/// Apps that answer every `resolve` the same way and record what they are asked.
struct StubApps {
	resolved: Mutex<Result<Resolved, &'static str>>,
	resolves: AtomicUsize,
	scale_ups: Mutex<Vec<(String, ScaleUp)>>,
}

#[async_trait]
impl Apps for StubApps {
	async fn resolve(&self, _app_id: &str, token: &str) -> Result<Resolved, AppsError> {
		self.resolves.fetch_add(1, Ordering::SeqCst);
		if token == "not-allowed" {
			return Err(AppsError::Refused);
		}
		match &*self.resolved.lock().unwrap() {
			Ok(resolved) => Ok(resolved.clone()),
			Err(_) => Err(AppsError::NotFound),
		}
	}

	async fn scale_up(&self, app_id: &str, input: ScaleUp) -> Result<(), AppsError> {
		if input.key != "right-key" {
			return Err(AppsError::Refused);
		}
		self.scale_ups
			.lock()
			.unwrap()
			.push((app_id.to_owned(), input));
		match app_id {
			"deleting" => Err(AppsError::NotFound),
			"no-node" => Err(AppsError::NoNode(
				"the node did not connect within 30000 ms".to_owned(),
			)),
			_ => Ok(()),
		}
	}
}

/// A VM that answers every request with the same response.
#[derive(Default)]
struct StubStateless {
	requests: Mutex<Vec<(Value, StatelessRequest)>>,
	fails: bool,
}

#[async_trait]
impl StatelessHttp for StubStateless {
	async fn fetch(&self, spec: &Value, request: StatelessRequest) -> Result<StatelessResponse> {
		self.requests.lock().unwrap().push((spec.clone(), request));
		if self.fails {
			anyhow::bail!("the app opened no port");
		}
		Ok(StatelessResponse {
			status: 201,
			headers: vec![
				("content-type".to_owned(), "text/plain".to_owned()),
				("x-app".to_owned(), "1".to_owned()),
				("transfer-encoding".to_owned(), "chunked".to_owned()),
			],
			body: stream::iter([Ok(b"hello ".to_vec()), Ok(b"world".to_vec())]).boxed(),
		})
	}
}

struct Fixture {
	apps: Arc<StubApps>,
	engine: Arc<StubEngine>,
	stateless: Arc<StubStateless>,
	clock: Arc<AtomicI64>,
	router: Router,
}

fn fixture_with(stateless: StubStateless) -> Fixture {
	let apps = Arc::new(StubApps {
		resolved: Mutex::new(Ok(Resolved {
			release: "0123456789abcdef".to_owned(),
			digest: "sha256:aa".to_owned(),
			entry: "dist/main.mjs".to_owned(),
			env: BTreeMap::from([("LOG_LEVEL".to_owned(), "info".to_owned())]),
			vm: VmConfig {
				memory_mb: 128,
				network: Network::Deny,
			},
			generation: 3,
		})),
		resolves: AtomicUsize::new(0),
		scale_ups: Mutex::new(Vec::new()),
	});
	let engine = Arc::new(StubEngine::default());
	let stateless = Arc::new(stateless);
	let clock = Arc::new(AtomicI64::new(1_000_000));
	let now = clock.clone();
	let router = router(Arc::new(Routes {
		apps: apps.clone(),
		engine: engine.clone(),
		stateless: stateless.clone(),
		engine_endpoint: "http://engine.test:6420".to_owned(),
		release_url: Arc::new(|digest| Ok(format!("http://store.test/{digest}"))),
		now_ms: Arc::new(move || now.load(Ordering::SeqCst)),
		resolved: Default::default(),
		tokens: Default::default(),
	}));
	Fixture {
		apps,
		engine,
		stateless,
		clock,
		router,
	}
}

fn fixture() -> Fixture {
	fixture_with(StubStateless::default())
}

fn request(method: &str, uri: &str, token: Option<&str>, body: impl Into<Body>) -> Request {
	let mut request = Request::builder().method(method).uri(uri);
	if let Some(token) = token {
		request = request.header("authorization", format!("Bearer {token}"));
	}
	request.body(body.into()).unwrap()
}

impl Fixture {
	async fn send(&self, request: Request) -> (StatusCode, HeaderMap, String) {
		let response = self.router.clone().oneshot(request).await.unwrap();
		let (parts, body) = response.into_parts();
		let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
		(
			parts.status,
			parts.headers,
			String::from_utf8(body.to_vec()).unwrap(),
		)
	}

	async fn get(&self, uri: &str, token: Option<&str>) -> StatusCode {
		self.send(request("GET", uri, token, Body::empty())).await.0
	}

	fn resolves(&self) -> usize {
		self.apps.resolves.load(Ordering::SeqCst)
	}
}

#[tokio::test]
async fn a_request_without_a_token_is_401() {
	let fixture = fixture();
	assert_eq!(
		fixture.get("/apps/acme/fetch/", None).await,
		StatusCode::UNAUTHORIZED
	);
	let basic = Request::builder()
		.uri("/apps/acme/fetch/")
		.header("authorization", "Basic abc")
		.body(Body::empty())
		.unwrap();
	assert_eq!(fixture.send(basic).await.0, StatusCode::UNAUTHORIZED);
	// Neither reached the app or a VM.
	assert_eq!(fixture.resolves(), 0);

	// A token the Engine does not let call the app is refused the same way.
	assert_eq!(
		fixture.get("/apps/acme/fetch/", Some("not-allowed")).await,
		StatusCode::UNAUTHORIZED
	);
	assert!(fixture.stateless.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_resolve_result_is_reused_for_five_seconds() {
	let fixture = fixture();
	for _ in 0..3 {
		assert_eq!(
			fixture.get("/apps/acme/fetch/", Some("t1")).await,
			StatusCode::CREATED
		);
	}
	assert_eq!(fixture.resolves(), 1);
	fixture.clock.fetch_add(4_999, Ordering::SeqCst);
	fixture.get("/apps/acme/fetch/", Some("t1")).await;
	assert_eq!(fixture.resolves(), 1);

	// Another caller and another app are asked about separately.
	fixture.get("/apps/acme/fetch/", Some("t2")).await;
	fixture.get("/apps/other/fetch/", Some("t1")).await;
	assert_eq!(fixture.resolves(), 3);

	fixture.clock.fetch_add(1, Ordering::SeqCst);
	fixture.get("/apps/acme/fetch/", Some("t1")).await;
	assert_eq!(fixture.resolves(), 4);

	// One release of one app runs with one token, so it is one VM.
	assert_eq!(fixture.engine.tokens.lock().unwrap().len(), 2);
	let requests = fixture.stateless.requests.lock().unwrap();
	assert_eq!(requests[0].0, requests[4].0);
	assert_eq!(
		fixture.engine.tokens.lock().unwrap()[0],
		TokenRequest {
			namespace: "dynamic-app-acme".to_owned(),
			duration: 86_400,
			grants: vec![
				Grant::new("actor", GrantTarget::Any, &["create", "list", "read"]),
				Grant::new("actor_gateway", GrantTarget::Any, &["create", "read"]),
			],
		}
	);
}

#[tokio::test]
async fn the_prefix_is_stripped_and_the_query_kept() {
	let fixture = fixture();
	let post = Request::builder()
		.method("POST")
		.uri("/apps/acme/fetch/api/items?page=2&q=a%20b")
		.header("authorization", "Bearer t1")
		.header("content-type", "application/json")
		.header("x-trace", "t-1")
		.header("host", "services.test")
		.body(Body::from(r#"{"name":"x"}"#))
		.unwrap();
	let (status, headers, body) = fixture.send(post).await;
	// The app's answer comes back as it is.
	assert_eq!(status, StatusCode::CREATED);
	assert_eq!(headers["content-type"], "text/plain");
	assert_eq!(headers["x-app"], "1");
	assert_eq!(body, "hello world");

	for (uri, path) in [
		("/apps/acme/fetch", "/"),
		("/apps/acme/fetch/", "/"),
		("/apps/acme/fetch/fetch/x", "/fetch/x"),
		("/apps/acme/fetch?a=1", "/?a=1"),
	] {
		fixture.get(uri, Some("t1")).await;
		let requests = fixture.stateless.requests.lock().unwrap();
		assert_eq!(requests.last().unwrap().1.path, path, "{uri}");
	}

	let requests = fixture.stateless.requests.lock().unwrap();
	let (spec, sent) = &requests[0];
	assert_eq!(
		*sent,
		StatelessRequest {
			method: "POST".to_owned(),
			path: "/api/items?page=2&q=a%20b".to_owned(),
			// The caller's token stays with Rivet.
			headers: vec![
				("content-type".to_owned(), "application/json".to_owned()),
				("x-trace".to_owned(), "t-1".to_owned()),
			],
			body: br#"{"name":"x"}"#.to_vec(),
		}
	);
	assert_eq!(
		*spec,
		json!({
			"config": {
				"limits": { "jsRuntime": { "v8HeapLimitMb": 128, "cpuTimeLimitMs": 0 } },
				"permissions": { "network": "deny" },
				"networkExemptEndpoint": { "host": "engine.test", "port": 6420 },
				"software": [{
					"url": "http://store.test/sha256:aa",
					"digest": "sha256:aa",
				}],
				"logSink": {
					"actor": { "name": "dynamicApps.logs", "key": ["acme"] },
					"action": "append",
					"labels": { "app": "acme", "source": "http", "release": "0123456789abcdef" },
				},
			},
			"command": "node",
			"args": ["/opt/agentos/pkgs/dynamic-app/0123456789abcdef/dist/main.mjs"],
			"env": {
				"LOG_LEVEL": "info",
				"PORT": "3000",
				"RIVETKIT_RUNTIME": "wasm",
				"RIVET_ENDPOINT": "http://engine.test:6420",
				"RIVET_NAMESPACE": "dynamic-app-acme",
				"RIVET_RUN_ENVOY": "0",
				"RIVET_TOKEN": "token",
			},
			"port": 3000,
		})
	);
}

#[tokio::test]
async fn a_body_over_the_cap_is_413() {
	let fixture = fixture();
	let fits = request(
		"POST",
		"/apps/acme/fetch/upload",
		Some("t1"),
		vec![b'x'; MAX_BODY_BYTES],
	);
	assert_eq!(fixture.send(fits).await.0, StatusCode::CREATED);
	let over = request(
		"POST",
		"/apps/acme/fetch/upload",
		Some("t1"),
		vec![b'x'; MAX_BODY_BYTES + 1],
	);
	assert_eq!(fixture.send(over).await.0, StatusCode::PAYLOAD_TOO_LARGE);
	assert_eq!(fixture.stateless.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_app_with_no_active_release_is_404() {
	let fixture = fixture();
	*fixture.apps.resolved.lock().unwrap() = Err("no active release");
	let (status, _, body) = fixture
		.send(request(
			"GET",
			"/apps/acme/fetch/",
			Some("t1"),
			Body::empty(),
		))
		.await;
	assert_eq!(status, StatusCode::NOT_FOUND);
	assert!(body.contains("no_active_release"));
	// A miss is not kept: the next request asks again.
	fixture.get("/apps/acme/fetch/", Some("t1")).await;
	assert_eq!(fixture.resolves(), 2);
	// An id no app can have is not asked about at all.
	assert_eq!(
		fixture.get("/apps/Not_An_Id/fetch/", Some("t1")).await,
		StatusCode::NOT_FOUND
	);
	assert_eq!(fixture.resolves(), 2);
}

#[tokio::test]
async fn an_app_that_opens_no_port_is_502() {
	let fixture = fixture_with(StubStateless {
		fails: true,
		..StubStateless::default()
	});
	assert_eq!(
		fixture.get("/apps/acme/fetch/", Some("t1")).await,
		StatusCode::BAD_GATEWAY
	);
}

#[tokio::test]
async fn the_scale_up_route_forwards_the_key_and_answers_as_the_app_does() {
	let fixture = fixture();
	// What the Engine posts when an actor finds no node. It has no `reason`,
	// so the route passes on only the key in the URL, which names the app.
	let body = r#"{"namespace":"dynamic-app-acme","pool":"default","actor_name":"counter","actor_id":"d97pbq1nyqxw1w5qdwz0iirbqiblh2"}"#;
	let post = |app_id: &str, key: &str| {
		Request::builder()
			.method("POST")
			.uri(format!("/apps/{app_id}/scale-up?key={key}"))
			.header("content-type", "application/json")
			.body(Body::from(body))
			.unwrap()
	};

	// The answer comes when the app's actor says the node has connected.
	let (status, _, answer) = fixture.send(post("acme", "right-key")).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(answer, "");
	let scale_ups = fixture.apps.scale_ups.lock().unwrap().clone();
	assert_eq!(scale_ups.len(), 1);
	let (app_id, input) = &scale_ups[0];
	assert_eq!(app_id, "acme");
	assert_eq!(
		serde_json::to_value(input).unwrap(),
		json!({ "key": "right-key" })
	);

	// A wrong key is refused by the app, and a missing one by the route.
	for key in ["wrong", ""] {
		assert_eq!(
			fixture.send(post("acme", key)).await.0,
			StatusCode::FORBIDDEN
		);
	}
	assert_eq!(fixture.apps.scale_ups.lock().unwrap().len(), 1);
	// An app that is being deleted is gone for the Engine too.
	assert_eq!(
		fixture.send(post("deleting", "right-key")).await.0,
		StatusCode::NOT_FOUND
	);
	// A node that did not come up is told to the Engine, which looks for a
	// node again all the same.
	let (status, _, answer) = fixture.send(post("no-node", "right-key")).await;
	assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
	assert_eq!(
		serde_json::from_str::<Value>(&answer).unwrap(),
		json!({
			"code": "node_unavailable",
			"message": "the node did not connect within 30000 ms",
		})
	);
	// The route takes only POST.
	assert_eq!(
		fixture.get("/apps/acme/scale-up?key=right-key", None).await,
		StatusCode::METHOD_NOT_ALLOWED
	);
}

#[tokio::test]
async fn the_scale_up_route_passes_a_load_request_on() {
	let fixture = fixture();
	let post = |key: &str, body: &str| {
		Request::builder()
			.method("POST")
			.uri(format!("/apps/acme/scale-up?key={key}"))
			.header("content-type", "application/json")
			.body(Body::from(body.to_owned()))
			.unwrap()
	};
	// What the Engine posts when a start brings a node to the pool's hint.
	let load = r#"{"namespace":"dynamic-app-acme","pool":"default","actor_name":"counter","actor_id":"d97pbq1nyqxw1w5qdwz0iirbqiblh2","reason":"load","node":"9a3e24f5-01a0-4b6c-988d-de5d6c80f10b","actor_count":900}"#;

	let (status, _, answer) = fixture.send(post("right-key", load)).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(answer, "");
	// The app's actor is told which node asks.
	let scale_ups = fixture.apps.scale_ups.lock().unwrap().clone();
	assert_eq!(scale_ups.len(), 1);
	assert_eq!(
		serde_json::to_value(&scale_ups[0].1).unwrap(),
		json!({ "key": "right-key", "load": "9a3e24f5-01a0-4b6c-988d-de5d6c80f10b" })
	);

	// A load request with a wrong key is refused, like any other.
	for key in ["wrong", ""] {
		assert_eq!(fixture.send(post(key, load)).await.0, StatusCode::FORBIDDEN);
	}
	assert_eq!(fixture.apps.scale_ups.lock().unwrap().len(), 1);

	// Any other reason, and a body that is not JSON, is a request for an
	// actor that found no node.
	for body in [r#"{"reason":"other","node":"n"}"#, "not json", ""] {
		assert_eq!(
			fixture.send(post("right-key", body)).await.0,
			StatusCode::OK
		);
		let last = fixture.apps.scale_ups.lock().unwrap().pop().unwrap().1;
		assert_eq!(last.load, None);
	}
}

#[test]
fn a_failed_call_is_told_apart_by_its_code() {
	let error = |text: &str| apps_error(anyhow::anyhow!("{text}"));
	assert!(matches!(
		error(
			"action failed (user/no_active_release): app acme has no active release, metadata=None"
		),
		AppsError::NotFound
	));
	assert!(matches!(
		error("action failed (actor/not_found): The actor does not exist., metadata=None"),
		AppsError::NotFound
	));
	assert!(matches!(
		error("action failed (user/app_deleting): app acme is being deleted, metadata=None"),
		AppsError::NotFound
	));
	// `delete` has finished and the app's actor is on its way out.
	assert!(matches!(
		error("action failed (actor/destroying): An internal error occurred, metadata=None"),
		AppsError::NotFound
	));
	assert!(matches!(
		error("action failed (user/forbidden): the scale-up key is wrong, metadata=None"),
		AppsError::Refused
	));
	let AppsError::NoNode(reason) = error(
		"action failed (user/node_unavailable): the node did not connect within 30000 ms, metadata=None",
	) else {
		panic!("a node that did not come up is told apart");
	};
	assert_eq!(reason, "the node did not connect within 30000 ms");
	assert!(matches!(
		error("action failed: 403 Forbidden"),
		AppsError::Refused
	));
	assert!(matches!(error("connection refused"), AppsError::Failed(_)));
}
