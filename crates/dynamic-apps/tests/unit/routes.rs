use std::sync::Mutex;

use axum::body::Body;
use axum::extract::Request;
use serde_json::Value;
use tower::ServiceExt;

use super::*;

/// Apps that record what they are asked.
#[derive(Default)]
struct StubApps {
	scale_ups: Mutex<Vec<(String, ScaleUp)>>,
}

#[async_trait]
impl Apps for StubApps {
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

struct Fixture {
	apps: Arc<StubApps>,
}

fn fixture() -> Fixture {
	Fixture {
		apps: Arc::new(StubApps::default()),
	}
}

impl Fixture {
	async fn send(&self, request: Request) -> (StatusCode, String) {
		let response = router(self.apps.clone()).oneshot(request).await.unwrap();
		let status = response.status();
		let body = axum::body::to_bytes(response.into_body(), usize::MAX)
			.await
			.unwrap();
		(status, String::from_utf8(body.to_vec()).unwrap())
	}
}

#[tokio::test]
async fn the_scale_up_route_forwards_the_key_and_answers_as_the_app_does() {
	let fixture = fixture();
	// What the Engine posts when an actor finds no node. An HTTP request that
	// finds none posts `reason` and no actor. The route passes on only the
	// key in the URL, which names the app.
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
	let (status, answer) = fixture.send(post("acme", "right-key")).await;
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
	let (status, answer) = fixture.send(post("no-node", "right-key")).await;
	assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
	assert_eq!(
		serde_json::from_str::<Value>(&answer).unwrap(),
		json!({
			"code": "node_unavailable",
			"message": "the node did not connect within 30000 ms",
		})
	);
	// The route takes only POST.
	let get = Request::get("/apps/acme/scale-up?key=right-key")
		.body(Body::empty())
		.unwrap();
	assert_eq!(fixture.send(get).await.0, StatusCode::METHOD_NOT_ALLOWED);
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
