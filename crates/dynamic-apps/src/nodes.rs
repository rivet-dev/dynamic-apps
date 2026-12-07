//! An app's nodes: the VMs that run its actors.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeState {
	/// Its VM is starting, or its process has not reached the Engine yet.
	Booting,
	/// The Engine lists it as a node of the app's pool.
	Ready,
	/// Told to stop. Its actors are moving off it.
	Draining,
}

/// One node of an app. `id` is a UUID: the VM's key and the node's key in the
/// Engine are both it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Node {
	pub id: String,
	/// The app's generation when the node was added.
	pub generation: u64,
	pub release: String,
	pub state: NodeState,
	pub born_ms: i64,
}

/// The key of the `agentOS` actor that is this node's VM.
pub(crate) fn vm_key(app_id: &str, node_id: &str) -> Vec<String> {
	vec![
		"dynamic-apps".to_owned(),
		app_id.to_owned(),
		node_id.to_owned(),
	]
}
