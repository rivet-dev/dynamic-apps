import { expect, test } from "vitest";
import {
	appClient,
	appStatus,
	cleanUp,
	createApp,
	engine,
	plain,
	services,
	stack,
	waitFor,
} from "./helpers.ts";
import { startServices, stopServices } from "./stack.ts";

/** The app's log lines that say an actor's sleep hook ran. */
async function sleepHooks(id: string): Promise<string[]> {
	const logs = services["dynamicApps.logs"].getOrCreate([id]);
	const { rows } = plain(await logs.read({ afterSeq: 0 }));
	return rows
		.map((row: any) => row.message)
		.filter((message: string) => message.startsWith("sleep hook ran for "));
}

async function readyNode(app: any): Promise<any> {
	return waitFor("one ready node and no other", 90_000, async () => {
		const status = await appStatus(app);
		return (
			status.nodes.length === 1 &&
			status.nodes[0].state === "ready" &&
			status.nodes[0]
		);
	});
}

test("an actor keeps state, sends events and runs its sleep hook across an activate", async () => {
	const { id, app, namespace, release } = await createApp();
	const client = appClient(namespace);
	const counter = client.counter.getOrCreate(["room"]);
	try {
		const events: number[] = [];
		const connection = counter.connect();
		connection.on("count", (count: number) => events.push(Number(count)));
		expect(await connection.increment(1)).toBe(1);
		expect(await connection.increment(1)).toBe(2);
		await waitFor("two events", 10_000, () => events.length === 2);
		expect(events).toEqual([1, 2]);
		await connection.dispose();
		const first = await readyNode(app);
		expect((await counter.info()).node).toBe(first.id);

		// Activating a release replaces the node: the new one first. The
		// actor sleeps on the old node and wakes on the new one.
		const generation = (await appStatus(app)).generation;
		await app.activate({ id: release });
		const second = await waitFor(
			"the node to be replaced",
			120_000,
			async () => {
				const status = await appStatus(app);
				return (
					status.nodes.length === 1 &&
					status.nodes[0].state === "ready" &&
					status.nodes[0].id !== first.id &&
					status.nodes[0]
				);
			},
		);
		expect((await appStatus(app)).generation).toBe(generation + 1);
		await waitFor("the sleep hook to run", 60_000, async () => {
			return (await sleepHooks(id)).length >= 1;
		});

		// Events still arrive from the actor's new node.
		const later: number[] = [];
		const again = counter.connect();
		again.on("count", (count: number) => later.push(Number(count)));
		expect(await again.increment(1)).toBe(3);
		await waitFor(
			"an event from the new node",
			10_000,
			() => later.length === 1,
		);
		expect(later).toEqual([3]);
		await again.dispose();
		expect(await counter.info()).toMatchObject({
			count: 3,
			slept: 1,
			node: second.id,
		});

		// The Engine's request for a node carries the pool's key. With the
		// node connected the request is answered at once, and a wrong or
		// missing key is refused. What the Engine posts with it names the
		// actor, which is not read.
		const { body } = await engine(`/pools/default?namespace=${namespace}`);
		const ask = (url: string) =>
			fetch(url, {
				method: "POST",
				headers: { "Content-Type": "application/json" },
				body: JSON.stringify({
					namespace,
					pool: "default",
					actor_name: "counter",
					actor_id: "none",
				}),
			});
		const taken = await ask(body.pool.scale_up_experimental.url);
		expect(taken.status).toBe(200);
		expect(await taken.text()).toBe("");
		for (const key of ["key=wrong", "key=", ""]) {
			const url = body.pool.scale_up_experimental.url.replace(/key=.*/, key);
			expect((await ask(url)).status).toBe(403);
		}
		const status = await appStatus(app);
		expect(status.nodes.map((node: any) => node.id)).toEqual([second.id]);
	} finally {
		await cleanUp(() => app.delete());
	}
});

test("an actor call succeeds after Services restarts", async () => {
	const { app, namespace } = await createApp();
	const counter = appClient(namespace).counter.getOrCreate(["room"]);
	try {
		expect(await counter.increment(1)).toBe(1);
		const before = await readyNode(app);

		// Every VM of this process stops with it.
		await stopServices(stack, "SIGTERM");
		await startServices(stack);

		// The Engine finds the node gone and asks for one. The app's actor,
		// awake again in the new process, boots it again under its key.
		const count = await waitFor(
			"a call to succeed after the restart",
			180_000,
			() => counter.increment(1),
			2000,
		);
		expect(count).toBe(2);
		const after = await readyNode(app);
		expect(after.id).toBe(before.id);
		expect((await counter.info()).node).toBe(after.id);
	} finally {
		await cleanUp(() => app.delete());
	}
});
