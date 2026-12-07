//! An app's nodes: the VMs that run its actors. The app actor boots them when
//! the Engine asks for more, drains them when it asks for fewer, and replaces
//! them when the release or their config changes.

use anyhow::{bail, Context, Result};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::app::{App, AppState, Network, Scaling};
use crate::engine::{Grant, GrantTarget, TokenRequest};
use crate::error::user_error;
use crate::names::{LOGS_ACTOR, POOL};
use crate::release::{Release, PACKAGE_NAME};
use crate::vms;

/// How long a VM lives without a renewal of its lease.
const LEASE_MS: u64 = 90_000;
const RENEW_EVERY_MS: i64 = 30_000;
/// After its process is spawned, a node is looked for in the pool at these
/// times. One still missing at the last is given up. A draining node's
/// process is given the same times to exit.
const CHECKS_MS: [i64; 5] = [2_000, 5_000, 10_000, 20_000, 30_000];
const GIVE_UP_MS: i64 = CHECKS_MS[CHECKS_MS.len() - 1];
const BACKOFF_START_MS: i64 = 5_000;
const BACKOFF_MAX_MS: i64 = 300_000;
/// A node that stays ready this long was a good boot.
const STABLE_MS: i64 = 60_000;
/// The longest token the Engine mints.
const NODE_TOKEN_SECONDS: u64 = 86_400;
/// A node's replacement starts early enough that the node is gone before it
/// is 23 hours old, an hour before its token ends.
const REPLACE_AGE_MS: i64 = 23 * 3_600_000 - 2 * 60_000;
/// How long a node's process gets after SIGTERM when its VM is destroyed.
const SHUTDOWN_GRACE_MS: u32 = 15_000;
/// The port an app serves HTTP on.
pub(crate) const APP_PORT: u16 = 3000;
/// The most rounds of work one step does before it waits for the next tick.
const MAX_ROUNDS: usize = 8;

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
}

/// How long a release that failed to boot waits before its next boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Backoff {
	pub delay_ms: i64,
	pub until_ms: i64,
}

/// What the Engine last asked for and the app has not acted on yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Asked {
	pub desired_nodes: u32,
	pub drain: Vec<String>,
}

/// The Engine's request to an app's desired nodes URL, with the URL's key.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetDesiredNodes {
	pub key: String,
	/// The namespace and pool the count is for, as the Engine sent them.
	pub namespace: String,
	pub pool: String,
	pub desired_nodes: u32,
	/// Node keys, the one with the fewest actors first.
	#[serde(default)]
	pub drain: Vec<String>,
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
	/// The nodes that count toward what the Engine asked for.
	fn live(&self) -> usize {
		self.nodes
			.iter()
			.filter(|node| node.state != NodeState::Draining && !node.retiring)
			.count()
	}

	fn add_node(&mut self, now: i64) {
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
		});
	}

	/// Doubles the release's boot delay, from 5 s up to 5 min. Nodes that
	/// fail together count once.
	fn back_off(&mut self, release: &str, now: i64) {
		let delay_ms = match self.backoff.get(release) {
			Some(backoff) if backoff.until_ms > now => return,
			Some(backoff) => (backoff.delay_ms * 2).min(BACKOFF_MAX_MS),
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

	/// Takes what the Engine asked for: boots up to the count, and drains
	/// down to it only nodes the Engine named.
	fn want(&mut self, asked: &Asked, now: i64) {
		if self.active_release.is_none() {
			return;
		}
		let Scaling {
			min_nodes,
			max_nodes,
			..
		} = self.config.scaling;
		let target = asked.desired_nodes.clamp(min_nodes, max_nodes) as usize;
		while self.live() < target {
			self.add_node(now);
		}
		let ready = |node: &Node| node.state == NodeState::Ready && !node.retiring;
		let mut excess = self
			.nodes
			.iter()
			.filter(|node| ready(node))
			.count()
			.saturating_sub(target);
		for id in &asked.drain {
			if excess == 0 {
				break;
			}
			if let Some(node) = self
				.nodes
				.iter_mut()
				.find(|node| node.id == *id && ready(node))
			{
				node.drain(now);
				excess -= 1;
			}
		}
	}

	/// Brings the nodes in line with the config and the clock, and returns
	/// what that takes.
	fn plan(&mut self, now: i64) -> Work {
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
			// A node of an older generation, or near the end of its token,
			// is replaced: the new one first.
			let generation = self.generation;
			let mut replacements = 0;
			self.nodes.retain_mut(|node| {
				let stale = node.generation != generation || now - node.born_ms >= REPLACE_AGE_MS;
				if !stale || node.retiring || node.state == NodeState::Draining {
					return true;
				}
				replacements += 1;
				if node.state == NodeState::Booting {
					// It runs no actor yet, so it just goes.
					work.destroy.push(node.id.clone());
					return false;
				}
				node.retiring = true;
				true
			});
			for _ in 0..replacements {
				self.add_node(now);
			}
		}

		// The old nodes go once no new node is still on its way: each is
		// ready, or was given up.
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

		// minNodes holds whatever the Engine asks for.
		if self.active_release.is_some() {
			while self.live() < self.config.scaling.min_nodes as usize {
				self.add_node(now);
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
	}

	/// A node's VM or process did not start.
	fn boot_failed(&mut self, id: &str, now: i64) {
		if let Some(index) = self.nodes.iter().position(|node| node.id == id) {
			let node = self.nodes.remove(index);
			self.back_off(&node.release, now);
		}
	}

	/// The Engine listed the pool's connected nodes. Returns the nodes given
	/// up, whose VMs must be destroyed.
	fn checked(&mut self, connected: &[String], now: i64) -> Vec<String> {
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
			failed.push(node.release.clone());
			false
		});
		for release in failed {
			self.back_off(&release, now);
		}
		given_up
	}

	/// A VM answered its lease renewal with a running process, or did not.
	/// Returns whether the node was removed.
	fn renewed(&mut self, id: &str, alive: bool, now: i64) -> bool {
		let Some(index) = self.nodes.iter().position(|node| node.id == id) else {
			return false;
		};
		let stable = |node: &Node| node.ready_ms.is_some_and(|ready| now - ready >= STABLE_MS);
		if alive {
			let node = &self.nodes[index];
			if node.state == NodeState::Ready && stable(node) {
				self.backoff.remove(&node.release);
			}
			return false;
		}
		let node = self.nodes.remove(index);
		// A draining node's process was told to exit. Any other exit before
		// the node was stable is a boot that failed.
		if node.state != NodeState::Draining && !stable(&node) {
			self.back_off(&node.release, now);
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

impl Node {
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

impl App<'_> {
	/// The Engine says how many nodes the app's pool needs. The next step
	/// acts on it. An app that is being deleted refuses, and boots nothing.
	pub(crate) fn set_desired_nodes(&self, input: SetDesiredNodes) -> Result<()> {
		let state = self.created()?;
		if !same_bytes(input.key.as_bytes(), state.desired_nodes_key.as_bytes()) {
			return Err(user_error("forbidden", "the desired nodes key is wrong"));
		}
		if input.namespace != self.namespace() || input.pool != POOL {
			return Err(user_error(
				"invalid_pool",
				format!(
					"pool {} of namespace {} is not this app's",
					input.pool, input.namespace
				),
			));
		}
		let desired_nodes = input.desired_nodes;
		self.change_state(|state| {
			state.asked = Some(Asked {
				desired_nodes: input.desired_nodes,
				drain: input.drain,
			});
		});
		tracing::debug!(
			step = "app.set_desired_nodes",
			app_id = self.app_id,
			desired_nodes,
			"cold path"
		);
		Ok(())
	}

	/// Does the node work that is due. Returns when the next step is due, if
	/// the app has a node that needs one.
	pub(crate) async fn step(&self) -> Option<i64> {
		let _step = self.stepping.lock().await;
		let state = self.store.get();
		if state.deleting {
			return None;
		}
		let started = self.now();
		tracing::debug!(step = "app.step_start", app_id = self.app_id, "cold path");
		if state.asked.is_some() {
			// What is recorded as running may be gone, and then counting it
			// would boot too few. Look at every VM first.
			let now = self.now();
			let leased = self.change_state(|state| {
				state.renewed_ms = now;
				state
					.nodes
					.iter()
					.filter(|node| node.spawned_ms.is_some())
					.cloned()
					.collect::<Vec<_>>()
			});
			self.renew(&leased).await;
			let now = self.now();
			self.change_state(|state| {
				if let Some(asked) = state.asked.take() {
					state.want(&asked, now);
				}
			});
		}
		for _ in 0..MAX_ROUNDS {
			let now = self.now();
			let work = self.change_state(|state| state.plan(now));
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
		if work.check_ready {
			match self.deps.engine.list_pool_nodes(&self.namespace()).await {
				Ok(nodes) => {
					let connected: Vec<String> = nodes
						.into_iter()
						.filter(|node| node.connected && !node.stopping)
						.map(|node| node.key)
						.collect();
					let now = self.now();
					let given_up = self.change_state(|state| state.checked(&connected, now));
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
		self.renew(&work.renew).await;
	}

	/// Renews each node's lease. A node whose VM does not answer, or runs no
	/// process, is removed.
	async fn renew(&self, nodes: &[Node]) {
		join_all(nodes.iter().map(|node| async move {
			let lease = self
				.deps
				.vms
				.call(
					&vm_key(self.app_id, &node.id),
					None,
					"v1.vm.lease",
					json!({ "ttlMs": LEASE_MS }),
				)
				.await;
			let alive = match &lease {
				Ok(lease) => lease["processes"].as_u64().unwrap_or(0) > 0,
				Err(error) => {
					tracing::debug!(?error, node_id = node.id, "node's VM did not answer");
					false
				}
			};
			let now = self.now();
			if self.change_state(|state| state.renewed(&node.id, alive, now)) {
				self.destroy_vm(&node.id).await;
			}
		}))
		.await;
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
				"url": format!("{}/{digest}", self.deps.artifact_url_base.trim_end_matches('/')),
				"digest": digest,
			}],
			"logSink": {
				"actor": { "name": LOGS_ACTOR, "key": [self.app_id] },
				"action": "append",
				"labels": { "source": "node", "node": node.id, "release": node.release },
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
