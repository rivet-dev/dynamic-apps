//! The names Dynamic Apps gives its actors, namespaces and pools.

use anyhow::{bail, Context, Result};

use crate::error::user_error;

pub const APP_ACTOR: &str = "dynamicApps.app";
pub const RELEASE_ACTOR: &str = "dynamicApps.release";
pub const LOGS_ACTOR: &str = "dynamicApps.logs";

/// The pool of an app's namespace. Its nodes are the app's VMs. Only an app
/// forked from a namespace whose actors use another pool has another name.
pub const POOL: &str = "default";

const MAX_APP_ID_BYTES: usize = 48;
const NAMESPACE_PREFIX: &str = "dynamic-app";
/// How many apps may have had the same ID, one after the other. The Engine
/// never gives a namespace name out twice, so each takes the next number.
pub(crate) const MAX_NAMESPACE_NUMBER: u32 = 99;

/// An app ID is 1 to 48 of `a-z`, `0-9` and `-`. It may not start or end with
/// `-`, because it is the first label of the app's hostname.
pub fn validate_app_id(app_id: &str) -> Result<()> {
	let allowed = app_id
		.bytes()
		.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
	if app_id.is_empty()
		|| app_id.len() > MAX_APP_ID_BYTES
		|| !allowed
		|| app_id.starts_with('-')
		|| app_id.ends_with('-')
	{
		return Err(user_error(
			"invalid_app_id",
			format!(
				"app id {app_id:?} must be 1 to {MAX_APP_ID_BYTES} characters of a-z, 0-9 and '-', and must not start or end with '-'"
			),
		));
	}
	Ok(())
}

/// The Rivet namespace of the first app with this ID.
pub fn namespace(app_id: &str) -> String {
	numbered_namespace(app_id, 1)
}

/// The namespace of the `number`th app with this ID. The number is part of
/// the prefix, where no app ID can produce it: `shop` as the second of its
/// ID and `shop-2` never share a name.
pub(crate) fn numbered_namespace(app_id: &str, number: u32) -> String {
	match number {
		1 => format!("{NAMESPACE_PREFIX}-{app_id}"),
		number => format!("{NAMESPACE_PREFIX}{number}-{app_id}"),
	}
}

/// Whether this is the name of an app's namespace.
pub(crate) fn is_app_namespace(namespace: &str) -> bool {
	namespace
		.strip_prefix(NAMESPACE_PREFIX)
		.map(|rest| rest.trim_start_matches(|c: char| c.is_ascii_digit()))
		.is_some_and(|rest| rest.len() > 1 && rest.starts_with('-'))
}

/// Where apps answer HTTP: each app at its own subdomain of one domain, which
/// the Engine's `pegboard.http.domains` must list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppHttp {
	scheme: String,
	domain: String,
	port: Option<u16>,
}

impl AppHttp {
	/// Reads the URL whose subdomains are the apps, such as
	/// `https://example.app`.
	pub fn parse(url: &str) -> Result<Self> {
		let parsed = reqwest::Url::parse(url).context("not a URL")?;
		let plain = parsed.path() == "/"
			&& parsed.query().is_none()
			&& parsed.fragment().is_none()
			&& parsed.username().is_empty()
			&& parsed.password().is_none();
		if !plain || !matches!(parsed.scheme(), "http" | "https") {
			bail!("must be http:// or https:// with a domain and no path");
		}
		let Some(domain) = parsed.domain() else {
			bail!("must name a domain, not an IP address");
		};
		Ok(Self {
			scheme: parsed.scheme().to_owned(),
			domain: domain.to_owned(),
			port: parsed.port(),
		})
	}

	pub(crate) fn hostname(&self, app_id: &str) -> String {
		format!("{app_id}.{}", self.domain)
	}

	pub(crate) fn url(&self, app_id: &str) -> String {
		let port = self.port.map(|port| format!(":{port}")).unwrap_or_default();
		format!("{}://{}{port}", self.scheme, self.hostname(app_id))
	}
}

#[cfg(test)]
#[path = "../tests/unit/names.rs"]
mod tests;
