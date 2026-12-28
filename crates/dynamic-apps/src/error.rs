use rivet_error::{RivetError, RivetErrorKind};

/// An error whose code and message reach the caller. RivetKit hides every
/// other error behind `internal_error`.
pub(crate) fn user_error(code: &str, message: impl Into<String>) -> anyhow::Error {
	let message = message.into();
	anyhow::Error::new(RivetError {
		// RivetKit sends the message only for errors in the `user` group.
		kind: RivetErrorKind::Dynamic {
			group: String::from("user"),
			code: String::from(code),
			default_message: message.clone(),
		},
		meta: None,
		message: Some(message),
		actor: None,
	})
}

/// The group, code and message of the error a client call was answered with.
/// The Rust client reports a failed call only as text.
pub(crate) fn remote_code(error: &anyhow::Error) -> Option<(String, String, String)> {
	let text = format!("{error:#}");
	let (_, rest) = text.split_once("action failed (")?;
	let (pair, message) = rest.split_once("):")?;
	let (group, code) = pair.split_once('/')?;
	let message = message.split(", metadata=").next().unwrap_or(message);
	Some((group.to_owned(), code.to_owned(), message.trim().to_owned()))
}
