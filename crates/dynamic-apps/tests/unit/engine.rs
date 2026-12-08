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
		drain_on_version_upgrade: true,
		scale_up: ScaleUpConfig {
			url: "http://services.internal/dynamic-apps/v1/apps/acme/scale-up?key=abc".into(),
			timeout_ms: 35_000,
			experimental_actors_per_node_hint: Some(900),
		},
	}
}

#[tokio::test]
async fn the_engine_client_sends_the_pool_body_the_engine_expects() {
	let engine = StubEngine::start(|_| (200, json!({ "pool": {} }))).await;
	engine
		.client()
		.put_pool("dynamic-app-acme", &pool_config())
		.await
		.unwrap();

	assert_eq!(
		engine.received(),
		[Received {
			method: "PUT".into(),
			path: "/pools/default?namespace=dynamic-app-acme".into(),
			authorization: Some("Bearer management-token".into()),
			body: json!({
				"drain_on_version_upgrade": true,
				"scale_up": {
					"url": "http://services.internal/dynamic-apps/v1/apps/acme/scale-up?key=abc",
					"timeout_ms": 35000,
					"experimental_actors_per_node_hint": 900,
				},
			}),
		}]
	);
}

#[tokio::test]
async fn a_pool_with_no_actor_hint_is_sent_without_the_field() {
	let engine = StubEngine::start(|_| (200, json!({ "pool": {} }))).await;
	let mut pool = pool_config();
	pool.scale_up.experimental_actors_per_node_hint = None;
	engine
		.client()
		.put_pool("dynamic-app-acme", &pool)
		.await
		.unwrap();

	// The body an Engine that does not know the hint takes.
	assert_eq!(
		engine.received()[0].body,
		json!({
			"drain_on_version_upgrade": true,
			"scale_up": {
				"url": "http://services.internal/dynamic-apps/v1/apps/acme/scale-up?key=abc",
				"timeout_ms": 35000,
			},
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

	let nodes = client.list_pool_nodes("dynamic-app-acme").await.unwrap();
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
		.get_or_create_actor("dynamic-app-acme", "chat", &["room/1".into(), "".into()])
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

#[tokio::test]
async fn a_namespace_that_exists_is_created_without_error_and_a_missing_one_deletes_cleanly() {
	let engine = StubEngine::start(|request| {
		if request.method == "POST" && request.path == "/namespaces" {
			(
				400,
				json!({ "group": "namespace", "code": "name_not_unique", "message": "taken" }),
			)
		} else {
			(
				404,
				json!({ "group": "namespace", "code": "not_found", "message": "missing" }),
			)
		}
	})
	.await;
	let client = engine.client();

	client.create_namespace("dynamic-app-acme").await.unwrap();
	client.delete_namespace("dynamic-app-acme").await.unwrap();
	// Any other refusal is an error that names the Engine's code.
	let error = client
		.list_pool_nodes("dynamic-app-acme")
		.await
		.unwrap_err();
	assert!(
		is_engine_error(&error, "namespace", "not_found"),
		"{error:#}"
	);
	assert_eq!(
		engine.received()[1].path,
		"/namespaces/dynamic-app-acme/archive"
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
		.list_pool_nodes("dynamic-app-acme")
		.await
		.unwrap_err();
	assert!(is_engine_error(&error, "core", "unavailable"), "{error:#}");
	assert_eq!(engine.received().len(), 2);
}
