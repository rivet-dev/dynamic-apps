// Rivet Services stops every node's VM before it exits, and the nodes' actors
// sleep first.
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "vitest";
import {
	appClient,
	appStatus,
	cleanUp,
	createApp,
	fetchApp,
	stack,
	type TestApp,
	waitFor,
} from "./helpers.ts";
import { stackPids, startServices, stopServices } from "./stack.ts";

/** Between SIGTERM and SIGKILL, Services is given at least this long. */
const BUDGET_MS = 35_000;

/** Starts the app's node, which then serves an actor and HTTP. */
async function oneNode({ id, app, namespace }: TestApp) {
	const counter = appClient(namespace).counter.getOrCreate(["room"]);
	expect(await counter.increment(1)).toBe(1);
	expect((await fetchApp(id, "/")).status).toBe(200);
	await waitFor("the node to be ready", 60_000, async () => {
		const status = await appStatus(app);
		return status.nodes[0]?.state === "ready";
	});
	return counter;
}

/** Signals Services, and checks that no process of a VM outlives it. */
async function stop(): Promise<number> {
	const engine = Number(readFileSync(join(stack.dir, "engine.pid"), "utf8"));
	const took = await stopServices(stack, "SIGTERM", 60_000);
	await waitFor("every VM's process to be gone", 5000, () => {
		return stackPids(stack.port).every((pid) => pid === engine);
	});
	return took;
}

test("sigterm reaches every vm before services exits", async () => {
	const fixture = await createApp();
	try {
		const counter = await oneNode(fixture);

		let took: number;
		try {
			took = await stop();
		} finally {
			await startServices(stack);
		}
		expect(took).toBeLessThan(BUDGET_MS);

		// The node was told to stop: its actor's sleep hook ran and saved
		// what it counted, before the process was gone.
		const info = await waitFor(
			"the actor to wake on a new node",
			180_000,
			() => counter.info(),
			2000,
		);
		expect(info).toMatchObject({ count: 1, slept: 1 });
	} finally {
		await cleanUp(() => fixture.app.delete());
	}
});

test("services exits within the budget when an app ignores sigterm", async () => {
	const fixture = await createApp({}, "stubborn");
	try {
		await oneNode(fixture);

		let took: number;
		try {
			took = await stop();
		} finally {
			await startServices(stack);
		}
		expect(took).toBeLessThan(BUDGET_MS);
		// It was asked to go, got fifteen seconds and was killed.
		// What it printed meanwhile is lost: the actor that keeps the app's logs
		// stops with Services, before the node does.
		expect(took).toBeGreaterThan(15_000);
	} finally {
		await cleanUp(() => fixture.app.delete());
	}
});
