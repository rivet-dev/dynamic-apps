//! The HTTP router of Dynamic Apps.
//!
//! Under Gantry execution, app VM scheduling and cold-start wakeup live in the
//! Engine and Gantry (`envoy-supervisor`), so Services no longer exposes the
//! `/apps/{app_id}/scale-up` webhook. This module preserves the Axum router
//! mount surface for Rivet Services.

use axum::Router;

pub(crate) fn router() -> Router {
	Router::new()
}

#[cfg(test)]
#[path = "../tests/unit/routes.rs"]
mod tests;
