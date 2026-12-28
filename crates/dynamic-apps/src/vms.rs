//! The hosted `agentOS` actors, as Dynamic Apps calls them.

use anyhow::{Context, Result};
use async_trait::async_trait;
use rivetkit_client::{Client, GetOptions, GetOrCreateOptions};
use serde_json::{json, Value};

use crate::error::remote_code;

/// The name Services registers its VM actor under.
pub(crate) const VM_ACTOR: &str = "agentOS";

/// Calls to VM actors. `ClientVms` in the service.
#[async_trait]
pub(crate) trait Vms: Send + Sync + 'static {
	/// Calls `action` on the VM actor with this key. With `config` the actor
	/// is created first when it does not exist. Without it a missing actor is
	/// an error, so a call never brings back a VM that was destroyed.
	async fn call(
		&self,
		key: &[String],
		config: Option<&Value>,
		action: &str,
		input: Value,
	) -> Result<Value>;
}

pub(crate) struct ClientVms(pub(crate) Client);

#[async_trait]
impl Vms for ClientVms {
	async fn call(
		&self,
		key: &[String],
		config: Option<&Value>,
		action: &str,
		input: Value,
	) -> Result<Value> {
		let handle = match config {
			Some(config) => self.0.get_or_create(
				VM_ACTOR,
				key.to_vec(),
				GetOrCreateOptions {
					create_with_input: Some(json!({ "config": config })),
					..GetOrCreateOptions::default()
				},
			)?,
			None => self.0.get(VM_ACTOR, key.to_vec(), GetOptions::default())?,
		};
		handle.action(action, vec![input]).await
	}
}

/// Whether a call failed because the VM actor does not exist: it was
/// destroyed, or its lease ran out. Any other failure says nothing about the
/// VM.
pub(crate) fn is_gone(error: &anyhow::Error) -> bool {
	matches!(remote_code(error), Some((group, code, _)) if group == "actor" && code == "not_found")
}

/// What a command printed and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunOutput {
	pub(crate) exit_code: i64,
	pub(crate) stdout: String,
	pub(crate) stderr: String,
}

/// Runs a command in the VM until it exits. `options` is the action's
/// `options`: `cwd`, `env`, `timeoutMs`.
pub(crate) async fn run(
	vms: &dyn Vms,
	key: &[String],
	command: &str,
	args: &[&str],
	options: Value,
) -> Result<RunOutput> {
	// `v1.process.run` answers with text. The actions that answer with bytes
	// cannot be read through the RivetKit Rust client.
	let output = vms
		.call(
			key,
			None,
			"v1.process.run",
			json!({ "command": command, "args": args, "options": options }),
		)
		.await
		.with_context(|| format!("run {command} in the VM"))?;
	Ok(RunOutput {
		exit_code: output["status"]["exitCode"]
			.as_i64()
			.context("the VM's answer has no exit code")?,
		stdout: output["stdout"].as_str().unwrap_or_default().to_owned(),
		stderr: output["stderr"].as_str().unwrap_or_default().to_owned(),
	})
}

/// Destroys the VM actor, which stops its VM. A VM that is already gone is fine.
pub(crate) async fn destroy(vms: &dyn Vms, key: &[String]) {
	// A lease that has already run out makes the actor destroy itself.
	if let Err(error) = vms
		.call(key, None, "v1.vm.lease", json!({ "ttlMs": 0 }))
		.await
	{
		tracing::debug!(?error, ?key, "VM was not destroyed; it may be gone already");
	}
}
