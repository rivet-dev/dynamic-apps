import { afterAll, beforeAll, expect, test } from "vitest";
import {
	appClient,
	appStatus,
	cleanUp,
	createApp,
	engine,
	type Loose,
	plain,
	poolNodes,
	services,
	type TestApp,
	waitFor,
} from "./helpers.ts";

// One app for the file: it starts cold, grows to three nodes and returns to
// zero, in that order.
let fixture: TestApp;
let client: Loose;

beforeAll(async () => {
	fixture = await createApp();
	client = appClient(fixture.namespace);
});

afterAll(async () => {
	await cleanUp(() => fixture.app.delete());
});

function ready(status: any): any[] {
	return status.nodes.filter((node: any) => node.state === "ready");
}

test("a cold app's first actor call boots one node and succeeds", async () => {
	expect(await appStatus(fixture.app)).toMatchObject({
		state: "idle",
		nodes: [],
		activeRelease: fixture.release,
	});
	expect(await poolNodes(fixture.namespace)).toEqual([]);

	// The actor waits for the node the Engine asks Services for.
	expect(await client.counter.getOrCreate(["k0"]).increment()).toBe(1);

	const status = await waitFor("the node to be ready", 60_000, async () => {
		const status = await appStatus(fixture.app);
		return ready(status).length === 1 && status;
	});
	expect(status.state).toBe("running");
	expect(status.nodes).toHaveLength(1);
	expect(status.nodes[0].release).toBe(fixture.release);
	expect(status.actors).toBe(1);
});

test("the node list key equals the vm id", async () => {
	const status = await appStatus(fixture.app);
	const nodes = await poolNodes(fixture.namespace);
	expect(nodes.map((node) => node.key)).toEqual([status.nodes[0].id]);
	// The same id names the node's VM, which runs one process: the app.
	const vm = services.agentOS.get([
		"dynamic-apps",
		fixture.id,
		status.nodes[0].id,
	]);
	expect(plain(await vm.v1.vm.lease({})).processes).toBe(1);
	// The actor says which node it runs on.
	const info = await client.counter.get(["k0"]).info();
	expect(info.node).toBe(status.nodes[0].id);
});

test("sixty-five actors with maxActorsPerNode 32 run on three nodes", async () => {
	const keys = Array.from({ length: 65 }, (_, index) => `k${index}`);
	// An actor sleeps after ten idle seconds. Calling it keeps it awake.
	const nodeOf = new Map<string, string>();
	const touch = async (count: number) => {
		for (let first = 0; first < count; first += 13) {
			await Promise.all(
				keys.slice(first, Math.min(first + 13, count)).map(async (key) => {
					nodeOf.set(key, (await client.counter.get([key]).info()).node);
				}),
			);
		}
	};
	// Thirteen at a time: one burst of 65 creates is more than the Engine's
	// debug build takes on a busy machine.
	const counts: number[] = [];
	for (let first = 0; first < 65; first += 13) {
		await touch(first);
		counts.push(
			...(await Promise.all(
				keys
					.slice(first, first + 13)
					.map((key) => client.counter.getOrCreate([key]).increment()),
			)),
		);
	}
	// `k0` was called before. Every other actor is new.
	expect(counts).toEqual([2, ...Array(64).fill(1)]);

	// The pool counts its actors as its nodes report in, a moment after an
	// actor starts.
	const status = await waitFor(
		"three ready nodes that hold 65 actors",
		120_000,
		async () => {
			await touch(65);
			const status = await appStatus(fixture.app);
			return ready(status).length === 3 && status.actors === 65 && status;
		},
		2000,
	);
	expect(status.nodes).toHaveLength(3);
	// No node holds more than its slots.
	await touch(65);
	const held = new Map<string, number>();
	for (const node of nodeOf.values()) held.set(node, (held.get(node) ?? 0) + 1);
	expect([...held.keys()].sort()).toEqual(
		status.nodes.map((node: any) => node.id).sort(),
	);
	expect(Math.max(...held.values())).toBeLessThanOrEqual(32);
	const { body } = await engine(
		`/pools/default?namespace=${fixture.namespace}`,
	);
	expect(body.stats).toEqual({ nodes: 3, actors: 65 });
});

test("idle actors sleep, the nodes drain and the app returns to zero", async () => {
	// The actors sleep after ten idle seconds. The Engine waits a minute
	// before it asks for fewer nodes.
	const status = await waitFor(
		"the app to have no node",
		240_000,
		async () => {
			const status = await appStatus(fixture.app);
			return status.nodes.length === 0 && status;
		},
		3000,
	);
	expect(status).toMatchObject({ state: "idle", actors: 0 });
	expect(await poolNodes(fixture.namespace)).toEqual([]);

	// Each actor's sleep hook ran on the way down.
	const logs = services["dynamicApps.logs"].getOrCreate([fixture.id]);
	const hooks = new Set<string>();
	let afterSeq = 0;
	for (;;) {
		const { rows } = plain(await logs.read({ afterSeq }));
		if (rows.length === 0) break;
		for (const row of rows) {
			afterSeq = row.seq;
			if (row.message.startsWith("sleep hook ran for ")) hooks.add(row.message);
		}
	}
	expect(hooks.size).toBe(65);

	// The state outlives the nodes: a call boots one again.
	expect(await client.counter.getOrCreate(["k1"]).increment()).toBe(2);
});

test("killing a node's process gets it replaced on the next call", async () => {
	const before = await waitFor("one ready node", 60_000, async () => {
		const status = await appStatus(fixture.app);
		return ready(status).length === 1 && status.nodes[0];
	});
	const vm = services.agentOS.get(["dynamic-apps", fixture.id, before.id]);
	const [running] = plain(await vm.v1.process.list({})).filter(
		(process: any) => process.running,
	);
	await vm.v1.process.signal({ process: running.process, signal: "SIGKILL" });

	// The actor's state is in the Engine, so the call only needs a node. A
	// killed process loses what its actors had not saved yet, which here is
	// at most the last call.
	const count = await waitFor(
		"a call to succeed on a new node",
		120_000,
		() => client.counter.getOrCreate(["k1"]).increment(),
		2000,
	);
	expect(count).toBeGreaterThanOrEqual(2);
	const after = await waitFor("the new node to be ready", 60_000, async () => {
		const status = await appStatus(fixture.app);
		return ready(status).length === 1 && status.nodes[0];
	});
	expect(after.id).not.toBe(before.id);
	expect((await client.counter.get(["k1"]).info()).node).toBe(after.id);
	// The dead node's VM is gone.
	await expect(vm.v1.vm.lease({})).rejects.toThrow();
});
