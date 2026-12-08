use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use anyhow::anyhow;
use futures_util::future::join_all;

use super::*;
use crate::app::tests::{error_code, Harness, StubEngine, StubVms, VmCall};
use crate::app::{ConfigInput, Store};

const REPLACE_AGE_MS: i64 = crate::DEFAULT_NODE_REPLACE_AGE_MS as i64;

/// The VMs of the stub: which run a process, and which were destroyed.
#[derive(Default)]
struct World {
	running: BTreeSet<String>,
	/// The exit code of each node's app that exited.
	exits: BTreeMap<String, i64>,
	destroyed: Vec<String>,
	signaled: Vec<String>,
	/// A spawn fails while this is set.
	spawn_fails: bool,
	/// No VM answers while this is set.
	unreachable: bool,
}

struct Fixture {
	harness: Harness,
	world: Arc<Mutex<World>>,
}

/// The Engine lists every node whose app runs as connected.
fn connect_all(world: &Mutex<World>, engine: &StubEngine) {
	*engine.connected.lock().unwrap() = world.lock().unwrap().running.iter().cloned().collect();
}

impl Fixture {
	/// An app with one built release that serves.
	async fn new() -> Self {
		let world = Arc::new(Mutex::new(World::default()));
		let vms = world.clone();
		let harness = Harness::with_vms(StubVms::new(move |call: &VmCall| {
			let node = call.key[2].clone();
			let mut world = vms.lock().unwrap();
			if world.unreachable {
				return Err(anyhow!("error sending request: connection refused"));
			}
			match call.action.as_str() {
				"v1.vm.lease" if call.input["ttlMs"] == 0 => {
					world.running.remove(&node);
					world.destroyed.push(node);
					Ok(json!({ "expiresAtMs": null, "processes": 0 }))
				}
				// Only a call that may create the VM reaches one that is gone.
				"v1.vm.lease" if world.destroyed.contains(&node) && call.config.is_none() => {
					Err(anyhow!(
						"action failed (actor/not_found): The actor does not exist or was destroyed., metadata=None"
					))
				}
				"v1.vm.lease" => Ok(json!({
					"expiresAtMs": 1,
					"processes": u32::from(world.running.contains(&node)),
				})),
				"v1.process.spawn" if world.spawn_fails => Err(anyhow!("spawn failed")),
				"v1.process.spawn" => {
					world.running.insert(node);
					Ok(json!({ "generation": 1, "pid": 7 }))
				}
				"v1.process.signal" => {
					world.signaled.push(node);
					Ok(Value::Null)
				}
				"v1.process.list" => {
					let running = world.running.contains(&node);
					let exit = world.exits.get(&node);
					// A VM that started again has no record of the app.
					if !running && exit.is_none() {
						return Ok(json!([]));
					}
					let mut app = json!({
						"process": { "generation": 1, "pid": 7 },
						"command": "node",
						"args": [],
						"running": running,
						"startedAtMs": 1,
					});
					if let Some(code) = exit {
						app["exit"] = json!({ "exitCode": code });
					}
					Ok(json!([app]))
				}
				other => panic!("unexpected action {other}"),
			}
		}));
		harness
			.app()
			.create(ConfigInput {
				env: Some([("LOG_LEVEL".to_owned(), "info".to_owned())].into()),
				..ConfigInput::default()
			})
			.await
			.unwrap();
		harness.deploy("a", true).await;
		Self { harness, world }
	}

	fn now(&self) -> i64 {
		self.harness.clock.load(Ordering::SeqCst)
	}

	fn advance(&self, ms: i64) {
		self.harness.clock.fetch_add(ms, Ordering::SeqCst);
	}

	fn request(&self) -> ScaleUp {
		ScaleUp {
			key: self.harness.state().scale_up_key,
			load: None,
		}
	}

	/// The Engine found no node for an actor and asks for one.
	async fn scale_up(&self) -> Result<()> {
		self.harness.app().scale_up(self.request()).await
	}

	async fn step(&self) -> Option<i64> {
		self.harness.app().step().await
	}

	fn nodes(&self) -> Vec<Node> {
		self.harness.state().nodes
	}

	fn ids(&self, state: NodeState) -> Vec<String> {
		self.nodes()
			.into_iter()
			.filter(|node| node.state == state)
			.map(|node| node.id)
			.collect()
	}

	/// The nodes whose app was spawned, in order.
	fn spawned(&self) -> Vec<String> {
		self.harness
			.vms
			.calls()
			.into_iter()
			.filter(|call| call.action == "v1.process.spawn")
			.map(|call| call.key[2].clone())
			.collect()
	}

	/// How often the Engine was asked for the pool's nodes.
	fn lists(&self) -> usize {
		self.harness
			.engine
			.calls()
			.iter()
			.filter(|call| *call == "list_pool_nodes")
			.count()
	}

	fn pauses(&self) -> i64 {
		self.harness.pauses.load(Ordering::SeqCst)
	}

	fn connect_all(&self) {
		connect_all(&self.world, &self.harness.engine);
	}

	/// The envoy of every node whose app runs connects during the wait
	/// that is `pauses` waits from now.
	fn connect_after(&self, pauses: i64) {
		let at = self.pauses() + pauses;
		let (world, engine) = (self.world.clone(), self.harness.engine.clone());
		*self.harness.on_pause.lock().unwrap() = Some(Box::new(move |count| {
			if count == at {
				connect_all(&world, &engine);
			}
		}));
	}

	/// No envoy connects from here on.
	fn connect_never(&self) {
		*self.harness.on_pause.lock().unwrap() = None;
	}

	/// Asks for a node and returns it once it is ready.
	async fn ready(&self) -> String {
		self.connect_after(1);
		self.scale_up().await.unwrap();
		let ready = self.ids(NodeState::Ready);
		assert_eq!(ready.len(), 1);
		ready[0].clone()
	}

	/// The node reached the pool's actor hint and asks for another node.
	async fn load(&self, sender: &str) -> Result<()> {
		let request = ScaleUp {
			load: Some(sender.to_owned()),
			..self.request()
		};
		self.harness.app().scale_up(request).await
	}

	/// Brings the app to this many ready nodes: the first by a request that
	/// found no node, each further one by a load request of the first.
	async fn ready_nodes(&self, count: usize) -> Vec<String> {
		let first = self.ready().await;
		for _ in 1..count {
			self.load(&first).await.unwrap();
			// The step after the request boots the node, and the node's
			// first check finds it connected.
			self.step().await;
			self.connect_all();
			self.advance(2_000);
			self.step().await;
		}
		let ready = self.ids(NodeState::Ready);
		assert_eq!(ready.len(), count);
		ready
	}

	/// The node's app exits with this code, and its envoy is gone with it.
	fn exit(&self, id: &str, code: i64) {
		let mut world = self.world.lock().unwrap();
		world.running.remove(id);
		world.exits.insert(id.to_owned(), code);
		self.harness
			.engine
			.connected
			.lock()
			.unwrap()
			.retain(|key| key != id);
	}

	/// The node's VM starts again, as it does with its Services process: it
	/// runs no app and has no record of one.
	fn restart_vm(&self, id: &str) {
		self.world.lock().unwrap().running.remove(id);
		self.harness
			.engine
			.connected
			.lock()
			.unwrap()
			.retain(|key| key != id);
	}

	/// The node's VM is gone: its lease ran out, and its actor destroyed
	/// itself.
	fn lose_vm(&self, id: &str) {
		self.restart_vm(id);
		self.world.lock().unwrap().destroyed.push(id.to_owned());
	}

	/// The node's VM reports that a process exited, as its exit sink does.
	async fn report_exit(&self, id: &str, pid: u32, status: Value) -> bool {
		self.harness
			.app()
			.node_exited(NodeExited {
				labels: [("node".to_owned(), id.to_owned())].into(),
				process: json!({ "generation": 1, "pid": pid }),
				status,
			})
			.await
			.unwrap()
	}

	fn destroyed(&self) -> Vec<String> {
		self.world.lock().unwrap().destroyed.clone()
	}

	fn signaled(&self) -> Vec<String> {
		self.world.lock().unwrap().signaled.clone()
	}
}

#[tokio::test]
async fn a_wrong_key_is_refused() {
	let fixture = Fixture::new().await;
	let key = fixture.harness.state().scale_up_key;
	for wrong in [String::new(), "0".repeat(64), key[1..].to_owned()] {
		let error = fixture
			.harness
			.app()
			.scale_up(ScaleUp {
				key: wrong,
				load: None,
			})
			.await
			.unwrap_err();
		assert_eq!(error_code(&error), "user.forbidden");
	}
	assert_eq!(fixture.step().await, None);
	assert!(fixture.nodes().is_empty());
	assert!(fixture.harness.vms.calls().is_empty());
}

#[tokio::test]
async fn a_scale_up_boots_one_node_and_answers_once_the_engine_lists_it() {
	let fixture = Fixture::new().await;
	assert!(fixture.nodes().is_empty());
	let started = fixture.now();

	// The node's envoy connects during the third wait.
	fixture.connect_after(3);
	fixture.scale_up().await.unwrap();

	// The Engine was asked every ten milliseconds while the node booted, and
	// the request was answered by the first look that found the node.
	assert_eq!(fixture.pauses(), 3);
	assert_eq!(fixture.lists(), 4);
	assert_eq!(fixture.now() - started, 30);
	assert_eq!(fixture.spawned().len(), 1);
	let nodes = fixture.nodes();
	assert_eq!(nodes.len(), 1);
	assert_eq!(nodes[0].state, NodeState::Ready);
	assert_eq!(nodes[0].ready_ms, Some(started + 30));

	// The boot took the VM's lease. A step renews it thirty seconds later.
	assert_eq!(fixture.step().await, Some(started + 30_000));
}

#[tokio::test]
async fn scale_ups_that_arrive_together_share_one_boot() {
	let fixture = Fixture::new().await;
	fixture.connect_after(2);
	// One request for each actor that found no node.
	let apps: Vec<_> = (0..20).map(|_| fixture.harness.app()).collect();
	let answers = join_all(apps.iter().map(|app| app.scale_up(fixture.request()))).await;

	assert!(answers.iter().all(Result::is_ok));
	assert_eq!(fixture.spawned().len(), 1);
	assert_eq!(fixture.nodes().len(), 1);
	// Only the request that booted the node asked the Engine about it.
	assert_eq!(fixture.lists(), 3);
}

#[tokio::test]
async fn a_scale_up_for_a_connected_node_boots_nothing() {
	let fixture = Fixture::new().await;
	let node = fixture.ready().await;
	let lists = fixture.lists();

	// A later request finds the node the Engine still lists.
	fixture.advance(5_000);
	fixture.scale_up().await.unwrap();
	assert_eq!(fixture.lists(), lists + 1);
	assert_eq!(fixture.spawned(), std::slice::from_ref(&node));
	assert_eq!(fixture.ids(NodeState::Ready), [node]);
	assert!(fixture.destroyed().is_empty());
}

#[tokio::test]
async fn a_node_that_left_on_its_idle_exit_is_dropped_and_the_next_scale_up_boots_another() {
	let fixture = Fixture::new().await;
	let first = fixture.ready().await;

	// The node ran no actor for its idle exit time: it left the pool and
	// its app exited with code 0, twenty seconds after it became ready.
	fixture.advance(20_000);
	fixture.exit(&first, 0);

	// The next actor call finds no node, and the Engine asks for one.
	fixture.connect_after(1);
	fixture.scale_up().await.unwrap();
	assert_eq!(fixture.destroyed(), std::slice::from_ref(&first));
	let ready = fixture.ids(NodeState::Ready);
	assert_eq!(ready.len(), 1);
	assert_ne!(ready[0], first);
	assert_eq!(fixture.spawned(), [first, ready[0].clone()]);
	// Leaving by itself is not a failed boot, however soon it comes.
	assert!(fixture.harness.state().backoff.is_empty());
}

#[tokio::test]
async fn a_node_that_left_the_pool_while_its_app_still_runs_is_drained_and_another_boots_at_once() {
	let fixture = Fixture::new().await;
	let first = fixture.ready().await;

	// The node announced its idle exit: the Engine no longer lists it, and
	// its app stays a moment to refuse late starts.
	fixture.advance(20_000);
	fixture.harness.engine.connected.lock().unwrap().clear();
	let pauses = fixture.pauses();

	// The request does not wait for the old app to exit.
	fixture.connect_after(1);
	fixture.scale_up().await.unwrap();
	assert_eq!(fixture.pauses(), pauses + 1);
	assert_eq!(
		fixture.ids(NodeState::Draining),
		std::slice::from_ref(&first)
	);
	assert_eq!(fixture.signaled(), std::slice::from_ref(&first));
	let ready = fixture.ids(NodeState::Ready);
	assert_eq!(ready.len(), 1);
	assert_eq!(fixture.spawned(), [first.clone(), ready[0].clone()]);
	assert!(fixture.destroyed().is_empty());

	// The old app exits, and its VM goes at the node's next check.
	fixture.exit(&first, 0);
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.destroyed(), [first]);
	assert_eq!(fixture.ids(NodeState::Ready), ready);
	assert!(fixture.harness.state().backoff.is_empty());
}

#[tokio::test]
async fn a_node_that_lost_its_connection_and_is_still_listed_is_waited_for() {
	let fixture = Fixture::new().await;
	let node = fixture.ready().await;

	// The node's connection dropped. The Engine lists it until its
	// heartbeat runs out, and its app still runs.
	fixture.advance(20_000);
	fixture.harness.engine.connected.lock().unwrap().clear();
	*fixture.harness.engine.disconnected.lock().unwrap() = vec![node.clone()];

	// It reconnects during the second wait.
	let at = fixture.pauses() + 2;
	let engine = fixture.harness.engine.clone();
	let key = node.clone();
	*fixture.harness.on_pause.lock().unwrap() = Some(Box::new(move |count| {
		if count == at {
			engine.disconnected.lock().unwrap().clear();
			*engine.connected.lock().unwrap() = vec![key.clone()];
		}
	}));
	fixture.scale_up().await.unwrap();
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&node));
	assert_eq!(fixture.spawned(), [node]);
	assert!(fixture.signaled().is_empty());
	assert!(fixture.destroyed().is_empty());
}

#[tokio::test]
async fn the_lease_renewal_finds_a_node_that_left_and_its_vm_goes() {
	let fixture = Fixture::new().await;
	let booted = fixture.now();
	let node = fixture.ready().await;
	assert_eq!(fixture.step().await, Some(booted + 30_000));

	// Nothing calls the app again after its node left.
	fixture.exit(&node, 0);
	fixture
		.harness
		.clock
		.store(booted + 30_000, Ordering::SeqCst);
	// With no node there is no next step: the app is back at zero.
	assert_eq!(fixture.step().await, None);
	assert!(fixture.nodes().is_empty());
	assert_eq!(fixture.destroyed(), [node]);
	assert!(fixture.harness.state().backoff.is_empty());
}

#[tokio::test]
async fn a_lease_renewal_that_fails_keeps_the_node() {
	let fixture = Fixture::new().await;
	let booted = fixture.now();
	let node = fixture.ready().await;

	// No VM answers for two renewals. The lease lasts three, so the node,
	// which may well run, is kept and asked again.
	fixture.world.lock().unwrap().unreachable = true;
	for renewal in 1..=2 {
		fixture
			.harness
			.clock
			.store(booted + renewal * 30_000, Ordering::SeqCst);
		assert_eq!(fixture.step().await, Some(booted + (renewal + 1) * 30_000));
		assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&node));
	}
	assert!(fixture.destroyed().is_empty());
	assert!(fixture.harness.state().backoff.is_empty());

	// The VM answers again, and nothing has changed.
	fixture.world.lock().unwrap().unreachable = false;
	fixture.advance(30_000);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&node));

	// A VM whose lease ran out is gone. The node was connected, so it is
	// booted again under its key, in a new VM.
	fixture.lose_vm(&node);
	fixture.advance(30_000);
	fixture.step().await;
	let nodes: Vec<String> = fixture.nodes().into_iter().map(|node| node.id).collect();
	assert_eq!(nodes, std::slice::from_ref(&node));
	assert_eq!(fixture.spawned(), [node.clone(), node]);
	assert!(fixture.harness.state().backoff.is_empty());
}

#[tokio::test]
async fn a_node_whose_app_exits_before_it_connects_ends_the_scale_up_at_its_next_check() {
	let fixture = Fixture::new().await;
	let release = fixture.harness.state().active_release.unwrap();
	let started = fixture.now();
	// The app crashes while it starts, before its envoy connects.
	let world = fixture.world.clone();
	*fixture.harness.on_pause.lock().unwrap() = Some(Box::new(move |count| {
		if count == 3 {
			let mut world = world.lock().unwrap();
			let id = world.running.pop_first().unwrap();
			world.exits.insert(id, 1);
		}
	}));

	// The request does not wait its thirty seconds for a node that cannot
	// come: it looks at the app two seconds after the spawn.
	let error = fixture.scale_up().await.unwrap_err();
	assert_eq!(error_code(&error), "user.node_unavailable");
	assert_eq!(fixture.now() - started, 2_000);
	assert!(fixture.nodes().is_empty());
	assert_eq!(fixture.destroyed(), fixture.spawned());
	// It was a boot that failed.
	assert_eq!(fixture.harness.state().backoff[&release].delay_ms, 5_000);
}

#[tokio::test]
async fn a_connected_node_whose_vm_started_again_is_booted_again_under_its_key_with_no_delay() {
	let fixture = Fixture::new().await;
	let first = fixture.ready().await;

	// Services restarts ten seconds after the node became ready. The VM
	// starts again with it, and no longer knows the app it ran.
	fixture.advance(10_000);
	fixture.restart_vm(&first);

	// That says nothing about the release. The next request boots the node
	// again in its VM, under the same key, so its envoy can tell the Engine
	// that the node's actors are stopped.
	fixture.connect_after(1);
	fixture.scale_up().await.unwrap();
	assert!(fixture.harness.state().backoff.is_empty());
	assert!(fixture.destroyed().is_empty());
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&first));
	assert_eq!(fixture.spawned(), [first.clone(), first.clone()]);

	// A node that was still booting is not: a request that finds it long
	// after its spawn asks its VM, gives it up and boots another.
	fixture.connect_never();
	fixture.harness.store.change(&mut |state| {
		state.nodes[0].state = NodeState::Booting;
		state.nodes[0].ready_ms = None;
	});
	fixture.advance(120_000);
	fixture.restart_vm(&first);
	fixture.connect_after(1);
	fixture.scale_up().await.unwrap();
	assert!(fixture.harness.state().backoff.is_empty());
	assert_eq!(fixture.destroyed(), std::slice::from_ref(&first));
	let ready = fixture.ids(NodeState::Ready);
	assert_eq!(ready.len(), 1);
	assert_ne!(ready[0], first);
	assert_eq!(fixture.spawned().len(), 3);
}

#[tokio::test]
async fn after_a_services_restart_every_connected_node_is_booted_again_under_its_key() {
	let fixture = Fixture::new().await;
	let nodes = fixture.ready_nodes(3).await;
	let spawned = fixture.spawned().len();

	// Services is killed and its VMs go with it. When the app's actor runs
	// again, the request that found no node boots all three under their
	// keys, and answers once one of them is listed.
	fixture.advance(45_000);
	for node in &nodes {
		fixture.restart_vm(node);
	}
	fixture.connect_after(1);
	fixture.scale_up().await.unwrap();
	let mut ready = fixture.ids(NodeState::Ready);
	ready.sort();
	let mut expected = nodes.clone();
	expected.sort();
	assert_eq!(ready, expected);
	assert_eq!(fixture.spawned().len(), spawned + 3);
	assert!(fixture.destroyed().is_empty());
	assert!(fixture.harness.state().backoff.is_empty());

	// A VM that is lost again within five seconds of that is not booted
	// again: its node is dropped, as before, and the app keeps the others.
	fixture.advance(2_000);
	fixture.restart_vm(&nodes[0]);
	fixture.connect_all();
	fixture
		.harness
		.store
		.change(&mut |state| state.renewed_ms = 0);
	fixture.step().await;
	assert_eq!(fixture.destroyed(), std::slice::from_ref(&nodes[0]));
	assert_eq!(fixture.ids(NodeState::Ready).len(), 2);
	assert!(!fixture.nodes().iter().any(|node| node.id == nodes[0]));
}

#[tokio::test]
async fn a_connected_node_whose_vm_does_not_answer_yet_is_asked_again_and_not_drained() {
	let fixture = Fixture::new().await;
	let first = fixture.ready().await;

	// Services was killed. The Engine no longer lists the node, and its VM
	// does not answer at first, while the VMs' actors move to the Services
	// process that started again. Then the VM answers, with no app.
	fixture.advance(45_000);
	fixture.restart_vm(&first);
	fixture.world.lock().unwrap().unreachable = true;
	let (world, engine) = (fixture.world.clone(), fixture.harness.engine.clone());
	let at = fixture.pauses() + 1;
	*fixture.harness.on_pause.lock().unwrap() = Some(Box::new(move |count| {
		if count == at {
			world.lock().unwrap().unreachable = false;
		}
		if count == at + 1 {
			connect_all(&world, &engine);
		}
	}));

	// The node is not drained on the look that could not ask its VM. It is
	// booted again under its key once the VM answers.
	fixture.scale_up().await.unwrap();
	assert!(fixture.signaled().is_empty());
	assert!(fixture.destroyed().is_empty());
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&first));
	assert_eq!(fixture.spawned(), [first.clone(), first]);
}

#[tokio::test]
async fn a_node_that_was_booting_when_its_vm_started_again_is_given_up_with_no_delay() {
	let fixture = Fixture::new().await;
	let first = fixture.ready().await;
	// A load request adds a second node. Its app is spawned, and nothing
	// has seen it connected yet.
	fixture.load(&first).await.unwrap();
	fixture.step().await;
	let booting = fixture.ids(NodeState::Booting);
	assert_eq!(booting.len(), 1);

	// Services is away for longer than a node gets to connect, and both
	// VMs start again with it.
	fixture.advance(47_000);
	fixture.restart_vm(&first);
	fixture.restart_vm(&booting[0]);

	// The step that finds them asks each VM before it gives a node up. No
	// VM says that the release failed to boot. The node that never
	// connected goes, and the connected one is booted again under its key.
	fixture.step().await;
	assert!(fixture.harness.state().backoff.is_empty());
	assert_eq!(fixture.destroyed(), booting);
	assert_eq!(
		fixture.ids(NodeState::Booting),
		std::slice::from_ref(&first)
	);
	assert_eq!(fixture.spawned().len(), 3);

	// So the next request finds it.
	fixture.connect_after(1);
	fixture.scale_up().await.unwrap();
	assert_eq!(fixture.ids(NodeState::Ready), [first]);
	assert_eq!(fixture.spawned().len(), 3);
}

#[tokio::test]
async fn a_booting_node_whose_vm_does_not_answer_is_given_up_with_no_delay() {
	let fixture = Fixture::new().await;
	let first = fixture.ready().await;
	fixture.load(&first).await.unwrap();
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Booting).len(), 1);

	// No VM answers when the node's time to connect is over, as while the
	// VMs' actors move to a Services process that started again.
	fixture.advance(47_000);
	fixture.world.lock().unwrap().unreachable = true;
	fixture.step().await;

	// The node that never connected goes. Whether its release boots is not
	// known, so the release does not wait. The node that was connected is
	// kept, as after any renewal that failed.
	assert!(fixture.ids(NodeState::Booting).is_empty());
	assert_eq!(fixture.ids(NodeState::Ready), [first]);
	assert!(fixture.harness.state().backoff.is_empty());
}

#[tokio::test]
async fn a_connected_node_whose_vm_is_gone_is_booted_again_under_its_key_with_no_delay() {
	let fixture = Fixture::new().await;
	let first = fixture.ready().await;

	// Nothing renewed the VM's lease in time, as when the Engine was away
	// for a while, and the VM is gone ten seconds after its node was ready.
	fixture.advance(10_000);
	fixture.lose_vm(&first);

	// That says nothing about the release: the request boots the node again
	// under its key, in a new VM.
	fixture.connect_after(1);
	fixture.scale_up().await.unwrap();
	assert!(fixture.harness.state().backoff.is_empty());
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&first));
	assert_eq!(fixture.spawned(), [first.clone(), first]);
}

#[tokio::test]
async fn the_lease_is_taken_before_the_spawn() {
	let fixture = Fixture::new().await;
	fixture.ready().await;
	let node = fixture.nodes().remove(0);
	let release = fixture.harness.state().active_release.unwrap();

	let calls = fixture.harness.vms.calls();
	assert_eq!(
		calls
			.iter()
			.map(|call| call.action.as_str())
			.collect::<Vec<_>>(),
		["v1.vm.lease", "v1.process.spawn"]
	);
	assert!(calls
		.iter()
		.all(|call| call.key == ["dynamic-apps", "acme", node.id.as_str()]));
	assert_eq!(calls[0].input, json!({ "ttlMs": 90_000 }));
	// Only the lease may create the VM.
	assert!(calls[1].config.is_none());
	assert_eq!(
		calls[1].input,
		json!({
			"command": "node",
			"args": [format!("/opt/agentos/pkgs/dynamic-app/{release}/dist/main.mjs")],
		})
	);
	assert_eq!(
		calls[0].config.clone().unwrap(),
		json!({
			"environment": {
				"LOG_LEVEL": "info",
				"PORT": "3000",
				"RIVETKIT_RUNTIME": "wasm",
				"RIVET_ENDPOINT": "http://engine.test:6420",
				"RIVET_ENVOY_KEY": node.id,
				// The node's app exits once it has run no actor for a minute.
				"RIVET_EXPERIMENTAL_ENVOY_IDLE_EXIT_MS": "60000",
				"RIVET_NAMESPACE": "dynamic-app-acme",
				"RIVET_NODE_VERSION": "1",
				"RIVET_POOL": "default",
				"RIVET_TOKEN": "token",
			},
			"limits": { "jsRuntime": { "v8HeapLimitMb": 128, "cpuTimeLimitMs": 0 } },
			"permissions": { "network": "deny" },
			"networkExemptEndpoint": { "host": "engine.test", "port": 6420 },
			"software": [{
				"url": "http://store.test/sha256:a",
				"digest": "sha256:a",
			}],
			"logSink": {
				"actor": { "name": "dynamicApps.logs", "key": ["acme"] },
				"action": "append",
				"labels": { "source": "node", "node": node.id, "release": release },
			},
			// The app's actor hears of a crash at once.
			"exitSink": {
				"actor": { "name": "dynamicApps.app", "key": ["acme"] },
				"action": "nodeExited",
				"labels": { "node": node.id },
			},
			"shutdownGraceMs": 15_000,
		})
	);
	// The node's token lasts a day and only lets it connect as a node.
	assert_eq!(
		fixture.harness.engine.tokens.lock().unwrap()[0],
		TokenRequest {
			namespace: "dynamic-app-acme".to_owned(),
			duration: 86_400,
			grants: vec![Grant::new("node", GrantTarget::Any, &["create"])],
		}
	);
	// The id is a UUID, which the Engine wants of a node's key.
	assert_eq!(node.id.len(), 36);
	assert_eq!(node.id.as_bytes()[14], b'4');
}

#[tokio::test]
async fn a_vm_whose_spawn_fails_is_destroyed_and_the_scale_up_is_refused() {
	let fixture = Fixture::new().await;
	fixture.world.lock().unwrap().spawn_fails = true;

	let error = fixture.scale_up().await.unwrap_err();
	assert_eq!(error_code(&error), "user.node_unavailable");
	// The VM is destroyed, not left to its lease.
	assert_eq!(fixture.destroyed().len(), 1);
	assert!(fixture.nodes().is_empty());
	assert_eq!(fixture.pauses(), 0);
}

#[tokio::test]
async fn a_vm_that_does_not_start_is_tried_again_after_the_first_delay_each_time() {
	let fixture = Fixture::new().await;
	let release = fixture.harness.state().active_release.unwrap();
	// No VM starts, as while the release's package cannot be downloaded.
	fixture.world.lock().unwrap().spawn_fails = true;
	for attempt in 1..=6 {
		let error = fixture.scale_up().await.unwrap_err();
		assert_eq!(error_code(&error), "user.node_unavailable");
		assert_eq!(fixture.spawned().len(), attempt);
		// The app never ran, so the delay stays at its start.
		assert_eq!(fixture.harness.state().backoff[&release].delay_ms, 5_000);
		// A request inside the delay boots nothing.
		fixture.advance(4_999);
		fixture.scale_up().await.unwrap_err();
		assert_eq!(fixture.spawned().len(), attempt);
		fixture.advance(1);
	}

	// The VM starts again, and the next request has its node five seconds
	// after the last failure at most.
	fixture.world.lock().unwrap().spawn_fails = false;
	fixture.ready().await;
	assert_eq!(fixture.spawned().len(), 7);

	// A release that had failed to boot keeps the delay it had reached.
	let node = fixture.ids(NodeState::Ready).remove(0);
	fixture.advance(10_000);
	fixture.exit(&node, 1);
	fixture.scale_up().await.unwrap_err();
	assert_eq!(fixture.harness.state().backoff[&release].delay_ms, 10_000);
	fixture.advance(10_000);
	fixture.world.lock().unwrap().spawn_fails = true;
	fixture.scale_up().await.unwrap_err();
	assert_eq!(fixture.harness.state().backoff[&release].delay_ms, 10_000);
}

#[tokio::test]
async fn a_node_that_never_connects_is_destroyed_and_its_release_backs_off() {
	let fixture = Fixture::new().await;
	let release = fixture.harness.state().active_release.unwrap();
	let started = fixture.now();

	let error = fixture.scale_up().await.unwrap_err();
	assert_eq!(error_code(&error), "user.node_unavailable");
	// The request waited thirty seconds for the node and then gave it up.
	assert_eq!(fixture.now() - started, 30_000);
	// Every 10 ms for the first 3 s of the boot, then every 50 ms.
	assert_eq!(fixture.pauses(), 300 + 540);
	let id = fixture.spawned().remove(0);
	assert!(fixture.nodes().is_empty());
	assert_eq!(fixture.destroyed(), [id]);
	assert_eq!(
		fixture.harness.state().backoff[&release],
		Backoff {
			delay_ms: 5_000,
			until_ms: started + 35_000
		}
	);

	// The Engine asks again at once, for every actor that still waits. The
	// release waits out its delay first, and nothing is left to boot later.
	let error = fixture.scale_up().await.unwrap_err();
	assert_eq!(error_code(&error), "user.node_unavailable");
	assert_eq!(fixture.spawned().len(), 1);
	assert!(fixture.nodes().is_empty());
	assert_eq!(fixture.step().await, None);

	// A second failure doubles the delay. It never passes five minutes.
	for delay_ms in [10_000, 20_000, 40_000, 80_000, 160_000, 300_000, 300_000] {
		let until = fixture.harness.state().backoff[&release].until_ms;
		fixture.harness.clock.store(until, Ordering::SeqCst);
		fixture.scale_up().await.unwrap_err();
		assert_eq!(fixture.harness.state().backoff[&release].delay_ms, delay_ms);
	}
	assert_eq!(fixture.spawned().len(), 8);

	// A node that connects and stays for a minute clears the delay.
	let until = fixture.harness.state().backoff[&release].until_ms;
	fixture.harness.clock.store(until, Ordering::SeqCst);
	fixture.ready().await;
	fixture.advance(60_000);
	fixture.step().await;
	assert!(fixture.harness.state().backoff.is_empty());
}

#[tokio::test]
async fn a_node_that_crashes_right_after_ready_backs_its_release_off() {
	let fixture = Fixture::new().await;
	let release = fixture.harness.state().active_release.unwrap();
	let first = fixture.ready().await;

	// Its app crashes ten seconds after it became ready.
	fixture.advance(10_000);
	fixture.exit(&first, 1);
	let error = fixture.scale_up().await.unwrap_err();
	assert_eq!(error_code(&error), "user.node_unavailable");
	assert!(fixture.nodes().is_empty());
	assert_eq!(fixture.destroyed(), [first]);
	assert_eq!(fixture.harness.state().backoff[&release].delay_ms, 5_000);
	assert_eq!(fixture.spawned().len(), 1);

	// The delay over, the next request boots a node.
	fixture.advance(5_000);
	let second = fixture.ready().await;
	assert_eq!(fixture.spawned().len(), 2);

	// A crash after a minute of running is not a failed boot.
	fixture.advance(60_000);
	fixture.step().await;
	assert!(fixture.harness.state().backoff.is_empty());
	fixture.exit(&second, 1);
	fixture.advance(30_000);
	fixture.step().await;
	assert!(fixture.nodes().is_empty());
	assert!(fixture.harness.state().backoff.is_empty());
}

#[tokio::test]
async fn a_node_whose_process_crashes_is_booted_again_at_once_under_the_same_key() {
	let fixture = Fixture::new().await;
	let id = fixture.ready().await;

	// The app is killed; its VM says so at once.
	fixture.advance(10_000);
	fixture.exit(&id, 137);
	assert!(
		fixture
			.report_exit(&id, 7, json!({ "exitCode": 137, "signal": "SIGKILL" }))
			.await
	);
	assert_eq!(fixture.ids(NodeState::Booting), std::slice::from_ref(&id));

	// The next step spawns the app again in the same VM, so its envoy
	// connects with the same key, and no boot delay is taken.
	fixture.step().await;
	assert_eq!(fixture.spawned(), [id.clone(), id.clone()]);
	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&id));
	assert!(fixture.destroyed().is_empty());
	assert!(fixture.harness.state().backoff.is_empty());
}

#[tokio::test]
async fn a_renewal_that_answers_for_the_crashed_process_leaves_the_node_booted_again() {
	let fixture = Fixture::new().await;
	let id = fixture.ready().await;
	let asked = fixture.nodes()[0].clone();

	// A renewal asks the VM, the process crashes and is reported, and the
	// renewal's answer about the crashed process arrives after the report.
	fixture.exit(&id, 1);
	assert!(fixture.report_exit(&id, 7, json!({ "exitCode": 1 })).await);
	let now = fixture.now();
	let mut removed = true;
	fixture
		.harness
		.store
		.change(&mut |state| removed = state.renewed(&asked, Process::Gone, now));
	assert!(!removed);
	assert_eq!(fixture.ids(NodeState::Booting), std::slice::from_ref(&id));
	assert!(fixture.harness.state().backoff.is_empty());
	assert!(fixture.destroyed().is_empty());
}

#[tokio::test]
async fn a_node_that_crashes_again_right_after_it_was_booted_again_is_left_to_the_lease_renewal() {
	let fixture = Fixture::new().await;
	let release = fixture.harness.state().active_release.unwrap();
	let id = fixture.ready().await;
	fixture.exit(&id, 1);
	assert!(fixture.report_exit(&id, 7, json!({ "exitCode": 1 })).await);
	fixture.step().await;
	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&id));

	// A crash 20 s later boots it again too.
	fixture.advance(18_000);
	fixture.exit(&id, 1);
	assert!(fixture.report_exit(&id, 7, json!({ "exitCode": 1 })).await);
	fixture.step().await;
	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&id));

	// The next crash, 3 s after that boot, boots nothing: the renewal drops
	// the node and backs the release off, as for any crash.
	fixture.advance(1_000);
	fixture.exit(&id, 1);
	assert!(!fixture.report_exit(&id, 7, json!({ "exitCode": 1 })).await);
	fixture.advance(27_000);
	fixture.step().await;
	assert!(fixture.nodes().is_empty());
	assert_eq!(fixture.destroyed(), [id]);
	assert_eq!(fixture.harness.state().backoff[&release].delay_ms, 5_000);
	assert_eq!(fixture.spawned().len(), 3);
}

#[tokio::test]
async fn an_idle_exit_or_a_report_that_does_not_match_boots_nothing() {
	let fixture = Fixture::new().await;
	let id = fixture.ready().await;

	// Another process of the VM, and a crash the VM does not confirm.
	assert!(!fixture.report_exit(&id, 8, json!({ "exitCode": 1 })).await);
	assert!(!fixture.report_exit(&id, 7, json!({ "exitCode": 1 })).await);
	// An unknown node.
	assert!(
		!fixture
			.report_exit("other", 7, json!({ "exitCode": 1 }))
			.await
	);
	// The idle exit leaves the node to the renewal and the next request.
	fixture.exit(&id, 0);
	assert!(!fixture.report_exit(&id, 7, json!({ "exitCode": 0 })).await);
	assert_eq!(fixture.ids(NodeState::Ready), [id]);
	assert_eq!(fixture.spawned().len(), 1);
}

#[tokio::test]
async fn a_scale_up_with_no_active_release_is_refused() {
	let harness = Harness::new();
	harness.app().create(ConfigInput::default()).await.unwrap();
	let error = harness
		.app()
		.scale_up(ScaleUp {
			key: harness.state().scale_up_key,
			load: None,
		})
		.await
		.unwrap_err();
	assert_eq!(error_code(&error), "user.no_active_release");
	assert!(harness.state().nodes.is_empty());
	assert!(harness.vms.calls().is_empty());
}

#[tokio::test]
async fn a_node_is_replaced_before_it_is_23_hours_old_new_first() {
	let fixture = Fixture::new().await;
	let old = fixture.ready().await;
	fixture.connect_never();
	let born = fixture.nodes()[0].born_ms;

	// A step every thirty seconds keeps the lease. None replaces the node
	// until it nears the end of its token.
	fixture
		.harness
		.clock
		.store(born + REPLACE_AGE_MS - 1, Ordering::SeqCst);
	fixture.step().await;
	assert_eq!(fixture.nodes().len(), 1);

	fixture.advance(1);
	fixture.step().await;
	// The new node boots while the old one still runs its actors.
	let nodes = fixture.nodes();
	assert_eq!(nodes.len(), 2);
	assert_eq!(
		(nodes[0].id.as_str(), nodes[0].state),
		(old.as_str(), NodeState::Ready)
	);
	assert_eq!(nodes[1].state, NodeState::Booting);
	assert_eq!(nodes[1].generation, nodes[0].generation);
	assert!(fixture.signaled().is_empty());

	// Once the new node is ready the old one is told to stop.
	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Draining), std::slice::from_ref(&old));
	assert_eq!(fixture.signaled(), std::slice::from_ref(&old));
	fixture.exit(&old, 143);
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.destroyed(), [old]);
	assert_eq!(fixture.ids(NodeState::Ready).len(), 1);
	assert!(fixture.now() - born < 23 * 3_600_000);
}

#[tokio::test]
async fn a_node_whose_replacement_at_23_hours_does_not_come_up_stays_and_is_replaced_again() {
	let fixture = Fixture::new().await;
	let release = fixture.harness.state().active_release.unwrap();
	let old = fixture.ready().await;
	fixture.connect_never();
	let born = fixture.nodes()[0].born_ms;
	let waiting = |fixture: &Fixture| {
		let nodes = fixture.nodes();
		assert_eq!(nodes.len(), 2);
		// The old node still runs the app's actors: nothing told it to stop.
		assert_eq!(
			(nodes[0].id.as_str(), nodes[0].state),
			(old.as_str(), NodeState::Ready)
		);
		assert!(fixture.signaled().is_empty());
		// Another node to replace it waits for the release's boot delay.
		assert_eq!(
			(nodes[1].state, nodes[1].spawned_ms),
			(NodeState::Booting, None)
		);
		assert_eq!(nodes[1].replaces.as_deref(), Some(old.as_str()));
	};

	// The node nears the end of its token, and the node that should
	// replace it does not boot.
	fixture.world.lock().unwrap().spawn_fails = true;
	fixture
		.harness
		.clock
		.store(born + REPLACE_AGE_MS, Ordering::SeqCst);
	assert_eq!(fixture.step().await, Some(fixture.now() + 5_000));
	waiting(&fixture);
	assert_eq!(fixture.harness.state().backoff[&release].delay_ms, 5_000);
	assert_eq!(fixture.spawned().len(), 2);

	// The second boots when the delay is over, and never reaches the
	// Engine. It is given up thirty seconds later, and the old node stays.
	fixture.world.lock().unwrap().spawn_fails = false;
	fixture.advance(5_000);
	fixture.step().await;
	assert_eq!(fixture.spawned().len(), 3);
	fixture.advance(30_000);
	fixture.step().await;
	waiting(&fixture);
	assert_eq!(fixture.harness.state().backoff[&release].delay_ms, 10_000);
	assert_eq!(fixture.destroyed().len(), 2);

	// The third connects. Only then is the old node told to stop.
	fixture.advance(10_000);
	fixture.step().await;
	assert_eq!(fixture.spawned().len(), 4);
	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Draining), std::slice::from_ref(&old));
	assert_eq!(fixture.signaled(), std::slice::from_ref(&old));
	assert_eq!(fixture.ids(NodeState::Ready).len(), 1);
}

#[tokio::test]
async fn a_new_release_whose_node_does_not_come_up_still_drains_the_old_node() {
	let fixture = Fixture::new().await;
	let old = fixture.ready().await;
	fixture.connect_never();

	// A second release serves, and its node does not boot. The old node
	// runs the release that was replaced, so it goes all the same.
	fixture.world.lock().unwrap().spawn_fails = true;
	let second = fixture.harness.deploy("b", true).await;
	fixture.step().await;
	assert_eq!(fixture.harness.state().backoff[&second].delay_ms, 5_000);
	assert_eq!(fixture.ids(NodeState::Draining), std::slice::from_ref(&old));
	assert_eq!(fixture.signaled(), std::slice::from_ref(&old));
	assert_eq!(fixture.nodes().len(), 1);
}

#[tokio::test]
async fn a_raised_generation_boots_the_new_node_before_draining_the_old() {
	let fixture = Fixture::new().await;
	let old = fixture.ready().await;
	fixture.connect_never();

	// A second release is built, which makes it the one that serves.
	let second = fixture.harness.deploy("b", true).await;
	fixture.step().await;
	let nodes = fixture.nodes();
	assert_eq!(nodes.len(), 2);
	let new = nodes.iter().find(|node| node.generation == 2).unwrap();
	assert!(new.release == second && new.spawned_ms.is_some());
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&old));
	assert!(fixture.signaled().is_empty());

	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Draining), std::slice::from_ref(&old));
	assert_eq!(fixture.signaled(), std::slice::from_ref(&old));
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&new.id));

	// The old node is not the app's node any more: a request while it
	// drains is answered with the new one, and boots nothing.
	fixture.advance(100);
	fixture.scale_up().await.unwrap();
	assert_eq!(fixture.spawned().len(), 2);

	// A change of env replaces the node too. This new node never reaches
	// the Engine, and the old one goes thirty seconds on all the same.
	fixture.exit(&old, 143);
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.nodes().len(), 1);
	*fixture.harness.engine.connected.lock().unwrap() = Vec::new();
	fixture
		.harness
		.app()
		.update(ConfigInput {
			env: Some([("LOG_LEVEL".to_owned(), "debug".to_owned())].into()),
			..ConfigInput::default()
		})
		.await
		.unwrap();
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Booting).len(), 1);
	assert_eq!(fixture.ids(NodeState::Ready).len(), 1);
	fixture.advance(30_000);
	fixture.step().await;
	assert!(fixture.ids(NodeState::Booting).is_empty());
	assert_eq!(fixture.ids(NodeState::Draining).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_app_being_deleted_refuses_a_scale_up_and_boots_no_node() {
	let fixture = Fixture::new().await;
	let node = fixture.ready().await;
	fixture.connect_never();
	// The Engine deletes no namespace that has a connected node. Here the
	// node never leaves while the first delete tries.
	*fixture.harness.engine.delete_refusals.lock().unwrap() = u32::MAX;
	let asks = async {
		// The node's actors were awake, so the Engine asks for a node again
		// as soon as the VM is gone.
		tokio::time::sleep(std::time::Duration::from_millis(200)).await;
		assert_eq!(fixture.destroyed(), std::slice::from_ref(&node));
		let error = fixture.scale_up().await.unwrap_err();
		assert_eq!(error_code(&error), "user.app_deleting");
		assert_eq!(fixture.step().await, None);
	};
	let app = fixture.harness.app();
	let (deleted, ()) = tokio::join!(app.delete(), asks);
	assert!(deleted.is_err());
	assert_eq!(fixture.spawned().len(), 1);

	// The delete that failed is called again once the node has left.
	fixture.advance(60_000);
	assert_eq!(fixture.step().await, None);
	*fixture.harness.engine.delete_refusals.lock().unwrap() = 0;
	fixture.harness.app().delete().await.unwrap();
	assert_eq!(fixture.spawned().len(), 1);
	assert_eq!(fixture.destroyed().len(), 2);
	assert!(fixture.nodes().is_empty());
	assert_eq!(
		error_code(&fixture.harness.app().get().unwrap_err()),
		"user.app_not_found"
	);
}

#[tokio::test]
async fn a_scale_up_that_waits_for_its_node_ends_when_the_app_is_deleted() {
	let fixture = Fixture::new().await;
	// `delete` starts during the fourth wait for a node that never connects.
	let store = fixture.harness.store.clone();
	*fixture.harness.on_pause.lock().unwrap() = Some(Box::new(move |count| {
		if count == 4 {
			store.change(&mut |state| state.deleting = true);
		}
	}));

	let error = fixture.scale_up().await.unwrap_err();
	assert_eq!(error_code(&error), "user.app_deleting");
	assert_eq!(fixture.pauses(), 4);
	// The node it booted is in the state, where `delete` finds its VM.
	assert_eq!(fixture.nodes().len(), 1);
}

#[tokio::test]
async fn a_load_request_boots_a_second_node_and_is_answered_at_once() {
	let fixture = Fixture::new().await;
	let first = fixture.ready().await;
	fixture.connect_never();
	// Long after the node connected, so no earlier request answers this one.
	fixture.advance(60_000);
	let (pauses, lists, calls) = (
		fixture.pauses(),
		fixture.lists(),
		fixture.harness.vms.calls().len(),
	);

	// The first node reached the hint. The answer waits for nothing: no
	// look at the Engine, no call to a VM.
	fixture.load(&first).await.unwrap();
	assert_eq!(fixture.pauses(), pauses);
	assert_eq!(fixture.lists(), lists);
	assert_eq!(fixture.harness.vms.calls().len(), calls);
	let nodes = fixture.nodes();
	assert_eq!(nodes.len(), 2);
	assert_eq!(nodes[1].state, NodeState::Booting);
	assert_eq!(nodes[1].spawned_ms, None);

	// The step after the answer boots it, beside the node that asked.
	let next = fixture.step().await;
	let second = fixture.nodes()[1].id.clone();
	assert_eq!(fixture.spawned(), [first.clone(), second.clone()]);
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&first));
	// Its first check is two seconds after the spawn.
	assert_eq!(next, Some(fixture.now() + 2_000));
	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Ready), [first, second]);
	assert!(fixture.destroyed().is_empty());
	assert!(fixture.signaled().is_empty());

	// `status` lists both.
	let status = fixture.harness.app().status().await.unwrap();
	assert_eq!(status.state, "running");
	assert_eq!(status.nodes.len(), 2);
}

#[tokio::test]
async fn a_load_request_while_a_node_boots_adds_nothing() {
	let fixture = Fixture::new().await;
	let first = fixture.ready().await;
	fixture.connect_never();

	// The node asks again while the node it asked for is on its way: before
	// its VM is up, and after its app was spawned.
	fixture.load(&first).await.unwrap();
	fixture.load(&first).await.unwrap();
	assert_eq!(fixture.nodes().len(), 2);
	fixture.step().await;
	fixture.load(&first).await.unwrap();
	assert_eq!(fixture.nodes().len(), 2);
	assert_eq!(fixture.spawned().len(), 2);

	// Two nodes that reach the hint together add one node between them.
	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	let ready = fixture.ids(NodeState::Ready);
	assert_eq!(ready.len(), 2);
	let apps: Vec<_> = (0..8).map(|_| fixture.harness.app()).collect();
	let asks = apps.iter().enumerate().map(|(index, app)| {
		app.scale_up(ScaleUp {
			load: Some(ready[index % 2].clone()),
			..fixture.request()
		})
	});
	assert!(join_all(asks).await.iter().all(Result::is_ok));
	assert_eq!(fixture.nodes().len(), 3);
	assert_eq!(fixture.ids(NodeState::Booting).len(), 1);
}

#[tokio::test]
async fn a_load_request_at_the_most_nodes_adds_nothing() {
	let mut fixture = Fixture::new().await;
	fixture.harness.deps.max_nodes = 3;
	let ready = fixture.ready_nodes(3).await;

	// Every node of the app is past the hint, and the app is at its most.
	for node in &ready {
		fixture.load(node).await.unwrap();
	}
	assert_eq!(fixture.nodes().len(), 3);
	assert_eq!(fixture.ids(NodeState::Ready), ready);
	fixture.step().await;
	assert_eq!(fixture.spawned().len(), 3);

	// A node that left makes room for one more.
	fixture.exit(&ready[2], 0);
	fixture.advance(30_000);
	fixture.step().await;
	assert_eq!(fixture.nodes().len(), 2);
	fixture.load(&ready[0]).await.unwrap();
	assert_eq!(fixture.nodes().len(), 3);
}

#[tokio::test]
async fn a_load_request_from_a_node_that_is_not_the_apps_adds_nothing() {
	let fixture = Fixture::new().await;
	let old = fixture.ready().await;
	fixture.connect_never();

	// A node the app never had, and no node at all.
	for sender in ["9a3e24f5-01a0-4b6c-988d-de5d6c80f10b", ""] {
		fixture.load(sender).await.unwrap();
		assert_eq!(fixture.nodes().len(), 1);
	}

	// A node on its way out: a new release replaced it, and it drains.
	fixture.harness.deploy("b", true).await;
	fixture.step().await;
	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Draining), std::slice::from_ref(&old));
	assert_eq!(fixture.nodes().len(), 2);
	fixture.load(&old).await.unwrap();
	assert_eq!(fixture.nodes().len(), 2);
	assert_eq!(fixture.spawned().len(), 2);
}

#[tokio::test]
async fn a_load_request_while_the_release_backs_off_adds_nothing() {
	let fixture = Fixture::new().await;
	let release = fixture.harness.state().active_release.unwrap();
	let first = fixture.ready().await;
	fixture.connect_never();

	// The node that a load request asked for does not boot.
	fixture.world.lock().unwrap().spawn_fails = true;
	fixture.load(&first).await.unwrap();
	fixture.step().await;
	assert_eq!(fixture.nodes().len(), 1);
	assert_eq!(fixture.harness.state().backoff[&release].delay_ms, 5_000);
	// The node that asked is untouched.
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&first));

	// The full node asks again, a quarter of the hint later. The release
	// is not booted in a loop: nothing is added until its delay is over.
	fixture.world.lock().unwrap().spawn_fails = false;
	fixture.advance(4_999);
	fixture.load(&first).await.unwrap();
	assert_eq!(fixture.nodes().len(), 1);
	fixture.advance(1);
	fixture.load(&first).await.unwrap();
	assert_eq!(fixture.nodes().len(), 2);
}

#[tokio::test]
async fn a_load_request_is_refused_with_a_wrong_key_and_for_an_app_being_deleted() {
	let fixture = Fixture::new().await;
	let first = fixture.ready().await;

	let error = fixture
		.harness
		.app()
		.scale_up(ScaleUp {
			key: "0".repeat(64),
			load: Some(first.clone()),
		})
		.await
		.unwrap_err();
	assert_eq!(error_code(&error), "user.forbidden");
	assert_eq!(fixture.nodes().len(), 1);

	// `delete` has started: the request is refused and adds no node.
	fixture
		.harness
		.store
		.change(&mut |state| state.deleting = true);
	let error = fixture.load(&first).await.unwrap_err();
	assert_eq!(error_code(&error), "user.app_deleting");
	assert_eq!(fixture.nodes().len(), 1);
}

#[tokio::test]
async fn a_request_that_finds_no_node_drops_every_node_that_exited_and_boots_one() {
	let fixture = Fixture::new().await;
	let old = fixture.ready_nodes(3).await;

	// Every node ran no actor for its idle exit time and left.
	fixture.advance(20_000);
	for node in &old {
		fixture.exit(node, 0);
	}

	// The next actor call finds no node. One request drops all three and
	// boots one node, not three.
	fixture.connect_after(1);
	fixture.scale_up().await.unwrap();
	let mut destroyed = fixture.destroyed();
	destroyed.sort();
	let mut expected = old.clone();
	expected.sort();
	assert_eq!(destroyed, expected);
	let ready = fixture.ids(NodeState::Ready);
	assert_eq!(ready.len(), 1);
	assert!(!old.contains(&ready[0]));
	assert_eq!(fixture.nodes().len(), 1);
	assert_eq!(fixture.spawned().len(), 4);
	assert!(fixture.harness.state().backoff.is_empty());
}

#[tokio::test]
async fn a_request_that_finds_no_node_waits_for_a_node_that_is_booting() {
	let fixture = Fixture::new().await;
	let first = fixture.ready().await;
	fixture.connect_never();

	// A load request's node is on its way when the first node dies.
	fixture.load(&first).await.unwrap();
	fixture.step().await;
	let second = fixture.nodes()[1].id.clone();
	fixture.advance(100);
	fixture.exit(&first, 1);

	// The request drops the dead node and waits for the one that boots. It
	// boots no third.
	fixture.connect_after(3);
	fixture.scale_up().await.unwrap();
	assert_eq!(fixture.destroyed(), std::slice::from_ref(&first));
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(&second));
	assert_eq!(fixture.nodes().len(), 1);
	assert_eq!(fixture.spawned(), [first, second]);
}

#[tokio::test]
async fn a_request_that_finds_no_node_is_answered_by_any_connected_node() {
	let fixture = Fixture::new().await;
	let nodes = fixture.ready_nodes(2).await;
	let lists = fixture.lists();

	// The first node left. The second is connected, so the request is
	// answered by one look and boots nothing.
	fixture.advance(5_000);
	fixture.exit(&nodes[0], 0);
	fixture.scale_up().await.unwrap();
	assert_eq!(fixture.lists(), lists + 2);
	assert_eq!(fixture.destroyed(), std::slice::from_ref(&nodes[0]));
	assert_eq!(
		fixture.ids(NodeState::Ready),
		std::slice::from_ref(&nodes[1])
	);
	assert_eq!(fixture.spawned().len(), 2);
}

#[tokio::test]
async fn each_node_of_several_is_replaced_by_one_on_activate() {
	let fixture = Fixture::new().await;
	let old = fixture.ready_nodes(3).await;
	fixture.connect_never();

	// A second release is built and serves. One step boots three new
	// nodes, so the actors that move have room, and the old ones stay.
	let release = fixture.harness.deploy("b", true).await;
	fixture.step().await;
	let nodes = fixture.nodes();
	assert_eq!(nodes.len(), 6);
	let new: Vec<String> = nodes
		.iter()
		.filter(|node| node.generation == 2)
		.map(|node| node.id.clone())
		.collect();
	assert_eq!(new.len(), 3);
	assert!(nodes
		.iter()
		.filter(|node| node.generation == 2)
		.all(|node| node.release == release && node.spawned_ms.is_some()));
	assert_eq!(fixture.ids(NodeState::Ready), old);
	assert!(fixture.signaled().is_empty());

	// Once the new nodes are ready the old ones are told to stop.
	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Ready), new);
	assert_eq!(fixture.ids(NodeState::Draining), old);
	let mut signaled = fixture.signaled();
	signaled.sort();
	let mut expected = old.clone();
	expected.sort();
	assert_eq!(signaled, expected);
	for node in &old {
		fixture.exit(node, 143);
	}
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.nodes().len(), 3);
	assert_eq!(fixture.destroyed().len(), 3);
}

#[tokio::test]
async fn a_node_that_left_by_itself_is_dropped_and_the_others_stay() {
	let fixture = Fixture::new().await;
	let nodes = fixture.ready_nodes(3).await;
	let renewed = fixture.harness.state().renewed_ms;

	// The second node ran no actor for its idle exit time. The others
	// still run actors.
	fixture.exit(&nodes[1], 0);
	fixture
		.harness
		.clock
		.store(renewed + 30_000, Ordering::SeqCst);
	// The renewal of every lease finds it, and the next one is due.
	assert_eq!(fixture.step().await, Some(renewed + 60_000));
	assert_eq!(fixture.destroyed(), std::slice::from_ref(&nodes[1]));
	assert_eq!(
		fixture.ids(NodeState::Ready),
		[nodes[0].clone(), nodes[2].clone()]
	);
	assert!(fixture.harness.state().backoff.is_empty());

	// The last two leave as well, and the app is back at zero.
	fixture.exit(&nodes[0], 0);
	fixture.exit(&nodes[2], 0);
	fixture.advance(30_000);
	assert_eq!(fixture.step().await, None);
	assert!(fixture.nodes().is_empty());
	assert_eq!(fixture.destroyed().len(), 3);
}

#[tokio::test]
async fn delete_destroys_every_node_of_the_app() {
	let fixture = Fixture::new().await;
	let nodes = fixture.ready_nodes(3).await;
	// A fourth is still booting.
	fixture.load(&nodes[0]).await.unwrap();
	fixture.step().await;
	assert_eq!(fixture.nodes().len(), 4);
	let all = fixture.spawned();

	fixture.harness.app().delete().await.unwrap();
	let mut destroyed = fixture.destroyed();
	destroyed.sort();
	let mut expected = all;
	expected.sort();
	assert_eq!(destroyed, expected);
	assert!(fixture.nodes().is_empty());
}
