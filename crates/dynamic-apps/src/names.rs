//! The names Dynamic Apps gives its actors, namespaces and pools.

use anyhow::Result;

use crate::error::user_error;

pub const APP_ACTOR: &str = "dynamicApps.app";
pub const RELEASE_ACTOR: &str = "dynamicApps.release";
pub const LOGS_ACTOR: &str = "dynamicApps.logs";

/// The one pool of every app's namespace. Its nodes are the app's VMs.
pub const POOL: &str = "default";

const MAX_APP_ID_BYTES: usize = 48;
const NAMESPACE_PREFIX: &str = "dynamic-app-";

/// An app ID is 1 to 48 of `a-z`, `0-9` and `-`. It may not end with `-`,
/// because the app's namespace name ends with it.
pub fn validate_app_id(app_id: &str) -> Result<()> {
	let allowed = app_id
		.bytes()
		.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
	if app_id.is_empty() || app_id.len() > MAX_APP_ID_BYTES || !allowed || app_id.ends_with('-') {
		return Err(user_error(
			"invalid_app_id",
			format!(
				"app id {app_id:?} must be 1 to {MAX_APP_ID_BYTES} characters of a-z, 0-9 and '-', and must not end with '-'"
			),
		));
	}
	Ok(())
}

/// The Rivet namespace that holds an app's actors.
pub fn namespace(app_id: &str) -> String {
	format!("{NAMESPACE_PREFIX}{app_id}")
}

#[cfg(test)]
#[path = "../tests/unit/names.rs"]
mod tests;
