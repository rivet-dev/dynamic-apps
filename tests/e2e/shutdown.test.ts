// Rivet Services stops every VM before it exits: the VMs that serve HTTP
// first, then the nodes, whose actors sleep.
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "vitest";
import {
	appClient,
	appStatus,
	cleanUp,
	createApp,
	fetchApp,
	plain,
	services,
	stack,
	type TestApp,
	waitFor,
} from "./helpers.ts";
import { stackPids, startServices, stopServices } from "./stack.ts";

/** Between SIGTERM and SIGKILL, Services is given at least this long. */
const BUDGET_MS = 35_000;

/** Starts one node and one VM that serves HTTP for the app. */
async function oneNodeAndOneHttpVm({ id, app, namespace }: TestApp) {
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
		const counter = await oneNodeAndOneHttpVm(fixture);

		let took: number;
		try {
			took = await stop();
		} finally {
			await startServices(stack);
		}
		expect(took).toBeLessThan(BUDGET_MS);

		// The VM that served HTTP was told to stop while the app's logs still
		// took rows.
		const logs = services["dynamicApps.logs"].getOrCreate([fixture.id]);
		const rows = plain(await logs.read({ afterSeq: 0 })).rows;
		const lines = rows.map((row: any) => `${row.source}: ${row.message}`);
		expect(lines, lines.join("\n")).toContain("http: the http vm got SIGTERM");
		// The node was told to stop too: its actor's sleep hook ran and saved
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
		await oneNodeAndOneHttpVm(fixture);

		let took: number;
		try {
			took = await stop();
		} finally {
			await startServices(stack);
		}
		expect(took).toBeLessThan(BUDGET_MS);
		// It was asked first, and killed when it did not go.
		const logs = services["dynamicApps.logs"].getOrCreate([fixture.id]);
		const rows = plain(await logs.read({ afterSeq: 0 })).rows;
		const lines = rows.map((row: any) => `${row.source}: ${row.message}`);
		expect(lines, lines.join("\n")).toContain("http: ignoring SIGTERM");
		// The VM that served HTTP got five seconds and the node fifteen.
		expect(took).toBeGreaterThan(15_000);
	} finally {
		await cleanUp(() => fixture.app.delete());
	}
});
