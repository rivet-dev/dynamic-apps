// Experimental: an app gets more nodes under load. Services runs here with a
// hint of 8 actors a node and three nodes at most, so a few dozen actors are
// enough to see the Engine's load request boot a second and a third node.
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { afterAll, beforeAll, expect, test } from "vitest";
import {
	appClient,
	appStatus,
	cleanUp,
	createApp,
	engine,
	type Loose,
	nodeVms,
	poolNodes,
	SEED_APP,
	seed,
	stack,
	type TestApp,
	waitFor,
} from "./helpers.ts";
import { readLog, stackPids, startServices, stopServices } from "./stack.ts";

const HINT = 8;
const MAX_NODES = 3;
const NODE_IDLE_EXIT_MS = 10_000;
/** Between SIGTERM and SIGKILL, Services is given at least this long. */
const BUDGET_MS = 35_000;
const SERVICES_ENV = {
	DYNAMIC_APPS_EXPERIMENTAL_NODE_ACTOR_HINT: String(HINT),
	DYNAMIC_APPS_EXPERIMENTAL_MAX_NODES: String(MAX_NODES),
	DYNAMIC_APPS_NODE_IDLE_EXIT_MS: String(NODE_IDLE_EXIT_MS),
};

let fixture: TestApp;
let client: Loose;
/** Every node the app had before it went back to zero. */
let seen: string[] = [];

beforeAll(async () => {
	// The settings are read when Services starts.
	await stopServices(stack, "SIGTERM");
	await startServices(stack, SERVICES_ENV);
	fixture = await createApp();
	client = appClient(fixture.namespace);
});

afterAll(async () => {
	await cleanUp(
		() => fixture.app.delete(),
		// The files after this one run with the defaults again.
		() => stopServices(stack, "SIGTERM"),
		() => startServices(stack),
	);
});

function key(index: number): string {
	return `k${index}`;
}

function ready(status: any): string[] {
	return status.nodes
		.filter((node: any) => node.state === "ready")
		.map((node: any) => node.id);
}

/** Calls the first `count` actors, which keeps them awake, and returns the node of each. */
async function touch(count: number, on = client): Promise<Map<string, string>> {
	const nodeOf = new Map<string, string>();
	await Promise.all(
		Array.from({ length: count }, async (_, index) => {
			nodeOf.set(key(index), (await on.counter.get([key(index)]).info()).node);
		}),
	);
	return nodeOf;
}

/**
 * Wakes or creates the actors `from` to `to`, five at a time, with the ones
 * before them kept awake.
 */
async function wake(from: number, to: number, on = client): Promise<void> {
	for (let start = from; start < to; start += 5) {
		await touch(start, on);
		await Promise.all(
			Array.from({ length: Math.min(5, to - start) }, (_, index) =>
				on.counter.getOrCreate([key(start + index)]).increment(),
			),
		);
	}
}

/** Waits until the app has this many ready nodes, with `awake` actors kept awake. */
async function readyNodes(
	count: number,
	awake: number,
	of = fixture,
	on = client,
): Promise<string[]> {
	return waitFor(
		`the app to have ${count} ready nodes`,
		60_000,
		async () => {
			await touch(awake, on);
			const nodes = ready(await appStatus(of.app));
			return nodes.length >= count && nodes;
		},
		1000,
	);
}

/** Signals Services, checks that no process of a VM outlives it, and starts it again. */
async function restartServices(): Promise<number> {
	const engine = Number(readFileSync(join(stack.dir, "engine.pid"), "utf8"));
	try {
		const took = await stopServices(stack, "SIGTERM", 60_000);
		await waitFor("every VM's process to be gone", 5000, () => {
			return stackPids(stack.port).every((pid) => pid === engine);
		});
		return took;
	} finally {
		await startServices(stack, SERVICES_ENV);
	}
}

/** How many nodes hold at least `least` of the actors. */
function nodesWith(nodeOf: Map<string, string>, least: number): number {
	const counts = new Map<string, number>();
	for (const node of nodeOf.values()) {
		counts.set(node, (counts.get(node) ?? 0) + 1);
	}
	return [...counts.values()].filter((count) => count >= least).length;
}

test("more awake actors than the hint lead to more nodes, and the actors spread over them", async () => {
	// Ten actors on the app's first node, which is two past the hint. The
	// first call boots the node, and every call succeeds.
	await wake(0, 10);
	const first = new Set((await touch(10)).values());
	expect(first.size).toBe(1);

	// The node asked for another when its eighth actor started. Nothing
	// waited for it: the second node boots beside the calls.
	const two = await readyNodes(2, 10);
	expect(two).toHaveLength(2);
	expect(two).toContain([...first][0]);

	// The next actors go to the node with fewer, which then asks in turn.
	await wake(10, 20);
	expect(nodesWith(await touch(20), 5)).toBe(2);
	const three = await readyNodes(3, 20);
	await wake(20, 30);

	// All thirty are awake, on three nodes, and none of the nodes is new to
	// the Engine or to Services.
	const nodeOf = await touch(30);
	expect(nodeOf.size).toBe(30);
	// The third node is one of the two the Engine compares for two actors
	// in three, so how many it took varies. It took some.
	expect(new Set(nodeOf.values())).toEqual(new Set(three));
	expect(nodesWith(nodeOf, 5)).toBeGreaterThanOrEqual(2);
	const status = await appStatus(fixture.app);
	expect(status.state).toBe("running");
	expect(ready(status).sort()).toEqual([...three].sort());
	const listed = await poolNodes(fixture.namespace);
	expect(listed.map((node) => node.key).sort()).toEqual([...three].sort());
	expect(await nodeVms(fixture.id)).toHaveLength(3);
	seen = three;

	// The nodes came from load requests, which Services answered at once.
	const added = readLog(stack, "services")
		// The log has color codes.
		.replace(/\u001b\[[0-9;]*m/g, "")
		.split("\n")
		.filter(
			(line) =>
				line.includes("experimental load request") &&
				line.includes(fixture.id) &&
				line.includes("added=true"),
		);
	expect(added).toHaveLength(2);
});

test("an app at its most nodes gets no more", async () => {
	// Ten more actors bring every node past the hint. Each asks, and the
	// app stays at three nodes.
	await wake(30, 40);
	const nodeOf = await touch(40);
	expect(new Set(nodeOf.values())).toEqual(new Set(seen));
	const status = await appStatus(fixture.app);
	expect(status.nodes).toHaveLength(MAX_NODES);
	expect(await nodeVms(fixture.id)).toHaveLength(MAX_NODES);
});

test("a new release replaces all three nodes while the actors are called", async () => {
	const next = await seed("v2");
	const keys = Array.from({ length: 40 }, (_, index) => key(index));
	await touch(40);

	// Every actor is called again and again while the release changes.
	const calls: Array<{ key: string; version: string; failed: boolean }> = [];
	let calling = true;
	const caller = (async () => {
		for (let turn = 0; calling; turn++) {
			const actor = keys[turn % keys.length];
			const call = client.counter
				.get([actor])
				.info()
				.then(
					(info: any) =>
						calls.push({ key: actor, version: info.version, failed: false }),
					() => calls.push({ key: actor, version: "", failed: true }),
				);
			if (turn % 8 === 7) await call;
		}
	})();
	try {
		const deployed = await fixture.app.deploy({
			from: { app: SEED_APP, release: next },
		});
		expect(deployed.status).toBe("active");

		// Each node is replaced by one new node, and the old ones go.
		const replaced = await waitFor(
			"three new ready nodes and no old one",
			120_000,
			async () => {
				const status = await appStatus(fixture.app);
				return (
					status.nodes.length === MAX_NODES &&
					ready(status).length === MAX_NODES &&
					status.nodes.every((node: any) => !seen.includes(node.id)) &&
					ready(status)
				);
			},
			500,
		);
		// Every actor answers from the new release.
		await waitFor("every actor on the new release", 60_000, () => {
			const last = new Map<string, string>();
			for (const call of calls) {
				if (!call.failed) last.set(call.key, call.version);
			}
			return keys.every((actor) => last.get(actor) === "v2");
		});
		const listed = await poolNodes(fixture.namespace);
		expect(listed.map((node) => node.key).sort()).toEqual([...replaced].sort());
		await waitFor(
			"the old nodes' VMs to be gone",
			60_000,
			async () => (await nodeVms(fixture.id)).length === MAX_NODES,
		);
		seen = replaced;
	} finally {
		calling = false;
		await caller;
	}
	// A call that is in an old node when its actor is moved off it can fail:
	// the Engine does not send such a call again. Almost none is.
	expect(calls.length).toBeGreaterThan(100);
	const failed = calls.filter((call) => call.failed).length;
	console.log(
		`${failed} of ${calls.length} calls failed during the replacement`,
	);
	expect(
		failed,
		`${failed} of ${calls.length} calls failed`,
	).toBeLessThanOrEqual(Math.ceil(calls.length / 50));
});

test("every actor sleeps, every node exits by itself and the app is at zero VMs", async () => {
	// The actors sleep after ten idle seconds, each node leaves ten seconds
	// after its last actor slept, and the app finds that at its next
	// renewal of the VMs' leases, at most thirty seconds on.
	const status = await waitFor(
		"the app to have no node",
		180_000,
		async () => {
			const status = await appStatus(fixture.app);
			return status.nodes.length === 0 && status;
		},
		3000,
	);
	expect(status.state).toBe("idle");
	expect(await poolNodes(fixture.namespace)).toEqual([]);
	expect(await nodeVms(fixture.id)).toEqual([]);

	// Nothing told a node to stop: each one's process exited with code 0.
	const dropped = readLog(stack, "services")
		.split("\n")
		.filter((line) => line.includes("the node's process is gone"));
	for (const node of seen) {
		const lines = dropped.filter((line) => line.includes(node));
		expect(lines).toHaveLength(1);
		expect(lines[0]).toContain("ExitedCleanly");
	}
});

test("the next call boots exactly one node", async () => {
	expect(await client.counter.getOrCreate([key(0)]).increment()).toBe(2);
	const status = await appStatus(fixture.app);
	expect(status.nodes).toHaveLength(1);
	expect(ready(status)).toHaveLength(1);
	expect(seen).not.toContain(status.nodes[0].id);
	expect(await nodeVms(fixture.id)).toHaveLength(1);
});

test("sigterm reaches every node of an app before services exits", async () => {
	// Two nodes again, with awake actors on both.
	await wake(0, 10);
	await readyNodes(2, 10);
	await wake(10, 16);
	const nodeOf = await touch(16);
	expect(nodesWith(nodeOf, 5)).toBe(2);
	// One actor of each node, and how often it has slept.
	const watched = new Map<string, string>();
	for (const [actor, node] of nodeOf) watched.set(node, actor);
	const before = new Map<string, number>();
	for (const actor of watched.values()) {
		before.set(actor, (await client.counter.get([actor]).info()).slept);
	}

	expect(await restartServices()).toBeLessThan(BUDGET_MS);

	// Both nodes were told to stop: the sleep hook of an actor on each ran,
	// and the actor wakes with what it counted. The app's nodes are booted
	// again under their keys, so it may wake on a node with the same key, in
	// a new process.
	for (const actor of watched.values()) {
		const info = await waitFor(
			"the actor to wake again",
			180_000,
			() => client.counter.get([actor]).info(),
			2000,
		);
		expect(info.slept).toBe((before.get(actor) ?? 0) + 1);
	}
});

test("services exits within the budget when an app on two nodes ignores sigterm", async () => {
	const stubborn = await createApp({}, "stubborn");
	try {
		const on = appClient(stubborn.namespace);
		await wake(0, 10, on);
		await readyNodes(2, 10, stubborn, on);
		await wake(10, 16, on);
		expect(nodesWith(await touch(16, on), 5)).toBe(2);

		// Each node is asked first and killed fifteen seconds later. The two
		// are stopped together, so two nodes take no longer than one.
		const took = await restartServices();
		expect(took).toBeGreaterThan(15_000);
		expect(took).toBeLessThan(BUDGET_MS);
	} finally {
		await cleanUp(() => stubborn.app.delete());
	}
});

test("delete removes an app while the node a load request asked for is booting", async () => {
	const booting = await createApp();
	let deleted = false;
	try {
		const on = appClient(booting.namespace);
		// One short of the hint on the first node. The next actor makes the
		// node ask for another, which Services boots after its answer.
		await wake(0, HINT - 1, on);
		await on.counter.getOrCreate([key(HINT - 1)]).increment();
		await waitFor(
			"a second node to be booting",
			30_000,
			async () => (await appStatus(booting.app)).nodes.length === 2,
			20,
		);
		await booting.app.delete();
		deleted = true;

		// Both VMs go, the one that was booting too, and none comes back.
		await waitFor(
			"the app's VMs to go",
			60_000,
			async () => (await nodeVms(booting.id)).length === 0,
			1000,
		);
		await new Promise((resolve) => setTimeout(resolve, 3000));
		expect(await nodeVms(booting.id)).toEqual([]);
		const pool = await engine(`/pools/default?namespace=${booting.namespace}`);
		expect(pool.status).not.toBe(200);
	} finally {
		if (!deleted) await cleanUp(() => booting.app.delete());
	}
});

test("delete removes an app that runs on several nodes", async () => {
	await wake(0, 10);
	await readyNodes(2, 10);
	await wake(10, 16);
	expect(await nodeVms(fixture.id)).toHaveLength(2);

	await fixture.app.delete();
	await waitFor(
		"the app's VMs to go",
		60_000,
		async () => (await nodeVms(fixture.id)).length === 0,
		1000,
	);
	// The namespace went with its nodes.
	const pool = await engine(`/pools/default?namespace=${fixture.namespace}`);
	expect(pool.status).not.toBe(200);
});
