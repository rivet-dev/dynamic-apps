use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use anyhow::anyhow;

use super::*;
use crate::app::tests::{error_code, Harness, StubVms, VmCall};
use crate::app::{ConfigInput, ScalingInput};

/// The VMs of the stub: which run a process, and which were destroyed.
#[derive(Default)]
struct World {
	running: BTreeSet<String>,
	destroyed: Vec<String>,
	signaled: Vec<String>,
	/// A spawn fails while this is set.
	spawn_fails: bool,
}

struct Fixture {
	harness: Harness,
	world: Arc<Mutex<World>>,
}

impl Fixture {
	/// An app with one built release that serves.
	async fn new(scaling: ScalingInput) -> Self {
		let world = Arc::new(Mutex::new(World::default()));
		let vms = world.clone();
		let harness = Harness::with_vms(StubVms::new(move |call: &VmCall| {
			let node = call.key[2].clone();
			let mut world = vms.lock().unwrap();
			match call.action.as_str() {
				"v1.vm.lease" if call.input["ttlMs"] == 0 => {
					world.running.remove(&node);
					world.destroyed.push(node);
					Ok(json!({ "expiresAtMs": null, "processes": 0 }))
				}
				// Only a call that may create the VM reaches one that is gone.
				"v1.vm.lease" if world.destroyed.contains(&node) && call.config.is_none() => {
					Err(anyhow!("actor not found"))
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
				other => panic!("unexpected action {other}"),
			}
		}));
		harness
			.app()
			.create(ConfigInput {
				env: Some([("LOG_LEVEL".to_owned(), "info".to_owned())].into()),
				scaling: Some(scaling),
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

	/// The Engine asks for `desired` nodes.
	fn ask(&self, desired: u32, drain: &[&str]) {
		self.try_ask(desired, drain).unwrap();
	}

	fn try_ask(&self, desired: u32, drain: &[&str]) -> Result<()> {
		self.harness.app().set_desired_nodes(SetDesiredNodes {
			key: self.harness.state().desired_nodes_key,
			namespace: "dynamic-app-acme".to_owned(),
			pool: "default".to_owned(),
			desired_nodes: desired,
			drain: drain.iter().map(|id| (*id).to_owned()).collect(),
		})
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

	/// The Engine lists every node whose app runs as connected.
	fn connect_all(&self) {
		*self.harness.engine.connected.lock().unwrap() =
			self.world.lock().unwrap().running.iter().cloned().collect();
	}

	/// Asks for `count` nodes and steps until each is ready.
	async fn ready(&self, count: u32) -> Vec<String> {
		self.ask(count, &[]);
		self.step().await;
		self.connect_all();
		self.advance(2_000);
		self.step().await;
		let ready = self.ids(NodeState::Ready);
		assert_eq!(ready.len(), count as usize);
		ready
	}

	/// The node's app exits.
	fn exit(&self, id: &str) {
		self.world.lock().unwrap().running.remove(id);
	}

	fn destroyed(&self) -> Vec<String> {
		self.world.lock().unwrap().destroyed.clone()
	}

	fn signaled(&self) -> Vec<String> {
		self.world.lock().unwrap().signaled.clone()
	}
}

fn scaling(min_nodes: u32, max_nodes: u32) -> ScalingInput {
	ScalingInput {
		min_nodes: Some(min_nodes),
		max_nodes: Some(max_nodes),
		max_actors_per_node: None,
	}
}

#[tokio::test]
async fn a_wrong_key_is_refused() {
	let fixture = Fixture::new(scaling(0, 8)).await;
	let key = fixture.harness.state().desired_nodes_key;
	for wrong in [String::new(), "0".repeat(64), key[1..].to_owned()] {
		let error = fixture
			.harness
			.app()
			.set_desired_nodes(SetDesiredNodes {
				key: wrong,
				namespace: "dynamic-app-acme".to_owned(),
				pool: "default".to_owned(),
				desired_nodes: 3,
				drain: Vec::new(),
			})
			.unwrap_err();
		assert_eq!(error_code(&error), "user.forbidden");
	}
	// The right key for another app's pool is refused too.
	let error = fixture
		.harness
		.app()
		.set_desired_nodes(SetDesiredNodes {
			key,
			namespace: "dynamic-app-other".to_owned(),
			pool: "default".to_owned(),
			desired_nodes: 3,
			drain: Vec::new(),
		})
		.unwrap_err();
	assert_eq!(error_code(&error), "user.invalid_pool");
	assert_eq!(fixture.step().await, None);
	assert!(fixture.nodes().is_empty());
	assert!(fixture.harness.vms.calls().is_empty());
}

#[tokio::test]
async fn desired_above_live_boots_the_difference() {
	let fixture = Fixture::new(scaling(0, 8)).await;
	fixture.ask(3, &[]);
	// The request is recorded at once. The boots belong to the step.
	assert!(fixture.nodes().is_empty());
	let next = fixture.step().await;
	assert_eq!(fixture.spawned().len(), 3);
	assert_eq!(fixture.ids(NodeState::Booting).len(), 3);
	// The first look for the nodes in the pool comes two seconds later.
	assert_eq!(next, Some(fixture.now() + 2_000));

	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Ready).len(), 3);

	fixture.ask(5, &[]);
	fixture.step().await;
	assert_eq!(fixture.spawned().len(), 5);
	assert_eq!(fixture.nodes().len(), 5);
}

#[tokio::test]
async fn repeated_requests_for_the_same_count_boot_once() {
	let fixture = Fixture::new(scaling(0, 8)).await;
	fixture.ask(2, &[]);
	fixture.ask(2, &[]);
	fixture.step().await;
	// The nodes are still booting when the Engine asks again.
	fixture.ask(2, &[]);
	fixture.step().await;
	fixture.connect_all();
	fixture.advance(2_000);
	fixture.ask(2, &[]);
	fixture.step().await;
	assert_eq!(fixture.spawned().len(), 2);
	assert_eq!(fixture.ids(NodeState::Ready).len(), 2);
}

#[tokio::test]
async fn desired_is_clamped_to_min_nodes_and_max_nodes() {
	let fixture = Fixture::new(scaling(1, 3)).await;
	// minNodes holds without the Engine asking.
	fixture.step().await;
	assert_eq!(fixture.spawned().len(), 1);

	fixture.ask(10, &[]);
	fixture.step().await;
	assert_eq!(fixture.spawned().len(), 3);
	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	let ready = fixture.ids(NodeState::Ready);
	assert_eq!(ready.len(), 3);

	// Zero is asked for and every node is named. One stays.
	let all: Vec<&str> = ready.iter().map(String::as_str).collect();
	fixture.ask(0, &all);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Draining), ready[..2]);
	assert_eq!(fixture.ids(NodeState::Ready), ready[2..]);
}

#[tokio::test]
async fn drain_stops_only_nodes_named_in_the_list() {
	let fixture = Fixture::new(scaling(0, 8)).await;
	let ready = fixture.ready(3).await;
	let (a, b, c) = (&ready[0], &ready[1], &ready[2]);

	// Two nodes are too many, and the Engine names one of ours.
	fixture.ask(1, &["not-a-node-of-this-app", b]);
	let next = fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Draining), std::slice::from_ref(b));
	assert_eq!(fixture.signaled(), std::slice::from_ref(b));
	assert_eq!(next, Some(fixture.now() + 2_000));

	// Fewer nodes with no node named stops nothing.
	fixture.ask(0, &[]);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Ready), [a.clone(), c.clone()]);

	// The list's order is kept: `c` goes before `a`, and one is enough.
	fixture.ask(1, &[c, a]);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Ready), std::slice::from_ref(a));
	assert_eq!(fixture.signaled(), [b.clone(), c.clone()]);

	// `b` exits on SIGTERM and its VM goes at the next look.
	fixture.exit(b);
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.destroyed(), std::slice::from_ref(b));
	// `c` ignores SIGTERM and is destroyed thirty seconds after it.
	fixture.advance(27_000);
	fixture.step().await;
	assert_eq!(fixture.destroyed(), std::slice::from_ref(b));
	fixture.advance(1_000);
	fixture.step().await;
	assert_eq!(fixture.destroyed(), [b.clone(), c.clone()]);
	assert_eq!(fixture.nodes().len(), 1);
	// Each node was sent SIGTERM once.
	assert_eq!(fixture.signaled().len(), 2);
}

#[tokio::test]
async fn the_lease_is_taken_before_the_spawn() {
	let fixture = Fixture::new(scaling(0, 8)).await;
	fixture.ask(1, &[]);
	fixture.step().await;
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
				"RIVET_NAMESPACE": "dynamic-app-acme",
				"RIVET_NODE_VERSION": "1",
				"RIVET_POOL": "default",
				"RIVET_TOKEN": "token",
			},
			"limits": { "jsRuntime": { "v8HeapLimitMb": 128, "cpuTimeLimitMs": 0 } },
			"permissions": { "network": "deny" },
			"networkExemptEndpoint": { "host": "engine.test", "port": 6420 },
			"software": [{
				"url": "http://services.test/agentos/v1/temp-artifacts/sha256:a",
				"digest": "sha256:a",
			}],
			"logSink": {
				"actor": { "name": "dynamicApps.logs", "key": ["acme"] },
				"action": "append",
				"labels": { "source": "node", "node": node.id, "release": release },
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

	// A VM whose spawn fails is destroyed, not left to its lease.
	fixture.world.lock().unwrap().spawn_fails = true;
	fixture.ask(2, &[]);
	fixture.step().await;
	assert_eq!(fixture.destroyed().len(), 1);
	assert_eq!(fixture.nodes().len(), 1);
}

#[tokio::test]
async fn a_node_missing_at_thirty_seconds_is_destroyed_and_its_release_backs_off() {
	let fixture = Fixture::new(scaling(0, 8)).await;
	let release = fixture.harness.state().active_release.unwrap();
	fixture.ask(1, &[]);
	fixture.step().await;
	let spawned = fixture.now();
	let id = fixture.nodes()[0].id.clone();

	// It is looked for 2, 5, 10, 20 and 30 seconds after the spawn.
	let mut next = Some(spawned + 2_000);
	for at in [2_000, 5_000, 10_000, 20_000] {
		assert_eq!(next, Some(spawned + at));
		fixture.harness.clock.store(spawned + at, Ordering::SeqCst);
		next = fixture.step().await;
		assert_eq!(fixture.ids(NodeState::Booting), std::slice::from_ref(&id));
	}
	assert_eq!(next, Some(spawned + 30_000));
	fixture
		.harness
		.clock
		.store(spawned + 30_000, Ordering::SeqCst);
	assert_eq!(fixture.step().await, None);
	let lists = |fixture: &Fixture| {
		fixture
			.harness
			.engine
			.calls()
			.iter()
			.filter(|call| *call == "list_pool_nodes")
			.count()
	};
	assert_eq!(lists(&fixture), 5);
	assert!(fixture.nodes().is_empty());
	assert_eq!(fixture.destroyed(), [id]);
	assert_eq!(
		fixture.harness.state().backoff[&release],
		Backoff {
			delay_ms: 5_000,
			until_ms: spawned + 35_000
		}
	);

	// The Engine asks again. The release waits out its delay first.
	fixture.ask(1, &[]);
	assert_eq!(fixture.step().await, Some(spawned + 35_000));
	assert_eq!(fixture.spawned().len(), 1);
	fixture.advance(5_000);
	fixture.step().await;
	assert_eq!(fixture.spawned().len(), 2);

	// A second failure doubles the delay.
	fixture.advance(30_000);
	fixture.step().await;
	assert_eq!(fixture.harness.state().backoff[&release].delay_ms, 10_000);
	// It never passes five minutes.
	for _ in 0..8 {
		fixture.ask(1, &[]);
		fixture.step().await;
		let until = fixture.harness.state().backoff[&release].until_ms;
		fixture.harness.clock.store(until, Ordering::SeqCst);
		fixture.step().await;
		fixture.advance(30_000);
		fixture.step().await;
	}
	assert_eq!(fixture.harness.state().backoff[&release].delay_ms, 300_000);
}

#[tokio::test]
async fn a_node_that_exits_right_after_ready_backs_its_release_off() {
	let fixture = Fixture::new(scaling(0, 8)).await;
	let release = fixture.harness.state().active_release.unwrap();
	let first = fixture.ready(1).await.remove(0);

	// Its app exits ten seconds after it became ready.
	fixture.advance(10_000);
	fixture.exit(&first);
	fixture.advance(20_000);
	fixture.step().await;
	assert!(fixture.nodes().is_empty());
	assert_eq!(fixture.destroyed(), [first]);
	assert_eq!(fixture.harness.state().backoff[&release].delay_ms, 5_000);

	// The next node stays ready for a minute, which clears the delay.
	fixture.advance(5_000);
	let second = fixture.ready(1).await.remove(0);
	fixture.advance(30_000);
	fixture.step().await;
	assert!(fixture.harness.state().backoff.contains_key(&release));
	fixture.advance(30_000);
	fixture.step().await;
	assert!(fixture.harness.state().backoff.is_empty());

	// An exit after that is not a failed boot.
	fixture.exit(&second);
	fixture.advance(30_000);
	fixture.step().await;
	assert!(fixture.nodes().is_empty());
	assert!(fixture.harness.state().backoff.is_empty());
}

#[tokio::test]
async fn a_removed_node_is_replaced_when_below_min_nodes() {
	let fixture = Fixture::new(scaling(1, 8)).await;
	fixture.step().await;
	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	let first = fixture.ids(NodeState::Ready).remove(0);
	// A second node, which the Engine asked for.
	let second = fixture
		.ready(2)
		.await
		.into_iter()
		.find(|id| *id != first)
		.unwrap();

	// Both apps exit after running for minutes.
	fixture.advance(120_000);
	fixture.exit(&first);
	fixture.exit(&second);
	fixture.step().await;
	// One node comes back for minNodes. The Engine asks for any other.
	let nodes = fixture.nodes();
	assert_eq!(nodes.len(), 1);
	assert_eq!(nodes[0].state, NodeState::Booting);
	assert!(nodes[0].spawned_ms.is_some());
	assert_eq!(fixture.spawned().len(), 3);
	assert_eq!(fixture.destroyed().len(), 2);
}

#[tokio::test]
async fn a_node_is_replaced_before_it_is_23_hours_old_new_first() {
	let fixture = Fixture::new(scaling(0, 8)).await;
	let old = fixture.ready(1).await.remove(0);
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
	fixture.exit(&old);
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.destroyed(), [old]);
	assert_eq!(fixture.ids(NodeState::Ready).len(), 1);
	assert!(fixture.now() - born < 23 * 3_600_000);
}

#[tokio::test]
async fn a_raised_generation_boots_the_new_nodes_before_draining_the_old() {
	let fixture = Fixture::new(scaling(0, 8)).await;
	let old = fixture.ready(2).await;

	// A second release is built, which makes it the one that serves.
	let second = fixture.harness.deploy("b", true).await;
	fixture.step().await;
	let nodes = fixture.nodes();
	assert_eq!(nodes.len(), 4);
	let new: Vec<&Node> = nodes.iter().filter(|node| node.generation == 2).collect();
	assert_eq!(new.len(), 2);
	assert!(new
		.iter()
		.all(|node| node.release == second && node.spawned_ms.is_some()));
	assert_eq!(fixture.ids(NodeState::Ready), old);
	assert!(fixture.signaled().is_empty());

	fixture.connect_all();
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.ids(NodeState::Draining), old);
	assert_eq!(fixture.signaled(), old);
	assert_eq!(fixture.ids(NodeState::Ready).len(), 2);

	// The Engine does not count the old nodes: asking for two boots none.
	fixture.ask(2, &[]);
	fixture.step().await;
	assert_eq!(fixture.spawned().len(), 4);

	// A change of env replaces the nodes too. These new nodes never reach
	// the Engine, and the old ones go thirty seconds on all the same.
	for id in &old {
		fixture.exit(id);
	}
	fixture.advance(2_000);
	fixture.step().await;
	assert_eq!(fixture.nodes().len(), 2);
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
	assert_eq!(fixture.ids(NodeState::Booting).len(), 2);
	assert_eq!(fixture.ids(NodeState::Ready).len(), 2);
	fixture.advance(30_000);
	fixture.step().await;
	assert!(fixture.ids(NodeState::Booting).is_empty());
	assert_eq!(fixture.ids(NodeState::Draining).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_app_being_deleted_boots_no_node_when_the_engine_asks_again() {
	let fixture = Fixture::new(scaling(1, 8)).await;
	let mut ready = fixture.ready(2).await;
	ready.sort();
	// The Engine deletes no namespace that has a connected node. Here the
	// nodes never leave while the first delete tries.
	*fixture.harness.engine.delete_refusals.lock().unwrap() = u32::MAX;
	let asks = async {
		// The nodes' actors were awake, so the Engine asks for the nodes
		// again as soon as their VMs are gone.
		tokio::time::sleep(std::time::Duration::from_millis(200)).await;
		let mut destroyed = fixture.destroyed();
		destroyed.sort();
		assert_eq!(destroyed, ready);
		let error = fixture.try_ask(2, &[]).unwrap_err();
		assert_eq!(error_code(&error), "user.app_deleting");
		assert_eq!(fixture.step().await, None);
	};
	let app = fixture.harness.app();
	let (deleted, ()) = tokio::join!(app.delete(), asks);
	assert!(deleted.is_err());
	// Nothing booted, not even the node that minNodes holds.
	assert_eq!(fixture.spawned().len(), 2);

	// The delete that failed is called again once the nodes have left.
	fixture.advance(60_000);
	assert_eq!(fixture.step().await, None);
	*fixture.harness.engine.delete_refusals.lock().unwrap() = 0;
	fixture.harness.app().delete().await.unwrap();
	assert_eq!(fixture.spawned().len(), 2);
	assert_eq!(fixture.destroyed().len(), 4);
	assert!(fixture.nodes().is_empty());
	assert_eq!(
		error_code(&fixture.harness.app().get().unwrap_err()),
		"user.app_not_found"
	);
}
