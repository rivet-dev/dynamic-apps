use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method as HttpMethod, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::Router;

use super::*;

/// What the stub Engine received, in order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Received {
	pub(crate) method: String,
	pub(crate) path: String,
	pub(crate) authorization: Option<String>,
	pub(crate) body: Value,
}

type Answer = Arc<dyn Fn(&Received) -> (u16, Value) + Send + Sync>;

/// A local HTTP server that records every request and answers with `answer`.
pub(crate) struct StubEngine {
	pub(crate) url: String,
	received: Arc<Mutex<Vec<Received>>>,
}

impl StubEngine {
	pub(crate) async fn start(
		answer: impl Fn(&Received) -> (u16, Value) + Send + Sync + 'static,
	) -> Self {
		let received = Arc::new(Mutex::new(Vec::new()));
		let answer: Answer = Arc::new(answer);
		let app = Router::new()
			.fallback(handle)
			.with_state((Arc::clone(&received), answer));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url = format!("http://{}", listener.local_addr().unwrap());
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		Self { url, received }
	}

	pub(crate) fn received(&self) -> Vec<Received> {
		self.received.lock().unwrap().clone()
	}

	fn client(&self) -> EngineClient {
		EngineClient::new(&self.url, "management-token")
	}
}

async fn handle(
	State((received, answer)): State<(Arc<Mutex<Vec<Received>>>, Answer)>,
	method: HttpMethod,
	uri: Uri,
	headers: HeaderMap,
	body: Bytes,
) -> impl IntoResponse {
	let request = Received {
		method: method.to_string(),
		path: uri.path_and_query().unwrap().to_string(),
		authorization: headers
			.get("authorization")
			.map(|value| value.to_str().unwrap().to_owned()),
		body: serde_json::from_slice(&body).unwrap_or(Value::Null),
	};
	let (status, body) = answer(&request);
	received.lock().unwrap().push(request);
	(StatusCode::from_u16(status).unwrap(), axum::Json(body))
}

fn pool_config() -> PoolConfig {
	PoolConfig {
		supervisor: "gantry-default".to_owned(),
		drain_on_version_upgrade: true,
		hostnames: Some(vec!["acme.apps.test".to_owned()]),
		deployment: Some(DeploymentConfig {
			source: BuildSource::Url {
				url: "https://storage.example/8fa31c.aospkg".to_owned(),
				sha256: "8fa31c9e".to_owned(),
			},
			entry: "/opt/agentos/pkgs/dynamic-app/0123456789abcdef/dist/main.mjs".to_owned(),
			version: 4,
			env: BTreeMap::from([("API_BASE".to_owned(), "https://api.example.com".to_owned())]),
			limits: DeploymentLimits {
				memory_mb: 512,
				v8_heap_mb: 128,
				cpu_millicores: 1000,
			},
		}),
	}
}

#[tokio::test]
async fn the_engine_client_sends_the_pool_body_the_engine_expects() {
	let engine = StubEngine::start(|_| (200, json!({ "pool": {} }))).await;
	engine
		.client()
		.put_pool("dynamic-app-acme", "default", &pool_config())
		.await
		.unwrap();

	assert_eq!(
		engine.received(),
		[Received {
			method: "PUT".into(),
			path: "/pools/default?namespace=dynamic-app-acme".into(),
			authorization: Some("Bearer management-token".into()),
			body: json!({
				"supervisor": "gantry-default",
				"drain_on_version_upgrade": true,
				"hostnames": ["acme.apps.test"],
				"deployment": {
					"source": {
						"type": "url",
						"url": "https://storage.example/8fa31c.aospkg",
						"sha256": "8fa31c9e",
					},
					"entry": "/opt/agentos/pkgs/dynamic-app/0123456789abcdef/dist/main.mjs",
					"version": 4,
					"env": { "API_BASE": "https://api.example.com" },
					"limits": {
						"memory_mb": 512,
						"v8_heap_mb": 128,
						"cpu_millicores": 1000,
					},
				},
			}),
		}]
	);
}

#[tokio::test]
async fn a_pool_without_an_active_release_omits_deployment() {
	let engine = StubEngine::start(|_| (200, json!({ "pool": {} }))).await;
	let pool = PoolConfig {
		supervisor: "gantry-default".to_owned(),
		drain_on_version_upgrade: true,
		hostnames: None,
		deployment: None,
	};
	engine
		.client()
		.put_pool("dynamic-app-acme", "default", &pool)
		.await
		.unwrap();

	assert_eq!(
		engine.received()[0].body,
		json!({
			"supervisor": "gantry-default",
			"drain_on_version_upgrade": true,
		})
	);
}

#[tokio::test]
async fn a_token_request_carries_namespace_duration_and_grants() {
	let engine = StubEngine::start(|_| (200, json!({ "token": "minted" }))).await;
	let token = engine
		.client()
		.create_token(&TokenRequest {
			namespace: "dynamic-app-acme".into(),
			duration: 86_400,
			grants: vec![
				Grant::new("node", GrantTarget::Any, &["create"]),
				Grant::new(
					"actor",
					GrantTarget::Id("d97pbq1nyqxw1w5qdwz0iirbqiblh2".into()),
					&["read"],
				),
			],
		})
		.await
		.unwrap();

	assert_eq!(token, "minted");
	let [request] = &engine.received()[..] else {
		panic!("expected one request");
	};
	assert_eq!(
		(request.method.as_str(), request.path.as_str()),
		("POST", "/auth/tokens")
	);
	assert_eq!(
		request.body,
		json!({
			"namespace": "dynamic-app-acme",
			"duration": 86400,
			"grants": [
				{ "resource": "node", "target": "any", "operations": ["create"] },
				{
					"resource": "actor",
					"target": { "id": "d97pbq1nyqxw1w5qdwz0iirbqiblh2" },
					"operations": ["read"],
				},
			],
		})
	);
}

#[tokio::test]
async fn the_pools_nodes_are_read_in_the_engines_shape() {
	let engine = StubEngine::start(|request| {
		let node = |key: &str, stopping: bool| json!({ "key": key, "connected": true, "stopping": stopping, "version": 3 });
		if request.path.contains("cursor=next%2Fpage") {
			(
				200,
				json!({ "nodes": [node("b", true)], "pagination": { "cursor": null } }),
			)
		} else {
			(
				200,
				json!({ "nodes": [node("a", false)], "pagination": { "cursor": "next/page" } }),
			)
		}
	})
	.await;
	let client = engine.client();

	let nodes = client
		.list_pool_nodes("dynamic-app-acme", "default")
		.await
		.unwrap();
	assert_eq!(
		nodes
			.iter()
			.map(|node| (node.key.as_str(), node.connected, node.stopping))
			.collect::<Vec<_>>(),
		[("a", true, false), ("b", true, true)]
	);
	assert_eq!(
		engine.received()[0].path,
		"/pools/default/nodes?namespace=dynamic-app-acme&limit=100"
	);
}

#[tokio::test]
async fn an_actor_is_found_or_made_by_name_and_key() {
	let engine = StubEngine::start(|_| {
		(
			200,
			json!({ "actor": { "actor_id": "actor-1" }, "created": true }),
		)
	})
	.await;
	let actor_id = engine
		.client()
		.get_or_create_actor(
			"dynamic-app-acme",
			"default",
			"chat",
			&["room/1".into(), "".into()],
		)
		.await
		.unwrap();

	assert_eq!(actor_id, "actor-1");
	let request = &engine.received()[0];
	assert_eq!(request.path, "/actors?namespace=dynamic-app-acme");
	assert_eq!(
		request.body,
		json!({ "name": "chat", "key": "room\\/1/\\0", "pool": "default" })
	);
}

/// A namespace as the Engine describes it.
fn namespace(status: &str, parent: Option<&str>) -> Value {
	let parent = parent.map(|parent| json!({ "namespace": parent, "fork_number": 1 }));
	json!({ "name": "dynamic-app-acme", "status": status, "forked_from": parent })
}

#[tokio::test(start_paused = true)]
async fn a_create_returns_once_the_fork_serves() {
	let reads = Arc::new(Mutex::new(vec!["live", "forking"]));
	let engine = StubEngine::start(move |request| {
		if request.method == "POST" {
			return (200, json!({ "namespace": namespace("forking", None) }));
		}
		let status = reads.lock().unwrap().pop().unwrap();
		let parent = (status == "live").then_some("production");
		(200, json!({ "namespaces": [namespace(status, parent)] }))
	})
	.await;
	let created = engine
		.client()
		.create_namespace("dynamic-app-acme", Some("production"))
		.await
		.unwrap();
	assert_eq!(created, NamespaceCreate::Ready);
	let received = engine.received();
	assert_eq!(
		received[0].body,
		json!({ "name": "dynamic-app-acme", "fork_from": "production" })
	);
	assert_eq!(received[1].path, "/namespaces?name=dynamic-app-acme");
	assert_eq!(received.len(), 3);
}

#[tokio::test]
async fn a_name_in_use_is_taken_unless_it_is_what_was_asked_for() {
	for (status, parent, asked, expected) in [
		// A create that was cut short is called again.
		("live", None, None, NamespaceCreate::Ready),
		("live", Some("a"), Some("a"), NamespaceCreate::Ready),
		// Another parent, or none: not what was asked for.
		("live", Some("a"), Some("b"), NamespaceCreate::Taken),
		("live", Some("a"), None, NamespaceCreate::Taken),
		("live", None, Some("a"), NamespaceCreate::Taken),
		("archiving", None, None, NamespaceCreate::Taken),
		("archived", None, None, NamespaceCreate::Taken),
		("failed", Some("a"), Some("a"), NamespaceCreate::Taken),
	] {
		let engine = StubEngine::start(move |request| {
			if request.method == "POST" {
				let body =
					json!({ "group": "namespace", "code": "name_not_unique", "message": "" });
				return (409, body);
			}
			(200, json!({ "namespaces": [namespace(status, parent)] }))
		})
		.await;
		let created = engine
			.client()
			.create_namespace("dynamic-app-acme", asked)
			.await
			.unwrap();
		assert_eq!(created, expected, "{status} {parent:?} {asked:?}");
	}
}

#[tokio::test]
async fn a_fork_that_fails_is_an_error_and_not_a_taken_name() {
	let engine =
		StubEngine::start(|_| (200, json!({ "namespace": namespace("failed", None) }))).await;
	let created = engine
		.client()
		.create_namespace("dynamic-app-acme", Some("production"))
		.await;
	assert!(created.is_err());
	assert_eq!(engine.received().len(), 1);
}

#[tokio::test]
async fn a_missing_namespace_deletes_cleanly_and_other_refusals_are_errors() {
	let engine = StubEngine::start(|_| {
		(
			404,
			json!({ "group": "namespace", "code": "not_found", "message": "missing" }),
		)
	})
	.await;
	let client = engine.client();
	client.delete_namespace("dynamic-app-acme").await.unwrap();
	assert_eq!(
		engine.received()[0].path,
		"/namespaces/dynamic-app-acme/archive"
	);
	// Any other refusal is an error that names the Engine's code.
	let error = client
		.list_pool_nodes("dynamic-app-acme", "default")
		.await
		.unwrap_err();
	assert!(
		is_engine_error(&error, "namespace", "not_found"),
		"{error:#}"
	);
}

#[tokio::test]
async fn a_failed_request_is_retried_once() {
	let engine = StubEngine::start(|_| {
		(
			503,
			json!({ "group": "core", "code": "unavailable", "message": "try later" }),
		)
	})
	.await;

	let error = engine
		.client()
		.list_pool_nodes("dynamic-app-acme", "default")
		.await
		.unwrap_err();
	assert!(is_engine_error(&error, "core", "unavailable"), "{error:#}");
	assert_eq!(engine.received().len(), 2);
}
