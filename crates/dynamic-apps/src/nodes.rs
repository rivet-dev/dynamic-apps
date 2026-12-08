//! An app's nodes: the VMs that run its actors. The Engine asks for one when
//! an actor finds no node, and the app actor boots it and answers once it has
//! connected. Experimentally, a node that reaches the pool's actor hint asks
//! for another, and the app actor boots one more, up to a few per app. A
//! node's process exits by itself after it has run no actor for a while, so
//! an idle app has no VM. The app actor also replaces each node when the
//! release or its config changes.

use anyhow::{bail, Context, Result};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::app::{App, AppState, Network};
use crate::engine::{Grant, GrantTarget, PoolNode, TokenRequest};
use crate::error::user_error;
use crate::names::{APP_ACTOR, LOGS_ACTOR, POOL};
use crate::release::{Release, PACKAGE_NAME};
use crate::vms;

/// How long a VM lives without a renewal of its lease.
const LEASE_MS: u64 = 90_000;
const RENEW_EVERY_MS: i64 = 30_000;
/// After its process is spawned, a node is looked for in the pool at these
/// times, and a scale-up request that waits for it looks at its process then.
/// One still missing at the last is given up. A draining node's process is
/// given the same times to exit.
const CHECKS_MS: [i64; 5] = [2_000, 5_000, 10_000, 20_000, 30_000];
const GIVE_UP_MS: i64 = CHECKS_MS[CHECKS_MS.len() - 1];
const BACKOFF_START_MS: i64 = 5_000;
const BACKOFF_MAX_MS: i64 = 300_000;
/// A node that stays ready this long was a good boot.
const STABLE_MS: i64 = 60_000;
/// A node whose process crashes again this soon after it was booted again for
/// a crash is not booted again: it is left to the lease renewal, which drops it
/// and backs its release off.
const RESTART_AGAIN_AFTER_MS: i64 = 5_000;
/// The longest token the Engine mints.
const NODE_TOKEN_SECONDS: u64 = 86_400;
/// How long a node's process gets after SIGTERM when its VM is destroyed.
const SHUTDOWN_GRACE_MS: u32 = 15_000;
/// The port an app serves HTTP on.
pub(crate) const APP_PORT: u16 = 3000;
/// The most rounds of work one step does before it waits for the next tick.
const MAX_ROUNDS: usize = 8;
/// How long a scale-up request waits for the node to connect before it
/// answers that there is none.
const SCALE_UP_WAIT_MS: i64 = 30_000;
/// How long the Engine waits for the answer to a scale-up request. Longer
/// than `SCALE_UP_WAIT_MS`, so the request's own answer ends the Engine's
/// wait, and shorter than the 45 s an actor's caller waits, so an actor
/// whose node connects last still has time to start.
pub(crate) const SCALE_UP_TIMEOUT_MS: u32 = 35_000;
/// How often a scale-up request asks the Engine whether the node has
/// connected. Nothing tells Dynamic Apps when it does, and the actor's caller
/// waits on the answer, so the first `FAST_CONNECT_POLL_FOR_MS` after a spawn,
/// when a healthy node connects, are polled more often.
const CONNECT_POLL_MS: i64 = 50;
const FAST_CONNECT_POLL_MS: i64 = 10;
const FAST_CONNECT_POLL_FOR_MS: i64 = 3_000;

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
	/// When its process was spawned. Unset until its VM is up.
	pub spawned_ms: Option<i64>,
	pub ready_ms: Option<i64>,
	pub draining_ms: Option<i64>,
	/// Its process in the VM, as `v1.process.spawn` answered.
	pub pid: Option<Value>,
	/// How many of `CHECKS_MS` have passed since it was spawned or drained.
	pub checks: u8,
	/// A draining node whose process was sent SIGTERM.
	pub signaled: bool,
	/// A replacement was added for it. It drains once the replacement is up.
	pub retiring: bool,
	/// The node this one was added to replace.
	#[serde(default)]
	pub replaces: Option<String>,
	/// When it was last booted again under its key: after its process
	/// crashed, or after its VM started again or was gone.
	#[serde(default)]
	pub restarted_ms: Option<i64>,
}

/// How long a release that failed to boot waits before its next boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Backoff {
	pub delay_ms: i64,
	pub until_ms: i64,
}

/// The Engine's request to an app's scale-up URL: the URL's key. What the
/// Engine posts with it names the actor that found no node, which changes
/// nothing: every actor of an app shares the app's nodes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScaleUp {
	pub key: String,
	/// Experimental. Set for a load request: the node that reached the
	/// pool's actor hint and asks for another node.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub load: Option<String>,
}

/// From a node's VM: one of its processes exited. What its exit sink sends.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeExited {
	/// The labels of the exit sink: `node` is the node's ID.
	#[serde(default)]
	pub labels: std::collections::BTreeMap<String, String>,
	/// The process, as `v1.process.spawn` answered.
	pub process: Value,
	/// `{ exitCode, signal }`.
	pub status: Value,
}

/// The key of the `agentOS` actor that is this node's VM.
pub(crate) fn vm_key(app_id: &str, node_id: &str) -> Vec<String> {
	vec![
		"dynamic-apps".to_owned(),
		app_id.to_owned(),
		node_id.to_owned(),
	]
}

/// What a step must do to VMs. The state already says it was done.
#[derive(Debug, Default)]
struct Work {
	/// Start the VM and spawn the app.
	boot: Vec<Node>,
	/// Send SIGTERM to the app.
	signal: Vec<Node>,
	/// Destroy the VM. The node is no longer in the state.
	destroy: Vec<String>,
	/// Ask the Engine which nodes are connected.
	check_ready: bool,
	/// Renew the lease and see whether the app still runs.
	renew: Vec<Node>,
}

impl Work {
	fn is_empty(&self) -> bool {
		self.boot.is_empty()
			&& self.signal.is_empty()
			&& self.destroy.is_empty()
			&& !self.check_ready
			&& self.renew.is_empty()
	}
}

impl AppState {
	/// The app's nodes: those that are neither draining nor being replaced.
	fn live_nodes(&self) -> impl Iterator<Item = &Node> {
		self.nodes.iter().filter(|node| node.live())
	}

	/// Whether the release that serves failed to boot and waits out its delay.
	fn backing_off(&self, now: i64) -> bool {
		self.active_release
			.as_ref()
			.and_then(|release| self.backoff.get(release))
			.is_some_and(|backoff| now < backoff.until_ms)
	}

	/// Experimental. A node reached the pool's actor hint and asks for
	/// another. Adds one, which the next step boots, when the node that asks
	/// is a node of the app, no node is on its way and the app has fewer
	/// than `max_nodes`. Returns whether it did.
	fn add_node_for_load(&mut self, sender: &str, max_nodes: usize, now: i64) -> bool {
		let booting = self
			.nodes
			.iter()
			.any(|node| node.state == NodeState::Booting);
		let may_add = !self.deleting
			&& self.active_release.is_some()
			&& self.live_nodes().any(|node| node.id == sender)
			&& !booting
			&& self.live_nodes().count() < max_nodes
			&& !self.backing_off(now);
		if may_add {
			self.add_node(now, None);
		}
		may_add
	}

	fn add_node(&mut self, now: i64, replaces: Option<String>) {
		let Some(release) = self.active_release.clone() else {
			return;
		};
		self.nodes.push(Node {
			id: random_uuid(),
			generation: self.generation,
			release,
			state: NodeState::Booting,
			born_ms: now,
			spawned_ms: None,
			ready_ms: None,
			draining_ms: None,
			pid: None,
			checks: 0,
			signaled: false,
			retiring: false,
			replaces,
			restarted_ms: None,
		});
	}

	/// Marks a node whose process crashed to be booted again under the same
	/// ID, which is also its key in the Engine. Only a connected node of the
	/// app whose process is `pid`, and that was not booted again for a crash
	/// in the last `RESTART_AGAIN_AFTER_MS`. Returns whether it was marked.
	fn restart(&mut self, id: &str, pid: &Value, now: i64) -> bool {
		if self.deleting {
			return false;
		}
		let Some(node) = self.nodes.iter_mut().find(|node| node.id == id) else {
			return false;
		};
		let recently = node
			.restarted_ms
			.is_some_and(|restarted| now - restarted < RESTART_AGAIN_AFTER_MS);
		if !node.live()
			|| node.state != NodeState::Ready
			|| node.pid.as_ref() != Some(pid)
			|| recently
		{
			return false;
		}
		node.boot_again(now);
		true
	}

	/// Holds the release's boots off for its delay, 5 s at first. `grow`
	/// doubles the delay, up to 5 min. A failure while the delay runs
	/// changes nothing.
	fn back_off(&mut self, release: &str, now: i64, grow: bool) {
		let delay_ms = match self.backoff.get(release) {
			Some(backoff) if backoff.until_ms > now => return,
			Some(backoff) if grow => (backoff.delay_ms * 2).min(BACKOFF_MAX_MS),
			Some(backoff) => backoff.delay_ms,
			None => BACKOFF_START_MS,
		};
		self.backoff.insert(
			release.to_owned(),
			Backoff {
				delay_ms,
				until_ms: now + delay_ms,
			},
		);
	}

	/// Brings the nodes in line with the config and the clock, and returns
	/// what that takes. A node that is `replace_age_ms` old is replaced.
	fn plan(&mut self, now: i64, replace_age_ms: i64) -> Work {
		let mut work = Work::default();
		// `delete` destroys the nodes of an app that is being deleted.
		if self.created_at_ms.is_none() || self.deleting {
			return work;
		}
		let known: Vec<&str> = self
			.releases
			.iter()
			.map(|record| record.id.as_str())
			.collect();
		self.backoff
			.retain(|release, _| known.contains(&release.as_str()));

		if self.active_release.is_some() {
			let generation = self.generation;
			// A node near the end of its token runs what the app should run,
			// so it stays until the node that replaces it is connected. When
			// that one did not come up, the old node is the app's node again,
			// and is replaced again below.
			let replaced: Vec<String> = self
				.nodes
				.iter()
				.filter_map(|node| node.replaces.clone())
				.collect();
			for node in &mut self.nodes {
				if node.retiring
					&& node.state == NodeState::Ready
					&& node.generation == generation
					&& !replaced.contains(&node.id)
				{
					node.retiring = false;
				}
			}
			// Each node of an older generation, or near the end of its token,
			// is replaced by one new node: the new one first.
			while let Some(index) = self.nodes.iter().position(|node| {
				node.live()
					&& (node.generation != generation || now - node.born_ms >= replace_age_ms)
			}) {
				let replaces = if self.nodes[index].state == NodeState::Booting {
					// It runs no actor yet, so it just goes.
					work.destroy.push(self.nodes.remove(index).id);
					None
				} else {
					self.nodes[index].retiring = true;
					Some(self.nodes[index].id.clone())
				};
				self.add_node(now, replaces);
			}
		}

		// The old nodes go once no new node is still on its way: each is
		// ready, or was given up. A node of an older generation goes even
		// when the new node was given up, so old code never keeps serving.
		let arriving = self
			.nodes
			.iter()
			.any(|node| node.state == NodeState::Booting);
		if !arriving {
			for node in &mut self.nodes {
				if node.retiring && node.state == NodeState::Ready {
					node.drain(now);
				}
			}
		}

		let backoff = &self.backoff;
		self.nodes.retain_mut(|node| {
			match (node.state, node.spawned_ms, node.draining_ms) {
				(NodeState::Booting, None, _) => {
					let waiting = backoff
						.get(&node.release)
						.is_some_and(|backoff| now < backoff.until_ms);
					if !waiting {
						work.boot.push(node.clone());
					}
				}
				(NodeState::Booting, Some(spawned), _) => {
					if node.check_due(now - spawned) {
						work.check_ready = true;
						// Its VM is asked before it is given up.
						if now - spawned >= GIVE_UP_MS {
							work.renew.push(node.clone());
						}
					}
				}
				(NodeState::Draining, _, Some(draining)) => {
					if !node.signaled {
						node.signaled = true;
						work.signal.push(node.clone());
					}
					if now - draining >= GIVE_UP_MS {
						work.destroy.push(node.id.clone());
						return false;
					}
					if node.check_due(now - draining) {
						node.checks = checks_passed(now - draining);
						work.renew.push(node.clone());
					}
				}
				_ => {}
			}
			true
		});

		// Every VM's lease is renewed together.
		let leased: Vec<Node> = self
			.nodes
			.iter()
			.filter(|node| node.spawned_ms.is_some())
			.cloned()
			.collect();
		if !leased.is_empty() && now - self.renewed_ms >= RENEW_EVERY_MS {
			self.renewed_ms = now;
			work.renew = leased;
		}
		work
	}

	/// A node's process is running in its VM.
	fn booted(&mut self, id: &str, pid: Value, now: i64) {
		if let Some(node) = self.nodes.iter_mut().find(|node| node.id == id) {
			node.spawned_ms = Some(now);
			node.pid = Some(pid);
			node.checks = 0;
		}
		// The boot took the VM's lease, so its first renewal is a whole
		// interval away. Beside another node the renewals keep their times.
		let leased = self
			.nodes
			.iter()
			.filter(|node| node.spawned_ms.is_some())
			.count();
		if leased == 1 {
			self.renewed_ms = now;
		}
	}

	/// A node's VM or process did not start, as when the release's package
	/// could not be downloaded. The app never ran, so nothing says that the
	/// release fails to boot: the next boot waits the release's delay, the
	/// first one when it has none, and the delay does not grow.
	fn boot_failed(&mut self, id: &str, now: i64) {
		let Some(index) = self.nodes.iter().position(|node| node.id == id) else {
			return;
		};
		let node = self.nodes.remove(index);
		self.back_off(&node.release, now, false);
	}

	/// The Engine listed the pool's connected nodes. Returns the nodes given
	/// up, whose VMs must be destroyed. A node of `unasked`, whose VM did not
	/// answer, is given up with no boot delay: nothing says its release
	/// failed to boot.
	fn checked(&mut self, connected: &[String], unasked: &[String], now: i64) -> Vec<String> {
		let mut given_up = Vec::new();
		let mut failed = Vec::new();
		self.nodes.retain_mut(|node| {
			let (NodeState::Booting, Some(spawned)) = (node.state, node.spawned_ms) else {
				return true;
			};
			if connected.contains(&node.id) {
				node.state = NodeState::Ready;
				node.ready_ms = Some(now);
				return true;
			}
			node.checks = checks_passed(now - spawned);
			if now - spawned < GIVE_UP_MS {
				return true;
			}
			given_up.push(node.id.clone());
			if !unasked.contains(&node.id) {
				failed.push(node.release.clone());
			}
			false
		});
		for release in failed {
			self.back_off(&release, now, true);
		}
		given_up
	}

	/// A VM answered its lease renewal with what became of `asked`'s
	/// process. Returns whether the node was removed. An answer about a
	/// process the node no longer runs, because it was booted again for a
	/// crash meanwhile, changes nothing.
	///
	/// A connected node whose VM started again or is gone, as after a
	/// killed Services process, is booted again under the same key instead.
	/// Its envoy then tells the Engine that the actors of the node are
	/// stopped, so they start again at once and not after the Engine's lost
	/// threshold. It is not removed, and its VM is not destroyed.
	fn renewed(&mut self, asked: &Node, process: Process, now: i64) -> bool {
		let Some(index) = self
			.nodes
			.iter()
			.position(|node| node.id == asked.id && node.pid == asked.pid)
		else {
			return false;
		};
		if process == Process::Lost {
			let node = &mut self.nodes[index];
			let recently = node
				.restarted_ms
				.is_some_and(|restarted| now - restarted < RESTART_AGAIN_AFTER_MS);
			if !self.deleting && node.live() && node.state == NodeState::Ready && !recently {
				node.boot_again(now);
				return false;
			}
		}
		let stable = |node: &Node| node.ready_ms.is_some_and(|ready| now - ready >= STABLE_MS);
		if process == Process::Running {
			// A node that connected after its release last failed to boot,
			// and stayed, shows that the release boots again. One that was
			// there before the failure shows nothing: it runs beside the
			// node that failed, as a node does while it is replaced.
			let node = &self.nodes[index];
			let failed_ms = self
				.backoff
				.get(&node.release)
				.map(|backoff| backoff.until_ms - backoff.delay_ms);
			let since = node.ready_ms.zip(failed_ms);
			if node.state == NodeState::Ready
				&& stable(node)
				&& since.is_some_and(|(ready, failed)| ready >= failed)
			{
				self.backoff.remove(&node.release);
			}
			return false;
		}
		let node = self.nodes.remove(index);
		match process {
			// The node connected and then left by itself, as on its idle
			// exit: its release boots.
			Process::ExitedCleanly if node.state == NodeState::Ready => {
				self.backoff.remove(&node.release);
			}
			// A VM that started again or is gone says nothing about the
			// release.
			Process::Lost => {}
			// A draining node's process was told to exit. Any other exit
			// before the node was stable is a boot that failed.
			_ if node.state != NodeState::Draining && !stable(&node) => {
				self.back_off(&node.release, now, true);
			}
			_ => {}
		}
		true
	}

	/// When the next step is due, if any node needs one.
	fn next_step_ms(&self, now: i64) -> Option<i64> {
		let mut next: Option<i64> = None;
		let mut at = |time: i64| next = Some(next.map_or(time, |next| next.min(time)));
		for node in &self.nodes {
			let check = CHECKS_MS.get(node.checks as usize).copied();
			match (node.state, node.spawned_ms, node.draining_ms) {
				(NodeState::Booting, None, _) => at(self
					.backoff
					.get(&node.release)
					.map_or(now, |backoff| backoff.until_ms)),
				(NodeState::Booting, Some(spawned), _) => at(spawned + check.unwrap_or(GIVE_UP_MS)),
				(NodeState::Draining, _, Some(draining)) => {
					at(draining + check.unwrap_or(GIVE_UP_MS))
				}
				_ => {}
			}
			if node.spawned_ms.is_some() {
				at(self.renewed_ms + RENEW_EVERY_MS);
			}
		}
		next.map(|next| next.max(now))
	}
}

/// What a node's VM says about the app's process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Process {
	Running,
	/// It exited with code 0 and no signal, as a node does on its idle exit.
	ExitedCleanly,
	/// Nothing tells how it ended. The VM has no record of it, because the VM
	/// started again, as it does when its Services process restarts. Or the
	/// VM is gone, because nothing renewed its lease in time.
	Lost,
	/// It crashed or was killed, as a node that was told to stop is.
	Gone,
}

impl Node {
	/// Whether this is the app's node, as opposed to one on its way out.
	fn live(&self) -> bool {
		self.state != NodeState::Draining && !self.retiring
	}

	/// Marks the node to be booted again under the same ID, which is also
	/// its key in the Engine. The next step boots it.
	fn boot_again(&mut self, now: i64) {
		self.state = NodeState::Booting;
		self.spawned_ms = None;
		self.ready_ms = None;
		self.pid = None;
		self.checks = 0;
		self.restarted_ms = Some(now);
	}

	fn drain(&mut self, now: i64) {
		self.state = NodeState::Draining;
		self.draining_ms = Some(now);
		self.checks = 0;
	}

	/// Whether the next of `CHECKS_MS` has passed, `waited` after the spawn
	/// or the drain.
	fn check_due(&self, waited: i64) -> bool {
		checks_passed(waited) > self.checks
	}
}

fn checks_passed(waited: i64) -> u8 {
	CHECKS_MS.iter().filter(|at| waited >= **at).count() as u8
}

/// The keys of the listed nodes that are connected and not stopping.
fn connected_keys(nodes: &[PoolNode]) -> Vec<String> {
	nodes
		.iter()
		.filter(|node| node.connected && !node.stopping)
		.map(|node| node.key.clone())
		.collect()
}

impl App<'_> {
	/// The Engine found no node for one of the app's actors. Makes sure a
	/// node of the app is connected, booting one when there is none, and
	/// returns once the Engine lists it. Requests that arrive together share
	/// one boot. An app that is being deleted refuses, and boots nothing.
	///
	/// Experimental: a load request, from a node that reached the pool's
	/// actor hint, returns at once. It adds one node when the app may have
	/// one more, and the caller's next step boots it.
	pub(crate) async fn scale_up(&self, input: ScaleUp) -> Result<()> {
		let arrived = self.now();
		let state = self.created()?;
		if !same_bytes(input.key.as_bytes(), state.scale_up_key.as_bytes()) {
			return Err(user_error("forbidden", "the scale-up key is wrong"));
		}
		if let Some(sender) = &input.load {
			let max_nodes = self.deps.max_nodes as usize;
			// One change of the state, so two nodes that ask together add one.
			let (added, nodes) = self.change_state(|state| {
				let added = state.add_node_for_load(sender, max_nodes, arrived);
				(added, state.nodes.len())
			});
			tracing::info!(
				app_id = self.app_id,
				node_id = sender,
				added,
				nodes,
				"experimental load request"
			);
			return Ok(());
		}
		tracing::debug!(step = "app.scale_up", app_id = self.app_id, "cold path");

		// One request at a time looks after the node. The lock holds when the
		// Engine was last seen to list it.
		let mut connected_ms = self.scaling.lock().await;
		// The node connected after the Engine found none for this request,
		// so the Engine's next look finds it.
		if arrived <= *connected_ms {
			return Ok(());
		}
		self.ensure_node(arrived + SCALE_UP_WAIT_MS).await?;
		*connected_ms = self.now();
		Ok(())
	}

	/// Boots a node when the app has none and waits, until `deadline`, for the
	/// Engine to list a node of the app. Every node that was connected and
	/// whose process has exited is dropped, and one is booted when none is
	/// left. One whose VM started again or is gone is booted again under its
	/// key. A node whose process exits before it connects is a boot that
	/// failed, and ends the wait when no other node is on its way.
	async fn ensure_node(&self, deadline: i64) -> Result<()> {
		let unavailable = |reason: String| user_error("node_unavailable", reason);
		loop {
			// `delete` may have started while this request waited.
			let state = self.created()?;
			let now = self.now();
			let Some(release) = state.active_release.clone() else {
				return Err(user_error(
					"no_active_release",
					format!("app {} has no active release", self.app_id),
				));
			};
			let live: Vec<Node> = state.live_nodes().cloned().collect();
			if live.is_empty() {
				// Nothing boots without a request, so a release that failed
				// to boot waits here and not in the state.
				if state.backing_off(now) {
					return Err(unavailable(format!(
						"release {release} failed to boot and is not booted again yet"
					)));
				}
				self.change_state(|state| {
					if state.live_nodes().next().is_none() {
						state.add_node(now, None);
					}
				});
				continue;
			}

			if live.iter().any(|node| node.spawned_ms.is_none()) {
				self.step().await;
				// A node that was not spawned and is still there waits for
				// its release's boot delay.
				let state = self.store.get();
				let waiting = live.iter().find(|node| {
					state
						.nodes
						.iter()
						.any(|other| other.id == node.id && other.spawned_ms.is_none())
				});
				if let Some(node) = waiting {
					return Err(unavailable(format!(
						"release {} failed to boot and is not booted again yet",
						node.release
					)));
				}
				continue;
			}

			let listed = self
				.deps
				.engine
				.list_pool_nodes(&self.namespace())
				.await
				.context("list the pool's nodes")?;
			let connected = connected_keys(&listed);
			let now = self.now();
			// A node that is not connected may have no process any more. One
			// that was connected has exited, on its idle exit or a crash, or
			// is about to. One that is booting is looked at as each of
			// `CHECKS_MS` passes. A node whose process is gone is dropped
			// here, or marked to boot again when its VM is, and the next
			// round boots it or another, or tells why not.
			let looked: Vec<Node> = live
				.iter()
				.filter(|node| {
					let spawned = node.spawned_ms.unwrap_or(now);
					let look = node.state == NodeState::Ready || node.check_due(now - spawned);
					look && !connected.contains(&node.id)
				})
				.cloned()
				.collect();
			let unasked = self.renew(&looked).await;
			let state = self.store.get();
			let mut changed = false;
			for node in &looked {
				// Dropped, or marked to be booted again under its key.
				let Some(now_node) = state.nodes.iter().find(|other| other.id == node.id) else {
					changed = true;
					continue;
				};
				if now_node.pid != node.pid {
					changed = true;
					continue;
				}
				// Its VM did not answer, as while the VMs' actors move to a
				// Services process that started again. Whether its process
				// runs is not known, so it is asked again in the next round
				// instead of being drained.
				if unasked.contains(&node.id) {
					continue;
				}
				// Its process still runs. A node that was connected and that
				// the Engine no longer lists has left the pool for good: it
				// said that it is stopping, as on its idle exit, after which
				// its process stays a moment to refuse late starts. It
				// drains, and the next round boots another without waiting
				// for it. A node that only lost its connection stays listed,
				// and is waited for.
				let left = !listed
					.iter()
					.any(|listed| listed.key == node.id && !listed.stopping);
				if node.state == NodeState::Ready && left {
					self.change_state(|state| {
						if let Some(node) = state.nodes.iter_mut().find(|other| other.id == node.id)
						{
							node.drain(now);
						}
					});
					changed = true;
				}
			}
			if changed {
				continue;
			}
			let given_up = self.change_state(|state| state.checked(&connected, &unasked, now));
			join_all(given_up.iter().map(|id| self.destroy_vm(id))).await;
			if let Some(node) = live.iter().find(|node| connected.contains(&node.id)) {
				tracing::debug!(
					step = "node.ready",
					app_id = self.app_id,
					node_id = node.id,
					elapsed_ms = now - node.spawned_ms.unwrap_or(now),
					"cold path"
				);
				return Ok(());
			}
			if live.iter().all(|node| given_up.contains(&node.id)) {
				return Err(unavailable(format!(
					"the node did not connect within {GIVE_UP_MS} ms"
				)));
			}
			if now >= deadline {
				return Err(unavailable(format!(
					"the node did not connect within {SCALE_UP_WAIT_MS} ms"
				)));
			}
			let booting = live.iter().any(|node| {
				node.spawned_ms
					.is_some_and(|spawned| now - spawned < FAST_CONNECT_POLL_FOR_MS)
			});
			(self.deps.pause)(if booting { FAST_CONNECT_POLL_MS } else { CONNECT_POLL_MS }).await;
		}
	}

	/// A node's VM says one of its processes exited. When it is the app's
	/// process of a connected node, and it crashed or was killed rather than
	/// leaving on its idle exit, the node is booted again under the same key.
	/// The Engine then routes the old process's actors to the new one, which
	/// reports them stopped, so they start again at once instead of after
	/// the Engine's lost threshold. Returns whether the node is booted again;
	/// the caller's next step boots it.
	pub(crate) async fn node_exited(&self, input: NodeExited) -> Result<bool> {
		let Some(id) = input.labels.get("node") else {
			return Ok(false);
		};
		let clean = input.status["exitCode"] == 0 && input.status["signal"].is_null();
		let state = self.store.get();
		let Some(node) = state.nodes.iter().find(|node| &node.id == id).cloned() else {
			return Ok(false);
		};
		// Only a connected node of the app is booted again, so the VM of a
		// draining node, which was told to stop, is not asked.
		if clean
			|| !node.live()
			|| node.state != NodeState::Ready
			|| node.pid.as_ref() != Some(&input.process)
		{
			return Ok(false);
		}
		// The VM is asked, so a report that is late or sent twice never
		// boots a second process beside a running one.
		if self.process(&node).await? == Process::Running {
			return Ok(false);
		}
		let now = self.now();
		let restarted = self.change_state(|state| state.restart(id, &input.process, now));
		if restarted {
			tracing::info!(
				app_id = self.app_id,
				node_id = id,
				status = %input.status,
				"the node's process crashed; booting it again under the same key"
			);
		}
		Ok(restarted)
	}

	/// The keys of the nodes the Engine lists as connected and not stopping,
	/// which are the nodes it gives actors to.
	async fn connected_nodes(&self) -> Result<Vec<String>> {
		let nodes = self.deps.engine.list_pool_nodes(&self.namespace()).await?;
		Ok(connected_keys(&nodes))
	}

	/// Does the node work that is due. Returns when the next step is due, if
	/// the app has a node that needs one.
	pub(crate) async fn step(&self) -> Option<i64> {
		let _step = self.stepping.lock().await;
		if self.store.get().deleting {
			return None;
		}
		// Settings that changed since the pool was put reach the Engine.
		self.converge_pool().await;
		let started = self.now();
		tracing::debug!(step = "app.step_start", app_id = self.app_id, "cold path");
		for _ in 0..MAX_ROUNDS {
			let now = self.now();
			let replace_age_ms = self.deps.node_replace_age_ms;
			let work = self.change_state(|state| state.plan(now, replace_age_ms));
			if work.is_empty() {
				break;
			}
			self.work(work).await;
		}
		let now = self.now();
		tracing::debug!(
			step = "app.step_end",
			app_id = self.app_id,
			elapsed_ms = now - started,
			"cold path"
		);
		self.store.get().next_step_ms(now)
	}

	async fn work(&self, work: Work) {
		join_all(work.signal.iter().map(|node| self.signal(node))).await;
		join_all(work.destroy.iter().map(|id| self.destroy_vm(id))).await;
		join_all(work.boot.iter().map(|node| async move {
			let booted = self.boot(node).await;
			let now = self.now();
			match booted {
				Ok(pid) => self.change_state(|state| state.booted(&node.id, pid, now)),
				Err(error) => {
					tracing::warn!(
						?error,
						app_id = self.app_id,
						node_id = node.id,
						"node did not boot"
					);
					self.change_state(|state| state.boot_failed(&node.id, now));
					self.destroy_vm(&node.id).await;
				}
			}
		}))
		.await;
		// A node's VM is asked before the node can be given up, so one whose
		// VM started again goes with no boot delay.
		let unasked = self.renew(&work.renew).await;
		if work.check_ready {
			match self.connected_nodes().await {
				Ok(connected) => {
					let now = self.now();
					let given_up =
						self.change_state(|state| state.checked(&connected, &unasked, now));
					if tracing::enabled!(tracing::Level::DEBUG) {
						for node in &self.store.get().nodes {
							if node.ready_ms == Some(now) {
								tracing::debug!(
									step = "node.ready",
									app_id = self.app_id,
									node_id = node.id,
									elapsed_ms = now - node.spawned_ms.unwrap_or(now),
									"cold path"
								);
							}
						}
					}
					join_all(given_up.iter().map(|id| self.destroy_vm(id))).await;
				}
				// The same check runs again at the next step.
				Err(error) => {
					tracing::warn!(
						?error,
						app_id = self.app_id,
						"the pool's nodes were not listed"
					)
				}
			}
		}
	}

	/// Renews each node's lease. A node whose VM is gone, or runs no process,
	/// is removed. One whose VM did not answer is kept: a lease lasts three
	/// renewals, so the next one asks again. Returns the nodes whose VMs did
	/// not answer.
	async fn renew(&self, nodes: &[Node]) -> Vec<String> {
		let unasked = join_all(nodes.iter().map(|node| async move {
			let process = match self.process(node).await {
				Ok(process) => process,
				Err(error) => {
					tracing::warn!(
						?error,
						app_id = self.app_id,
						node_id = node.id,
						"the node's lease was not renewed"
					);
					return Some(node.id.clone());
				}
			};
			let now = self.now();
			let (removed, again) = self.change_state(|state| {
				let removed = state.renewed(node, process, now);
				let again = state
					.nodes
					.iter()
					.any(|other| other.id == node.id && other.restarted_ms == Some(now));
				(removed, again)
			});
			if removed {
				tracing::info!(
					app_id = self.app_id,
					node_id = node.id,
					?process,
					"the node's process is gone; dropping its VM"
				);
				self.destroy_vm(&node.id).await;
			} else if again {
				tracing::info!(
					app_id = self.app_id,
					node_id = node.id,
					"the node's VM started again or is gone; booting it again under the same key"
				);
			}
			None
		}))
		.await;
		unasked.into_iter().flatten().collect()
	}

	/// Renews the lease of a node's VM and returns what the VM says about
	/// the app's process. An error is a VM that did not answer.
	async fn process(&self, node: &Node) -> Result<Process> {
		let key = vm_key(self.app_id, &node.id);
		let lease = match self
			.deps
			.vms
			.call(&key, None, "v1.vm.lease", json!({ "ttlMs": LEASE_MS }))
			.await
		{
			Ok(lease) => lease,
			Err(error) if vms::is_gone(&error) => return Ok(Process::Lost),
			Err(error) => return Err(error),
		};
		if lease["processes"].as_u64().unwrap_or(0) > 0 {
			return Ok(Process::Running);
		}
		// The app does not run. How it ended tells a node that left by
		// itself, and a VM that started again, from a boot that failed.
		let listed = match self
			.deps
			.vms
			.call(&key, None, "v1.process.list", json!({}))
			.await
		{
			Ok(listed) => listed,
			Err(error) => {
				tracing::debug!(
					?error,
					node_id = node.id,
					"node's processes were not listed"
				);
				return Ok(Process::Lost);
			}
		};
		let app = listed
			.as_array()
			.into_iter()
			.flatten()
			.find(|process| Some(&process["process"]) == node.pid.as_ref());
		Ok(match app.map(|process| &process["exit"]) {
			Some(exit) if exit["exitCode"] == 0 && exit["signal"].is_null() => {
				Process::ExitedCleanly
			}
			Some(_) => Process::Gone,
			None => Process::Lost,
		})
	}

	/// Starts the node's VM and its app. Returns the app's process.
	async fn boot(&self, node: &Node) -> Result<Value> {
		let state = self.store.get();
		let Some(Release::Built { digest, entry, .. }) = state
			.releases
			.iter()
			.find(|record| record.id == node.release)
			.map(|record| &record.release)
		else {
			bail!("release {} is not built", node.release);
		};
		let namespace = self.namespace();
		let started = self.now();
		let token = self
			.deps
			.engine
			.create_token(&TokenRequest {
				namespace: namespace.clone(),
				duration: NODE_TOKEN_SECONDS,
				grants: vec![Grant::new("node", GrantTarget::Any, &["create"])],
			})
			.await
			.context("mint the node's token")?;
		tracing::debug!(
			step = "node.token_minted",
			app_id = self.app_id,
			node_id = node.id,
			elapsed_ms = self.now() - started,
			"cold path"
		);

		let mut environment = state.config.env.clone();
		for (name, value) in [
			("RIVET_ENDPOINT", self.deps.engine_endpoint.as_str()),
			("RIVET_NAMESPACE", &namespace),
			("RIVET_TOKEN", &token),
			("RIVET_POOL", POOL),
			("RIVET_ENVOY_KEY", &node.id),
			// The node leaves the pool and its process exits once it has run
			// no actor for this long. The next scale-up boots another.
			(
				"RIVET_EXPERIMENTAL_ENVOY_IDLE_EXIT_MS",
				&self.deps.node_idle_exit_ms.to_string(),
			),
			("RIVET_NODE_VERSION", &node.generation.to_string()),
			("RIVETKIT_RUNTIME", "wasm"),
			("PORT", &APP_PORT.to_string()),
		] {
			environment.insert(name.to_owned(), value.to_owned());
		}
		let config = json!({
			"environment": environment,
			"limits": { "jsRuntime": {
				"v8HeapLimitMb": state.config.vm.memory_mb,
				// The default CPU budget would stop a node after 30 s of work.
				"cpuTimeLimitMs": 0,
			} },
			"permissions": { "network": network_permission(state.config.vm.network) },
			"networkExemptEndpoint": exempt_endpoint(&self.deps.engine_endpoint)?,
			"software": [{
				"url": (self.deps.release_url)(digest)?,
				"digest": digest,
			}],
			"logSink": {
				"actor": { "name": LOGS_ACTOR, "key": [self.app_id] },
				"action": "append",
				"labels": { "source": "node", "node": node.id, "release": node.release },
			},
			// A crash is seen at once, not at the next lease renewal.
			"exitSink": {
				"actor": { "name": APP_ACTOR, "key": [self.app_id] },
				"action": "nodeExited",
				"labels": { "node": node.id },
			},
			"shutdownGraceMs": SHUTDOWN_GRACE_MS,
		});

		let key = vm_key(self.app_id, &node.id);
		// The lease comes first: a VM whose spawn never happens ends when
		// the lease does.
		let lease = self
			.deps
			.vms
			.call(
				&key,
				Some(&config),
				"v1.vm.lease",
				json!({ "ttlMs": LEASE_MS }),
			)
			.await
			.context("start the node's VM")?;
		if lease["processes"].as_u64().unwrap_or(0) > 0 {
			bail!("the VM already runs a process from a boot that was cut short");
		}
		// The VM is up with the release's package mounted in it.
		tracing::debug!(
			step = "node.vm_ready",
			app_id = self.app_id,
			node_id = node.id,
			elapsed_ms = self.now() - started,
			"cold path"
		);
		let pid = self
			.deps
			.vms
			.call(
				&key,
				None,
				"v1.process.spawn",
				json!({
					"command": "node",
					"args": [format!("/opt/agentos/pkgs/{PACKAGE_NAME}/{}/{entry}", node.release)],
				}),
			)
			.await
			.context("spawn the app")?;
		tracing::debug!(
			step = "node.process_spawned",
			app_id = self.app_id,
			node_id = node.id,
			elapsed_ms = self.now() - started,
			"cold path"
		);
		Ok(pid)
	}

	async fn signal(&self, node: &Node) {
		let Some(pid) = &node.pid else {
			return;
		};
		if let Err(error) = self
			.deps
			.vms
			.call(
				&vm_key(self.app_id, &node.id),
				None,
				"v1.process.signal",
				json!({ "process": pid, "signal": "SIGTERM" }),
			)
			.await
		{
			tracing::debug!(?error, node_id = node.id, "node was not signaled");
		}
	}

	async fn destroy_vm(&self, node_id: &str) {
		vms::destroy(self.deps.vms.as_ref(), &vm_key(self.app_id, node_id)).await;
	}
}

/// What the app's code in a VM may reach beyond the Engine.
pub(crate) fn network_permission(network: Network) -> &'static str {
	match network {
		Network::Allow => "allow",
		Network::Deny => "deny",
	}
}

/// The Engine's host and port, which every VM of an app reaches whatever its
/// network setting.
pub(crate) fn exempt_endpoint(engine_endpoint: &str) -> Result<Value> {
	let url = reqwest::Url::parse(engine_endpoint).context("parse the Engine's endpoint")?;
	Ok(json!({
		"host": url.host_str().context("the Engine's endpoint has no host")?,
		"port": url
			.port_or_known_default()
			.context("the Engine's endpoint has no port")?,
	}))
}

fn same_bytes(a: &[u8], b: &[u8]) -> bool {
	// Every byte is compared, so the time tells nothing about where they differ.
	a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0
}

fn random_uuid() -> String {
	let mut bytes = [0u8; 16];
	getrandom::fill(&mut bytes).expect("the system gives random bytes");
	// Version 4, variant 1.
	bytes[6] = (bytes[6] & 0x0f) | 0x40;
	bytes[8] = (bytes[8] & 0x3f) | 0x80;
	let hex = hex::encode(bytes);
	format!(
		"{}-{}-{}-{}-{}",
		&hex[0..8],
		&hex[8..12],
		&hex[12..16],
		&hex[16..20],
		&hex[20..32]
	)
}

#[cfg(test)]
#[path = "../tests/unit/nodes.rs"]
mod tests;
