import { afterAll, beforeAll, expect, test } from "vitest";
import {
	appClient,
	appStatus,
	cleanUp,
	createApp,
	type Loose,
	nodeVms,
	plain,
	poolNodes,
	services,
	stack,
	type TestApp,
	waitFor,
} from "./helpers.ts";
import { readLog } from "./stack.ts";

// One app for the file: it starts cold, runs every actor on its one node,
// returns to zero and starts again, in that order.
let fixture: TestApp;
let client: Loose;
/** The node the first test boots, which leaves by itself later. */
let first: string;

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
	expect(await nodeVms(fixture.id)).toEqual([]);

	// The actor finds no node, and the Engine asks Services for one. Its
	// answer comes when the node has connected, so the call just succeeds.
	expect(await client.counter.getOrCreate(["k0"]).increment()).toBe(1);

	// The node was ready before the call returned.
	const status = await appStatus(fixture.app);
	expect(status.state).toBe("running");
	expect(status.nodes).toHaveLength(1);
	expect(status.nodes[0]).toMatchObject({
		state: "ready",
		release: fixture.release,
	});
	first = status.nodes[0].id;
});

test("the node list key equals the vm id", async () => {
	const nodes = await poolNodes(fixture.namespace);
	expect(nodes.map((node) => node.key)).toEqual([first]);
	// The same id names the node's VM, which runs one process: the app.
	const vm = services.agentOS.get(["dynamic-apps", fixture.id, first]);
	expect(plain(await vm.v1.vm.lease({})).processes).toBe(1);
	expect(await nodeVms(fixture.id)).toEqual([
		`dynamic-apps/${fixture.id}/${first}`,
	]);
	// The actor says which node it runs on.
	const info = await client.counter.get(["k0"]).info();
	expect(info.node).toBe(first);
});

test("sixty-five actors all run on the one node", async () => {
	const keys = Array.from({ length: 65 }, (_, index) => `k${index}`);
	// An actor sleeps after ten idle seconds. Calling it keeps it awake.
	const nodeOf = new Map<string, string>();
	const touch = async (count: number) => {
		for (let start = 0; start < count; start += 13) {
			await Promise.all(
				keys.slice(start, Math.min(start + 13, count)).map(async (key) => {
					nodeOf.set(key, (await client.counter.get([key]).info()).node);
				}),
			);
		}
	};
	const counts: number[] = [];
	for (let start = 0; start < 65; start += 13) {
		await touch(start);
		counts.push(
			...(await Promise.all(
				keys
					.slice(start, start + 13)
					.map((key) => client.counter.getOrCreate([key]).increment()),
			)),
		);
	}
	// `k0` was called before. Every other actor is new.
	expect(counts).toEqual([2, ...Array(64).fill(1)]);

	// All 65 are awake at once, and every one is on the node that was there.
	await touch(65);
	expect(nodeOf.size).toBe(65);
	expect(new Set(nodeOf.values())).toEqual(new Set([first]));
	const status = await appStatus(fixture.app);
	expect(status.nodes.map((node: any) => [node.id, node.state])).toEqual([
		[first, "ready"],
	]);
	expect(await nodeVms(fixture.id)).toHaveLength(1);
});

test("idle actors sleep, the node exits by itself and the app returns to zero VMs", async () => {
	// The actors sleep after ten idle seconds. A minute after the last one
	// slept the node leaves the pool and its process exits. The app finds
	// that at its next renewal of the VM's lease, at most thirty seconds on.
	const status = await waitFor(
		"the app to have no node",
		240_000,
		async () => {
			const status = await appStatus(fixture.app);
			return status.nodes.length === 0 && status;
		},
		3000,
	);
	expect(status.state).toBe("idle");
	expect(await poolNodes(fixture.namespace)).toEqual([]);
	expect(await nodeVms(fixture.id)).toEqual([]);

	// Nothing told the node to stop: its process exited with code 0.
	const dropped = readLog(stack, "services")
		.split("\n")
		.filter((line) => line.includes("the node's process is gone"));
	expect(dropped.filter((line) => line.includes(first))).toHaveLength(1);
	expect(dropped.find((line) => line.includes(first))).toContain(
		"ExitedCleanly",
	);

	// Each actor's sleep hook ran before that.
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
});

test("the next call boots a node again", async () => {
	// The state outlives the node.
	expect(await client.counter.getOrCreate(["k1"]).increment()).toBe(2);
	const status = await appStatus(fixture.app);
	expect(ready(status)).toHaveLength(1);
	expect(status.nodes[0].id).not.toBe(first);
	expect((await client.counter.get(["k1"]).info()).node).toBe(
		status.nodes[0].id,
	);
	expect(await nodeVms(fixture.id)).toHaveLength(1);
});

test("a killed node's process is booted again under the same key within seconds", async () => {
	const before = (await appStatus(fixture.app)).nodes[0];
	expect(before.state).toBe("ready");
	const vm = services.agentOS.get(["dynamic-apps", fixture.id, before.id]);
	const [running] = plain(await vm.v1.process.list({})).filter(
		(process: any) => process.running,
	);
	await vm.v1.process.signal({ process: running.process, signal: "SIGKILL" });
	const killed = Date.now();

	// The VM tells the app's actor at once, which spawns the app again in
	// the same VM. Its envoy connects with the node's key, and the Engine
	// moves the dead process's actors to it instead of waiting out its lost
	// threshold. A killed process loses what its actors had not saved yet,
	// which here is at most the last call.
	const count = await waitFor(
		"a call to succeed on the node booted again",
		60_000,
		() => client.counter.getOrCreate(["k1"]).increment(),
		250,
	);
	const recoveredMs = Date.now() - killed;
	expect(count).toBeGreaterThanOrEqual(2);
	expect(recoveredMs).toBeLessThan(15_000);
	const after = await waitFor(
		"the node to be ready again",
		30_000,
		async () => {
			const status = await appStatus(fixture.app);
			return ready(status).length === 1 && ready(status)[0];
		},
	);
	expect(after.id).toBe(before.id);
	expect((await client.counter.get(["k1"]).info()).node).toBe(before.id);
	// The same VM runs the app again, and it is the app's only VM.
	expect(
		plain(await vm.v1.process.list({})).filter(
			(process: any) => process.running,
		),
	).toHaveLength(1);
	expect(await nodeVms(fixture.id)).toEqual([
		`dynamic-apps/${fixture.id}/${before.id}`,
	]);
});
