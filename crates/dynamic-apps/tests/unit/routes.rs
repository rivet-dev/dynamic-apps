use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use tower::ServiceExt;

use super::*;

#[tokio::test]
async fn scale_up_route_is_removed_for_gantry_execution() {
	let request = Request::builder()
		.method("POST")
		.uri("/apps/acme/scale-up?key=right-key")
		.header("content-type", "application/json")
		.body(Body::from("{}"))
		.unwrap();

	let response = router().oneshot(request).await.unwrap();
	assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
