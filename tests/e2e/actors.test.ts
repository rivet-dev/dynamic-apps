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

test("an actor keeps state, sends events and runs its sleep hook across a drain and an activate", async () => {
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

		// The Engine asks for no nodes and names the node, as it does when an
		// app has been idle. The node drains and its actor sleeps.
		const { body } = await engine(`/pools/default?namespace=${namespace}`);
		const drained = await fetch(body.pool.desired_nodes.url, {
			method: "POST",
			headers: { "Content-Type": "application/json" },
			body: JSON.stringify({
				namespace,
				pool: "default",
				desired_nodes: 0,
				drain: [first.id],
			}),
		});
		expect(drained.status).toBe(200);
		expect(await drained.text()).toBe("");
		await waitFor("the sleep hook to run", 60_000, async () => {
			return (await sleepHooks(id)).length >= 1;
		});
		// The Engine may ask for a node again at once: it still counts the
		// actor while the only node stops. So only the drained node must go.
		await waitFor("the drained node to go", 60_000, async () => {
			const { nodes } = await appStatus(app);
			return !nodes.some((node: any) => node.id === first.id);
		});

		// The next call wakes the actor on a new node with its state.
		expect(await counter.increment(1)).toBe(3);
		const second = await readyNode(app);
		expect(second.id).not.toBe(first.id);
		expect(await counter.info()).toMatchObject({
			count: 3,
			slept: 1,
			node: second.id,
		});

		// Activating a release replaces the node: the new one first.
		const generation = (await appStatus(app)).generation;
		await app.activate({ id: release });
		const third = await waitFor(
			"the node to be replaced",
			120_000,
			async () => {
				const status = await appStatus(app);
				return (
					status.nodes.length === 1 &&
					status.nodes[0].state === "ready" &&
					status.nodes[0].id !== second.id &&
					status.nodes[0]
				);
			},
		);
		expect((await appStatus(app)).generation).toBe(generation + 1);
		await waitFor("the second sleep hook to run", 60_000, async () => {
			return (await sleepHooks(id)).length >= 2;
		});

		// Events still arrive from the actor's new node.
		const later: number[] = [];
		const again = counter.connect();
		again.on("count", (count: number) => later.push(Number(count)));
		expect(await again.increment(1)).toBe(4);
		await waitFor(
			"an event from the new node",
			10_000,
			() => later.length === 1,
		);
		expect(later).toEqual([4]);
		await again.dispose();
		expect(await counter.info()).toMatchObject({
			count: 4,
			slept: 2,
			node: third.id,
		});

		// A wrong key changes nothing.
		const refused = await fetch(
			body.pool.desired_nodes.url.replace(/key=.*/, "key=wrong"),
			{
				method: "POST",
				headers: { "Content-Type": "application/json" },
				body: JSON.stringify({
					namespace,
					pool: "default",
					desired_nodes: 0,
					drain: [third.id],
				}),
			},
		);
		expect(refused.status).toBe(403);
		expect((await appStatus(app)).nodes[0].state).toBe("ready");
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
		// awake again in the new process, boots it.
		const count = await waitFor(
			"a call to succeed after the restart",
			180_000,
			() => counter.increment(1),
			2000,
		);
		expect(count).toBe(2);
		const after = await readyNode(app);
		expect(after.id).not.toBe(before.id);
		expect((await counter.info()).node).toBe(after.id);
	} finally {
		await cleanUp(() => app.delete());
	}
});
