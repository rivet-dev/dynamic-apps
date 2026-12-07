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
