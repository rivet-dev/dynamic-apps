//! The HTTP route of Dynamic Apps: the Engine's request for a node when an
//! actor of an app or an HTTP request to it finds none.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use rivetkit_client::{Client, GetOptions};
use serde::Deserialize;
use serde_json::json;

use crate::error::remote_code;
use crate::names::{validate_app_id, APP_ACTOR};
use crate::nodes::ScaleUp;

/// Why a call to an app's actor did not answer.
#[derive(Debug)]
pub(crate) enum AppsError {
	/// There is no such app, or it has no active release.
	NotFound,
	/// The caller's key was not accepted.
	Refused,
	/// The app has no node and could not get one in time.
	NoNode(String),
	Failed(anyhow::Error),
}

/// Calls to `dynamicApps.app` actors. `ClientApps` in the service.
#[async_trait]
pub(crate) trait Apps: Send + Sync + 'static {
	/// Asks the app for a node. Answers once one has connected to the Engine.
	async fn scale_up(&self, app_id: &str, input: ScaleUp) -> Result<(), AppsError>;
}

/// Services' own client.
pub(crate) struct ClientApps(pub(crate) Client);

fn apps_error(error: anyhow::Error) -> AppsError {
	let text = format!("{error:#}");
	match remote_code(&error) {
		Some((group, code, message)) => match (group.as_str(), code.as_str()) {
			// An app that is being deleted is gone for a request to it, and
			// so is one whose actor `delete` is destroying.
			("user", "app_not_found" | "app_deleting" | "no_active_release")
			| ("actor", "not_found" | "destroying") => AppsError::NotFound,
			("user", "forbidden") | ("auth", _) => AppsError::Refused,
			("user", "node_unavailable") => AppsError::NoNode(message),
			(_, "forbidden" | "unauthorized") => AppsError::Refused,
			_ => AppsError::Failed(error),
		},
		None if text.contains("action failed: 401") || text.contains("action failed: 403") => {
			AppsError::Refused
		}
		None => AppsError::Failed(error),
	}
}

#[async_trait]
impl Apps for ClientApps {
	async fn scale_up(&self, app_id: &str, input: ScaleUp) -> Result<(), AppsError> {
		async {
			self.0
				.get(APP_ACTOR, vec![app_id.to_owned()], GetOptions::default())?
				.action("scaleUp", vec![serde_json::to_value(input)?])
				.await
		}
		.await
		.map(|_| ())
		.map_err(apps_error)
	}
}

pub(crate) fn router(apps: Arc<dyn Apps>) -> Router {
	Router::new()
		.route("/apps/{app_id}/scale-up", post(scale_up))
		.with_state(apps)
}

fn refuse(status: StatusCode, code: &str, message: &str) -> Response {
	(status, Json(json!({ "code": code, "message": message }))).into_response()
}

#[derive(Deserialize)]
struct ScaleUpQuery {
	#[serde(default)]
	key: String,
}

/// The Engine found no node for an actor of the app or for an HTTP request.
/// The answer comes once a node of the app has connected to the Engine,
/// because the Engine looks for a node again as soon as it has the answer, and
/// the callers that wait are told the pool has no node when it finds none
/// then. The request's body names what waits, which changes nothing.
async fn scale_up(
	State(apps): State<Arc<dyn Apps>>,
	Path(app_id): Path<String>,
	Query(query): Query<ScaleUpQuery>,
) -> Response {
	if validate_app_id(&app_id).is_err() {
		return refuse(StatusCode::NOT_FOUND, "app_not_found", "no such app");
	}
	// The app's actor checks the key. A request with none never reaches it.
	if query.key.is_empty() {
		return refuse(StatusCode::FORBIDDEN, "forbidden", "the key is wrong");
	}
	let started = std::time::Instant::now();
	tracing::debug!(step = "scale_up.route_in", app_id, "cold path");
	let input = ScaleUp { key: query.key };
	let response = match apps.scale_up(&app_id, input).await {
		Ok(()) => StatusCode::OK.into_response(),
		Err(AppsError::Refused) => refuse(StatusCode::FORBIDDEN, "forbidden", "the key is wrong"),
		Err(AppsError::NotFound) => refuse(StatusCode::NOT_FOUND, "app_not_found", "no such app"),
		Err(AppsError::NoNode(reason)) => {
			tracing::warn!(reason, app_id, "the app's node did not come up");
			refuse(StatusCode::SERVICE_UNAVAILABLE, "node_unavailable", &reason)
		}
		Err(AppsError::Failed(error)) => {
			tracing::warn!(?error, app_id, "the scale-up request was not taken");
			refuse(
				StatusCode::BAD_GATEWAY,
				"app_unavailable",
				"the app could not be reached",
			)
		}
	};
	tracing::debug!(
		step = "scale_up.route_out",
		app_id,
		status = response.status().as_u16(),
		elapsed_ms = started.elapsed().as_millis() as u64,
		"cold path"
	);
	response
}

#[cfg(test)]
#[path = "../tests/unit/routes.rs"]
mod tests;
