import { setTimeout as sleep } from "node:timers/promises";
import { expect, test } from "vitest";
import {
	appClient,
	appStatus,
	cleanUp,
	createApp,
	engine,
	nodeVms,
	plain,
	services,
	stack,
	unique,
	waitFor,
} from "./helpers.ts";

const apps = services["dynamicApps.app"];

test("create makes a namespace and a pool with slots and desired_nodes", async () => {
	const id = unique("e2e");
	const app = apps.getOrCreate([id]);
	try {
		const created = plain(
			await app.create({
				env: { LOG_LEVEL: "info" },
				scaling: { maxActorsPerNode: 10 },
			}),
		);
		expect(created).toMatchObject({
			id,
			activeRelease: null,
			generation: 0,
			config: {
				env: { LOG_LEVEL: "info" },
				vm: { memoryMb: 128, network: "deny" },
				scaling: { minNodes: 0, maxNodes: 8, maxActorsPerNode: 10 },
			},
		});
		expect(plain(await app.get())).toEqual(created);

		const { status, body } = await engine(
			`/pools/default?namespace=dynamic-app-${id}`,
		);
		expect(status).toBe(200);
		expect(body.pool).toMatchObject({
			slots_per_node: 10,
			headroom_slots: 3,
			drain_on_version_upgrade: true,
			desired_nodes: { timeout_ms: 30_000 },
		});
		expect(body.pool.desired_nodes.url).toMatch(
			new RegExp(
				`^${stack.servicesUrl}/dynamic-apps/v1/apps/${id}/desired-nodes\\?key=[0-9a-f]{64}$`,
			),
		);

		// An update puts the pool again and keeps what it does not name.
		const updated = plain(await app.update({ scaling: { minNodes: 0 } }));
		expect(updated.config.env).toEqual({ LOG_LEVEL: "info" });
		expect(plain(await app.update({})).config).toEqual(updated.config);
		expect(plain(await app.status())).toMatchObject({
			state: "empty",
			nodes: [],
			actors: 0,
		});

		await expect(app.create({})).rejects.toMatchObject({ code: "app_exists" });
		await expect(
			app.update({ env: { RIVET_TOKEN: "x" } }),
		).rejects.toMatchObject({ code: "reserved_env_key" });
		// An app that was never created has no actor.
		await expect(apps.get([unique("e2e")]).get()).rejects.toThrow();
	} finally {
		await cleanUp(() => app.delete());
	}
});

test("an actor token opens that actor and no other", async () => {
	const { app, namespace } = await createApp();
	try {
		const token = plain(
			await app.actorToken({ actor: { name: "counter", key: ["a"] } }),
		);
		expect(token.namespace).toBe(namespace);
		expect(token.expiresAt).toBeGreaterThan(Date.now() + 800_000);

		// A browser holds only the token and the actor's id. It calls the
		// actor and listens to it over a connection.
		const browser = appClient(namespace, token.token);
		const counter = browser.counter.getForId(token.actorId);
		expect(await counter.increment(2)).toBe(2);
		const events: number[] = [];
		const connection = counter.connect();
		connection.on("count", (count: number) => events.push(Number(count)));
		expect(await connection.increment(1)).toBe(3);
		await waitFor("an event", 10_000, () => events.length === 1);
		expect(events).toEqual([3]);
		await connection.dispose();
		// The token names an actor by id. It cannot look one up by key.
		await expect(browser.counter.get(["a"]).increment()).rejects.toThrow();

		const other = plain(
			await app.actorToken({ actor: { name: "counter", key: ["b"] } }),
		);
		expect(other.actorId).not.toBe(token.actorId);
		await expect(
			browser.counter.getForId(other.actorId).increment(),
		).rejects.toThrow();
		await expect(browser.counter.get(["b"]).increment()).rejects.toThrow();
		await expect(
			browser.counter.getOrCreate(["c"]).increment(),
		).rejects.toThrow();
		// It manages nothing.
		for (const path of [
			`/actors?namespace=${namespace}&name=counter`,
			`/pools/default?namespace=${namespace}`,
		]) {
			expect((await engine(path, { token: token.token })).status).toBe(403);
		}
		// The other token reaches its own actor, which the first call left alone.
		expect(
			await appClient(namespace, other.token)
				.counter.getForId(other.actorId)
				.increment(),
		).toBe(1);

		await expect(
			app.actorToken({ actor: { name: "counter", key: ["a"] }, ttlSeconds: 0 }),
		).rejects.toMatchObject({ code: "invalid_ttl" });
	} finally {
		await cleanUp(() => app.delete());
	}
});

test("an expired actor token is refused", async () => {
	const { app, namespace } = await createApp();
	try {
		const token = plain(
			await app.actorToken({
				actor: { name: "counter", key: ["a"] },
				ttlSeconds: 1,
			}),
		);
		const counter = appClient(namespace, token.token).counter.getForId(
			token.actorId,
		);
		expect(await counter.increment()).toBe(1);
		// The Engine allows a token half a minute of clock difference.
		await waitFor(
			"the token to be refused",
			60_000,
			async () => {
				try {
					await counter.increment();
					return false;
				} catch {
					return true;
				}
			},
			2000,
		);
		// The actor is still there for a token that is good.
		expect(
			await appClient(namespace).counter.get(["a"]).increment(),
		).toBeGreaterThan(1);
	} finally {
		await cleanUp(() => app.delete());
	}
});

test("delete removes the namespace", async () => {
	const { id, app, namespace } = await createApp();
	// A node is running when the app is deleted.
	expect(
		await appClient(namespace).counter.getOrCreate(["a"]).increment(),
	).toBe(1);
	expect((await engine(`/pools/default?namespace=${namespace}`)).status).toBe(
		200,
	);
	const node = plain(await app.status()).nodes[0];

	await app.delete();

	// The Engine keeps the name of a namespace it removed and serves nothing
	// from it.
	const pool = await engine(`/pools/default?namespace=${namespace}`);
	expect(pool.status).not.toBe(200);
	const removed = await waitFor(
		"the namespace to be archived",
		60_000,
		async () => {
			const { body } = await engine("/namespaces?limit=100");
			const listed = (body.namespaces ?? []).find(
				(item: any) => item.name === namespace,
			);
			return (!listed || listed.status === "archived") && { listed };
		},
	);
	expect(removed.listed?.status ?? "archived").toBe("archived");
	await expect(
		appClient(namespace).counter.getOrCreate(["a"]).increment(),
	).rejects.toThrow();
	// The app's actor, its node's VM and its logs are gone.
	await expect(apps.get([id]).get()).rejects.toThrow();
	await expect(
		services.agentOS.get(["dynamic-apps", id, node.id]).v1.vm.lease({}),
	).rejects.toThrow();
	// The id is spent: an app with it cannot be made again.
	await expect(apps.getOrCreate([id]).create({})).rejects.toMatchObject({
		code: "app_id_taken",
	});
});

test("delete removes an app whose actors are awake on several nodes", async () => {
	// A node holds four actors, so ten need three nodes.
	const { id, app, namespace } = await createApp({
		scaling: { maxActorsPerNode: 4 },
	});
	let deleted = false;
	try {
		const client = appClient(namespace);
		const keys = Array.from({ length: 10 }, (_, index) => `k${index}`);
		for (const key of keys) {
			// A call that reaches a node as it fills is refused and made again.
			await waitFor(
				`actor ${key} to answer`,
				60_000,
				() => client.counter.getOrCreate([key]).increment(),
				500,
			);
		}
		// An actor sleeps after ten idle seconds. Calling it keeps it awake.
		const nodes = await waitFor(
			"ten awake actors on three ready nodes",
			120_000,
			async () => {
				const infos = await Promise.all(
					keys.map((key) => client.counter.get([key]).info()),
				);
				const nodes = new Set(infos.map((info) => info.node));
				const status = await appStatus(app);
				const ready = status.nodes.filter(
					(node: any) => node.state === "ready",
				);
				return (
					nodes.size >= 3 && ready.length >= 3 && status.actors === 10 && nodes
				);
			},
			1000,
		);
		expect((await nodeVms(id)).length).toBeGreaterThanOrEqual(nodes.size);

		// The Engine asks for the nodes again the moment they go, because
		// their actors were awake. When it does depends on its timing, so the
		// test sends the same request all through the delete.
		const { body } = await engine(`/pools/default?namespace=${namespace}`);
		const ask = async () => {
			const response = await fetch(body.pool.desired_nodes.url, {
				method: "POST",
				headers: { "Content-Type": "application/json" },
				body: JSON.stringify({
					namespace,
					pool: "default",
					desired_nodes: nodes.size,
					drain: [],
				}),
			});
			return response.status;
		};
		const answers: number[] = [];
		let asking = true;
		const asks = (async () => {
			while (asking) {
				answers.push(await ask());
				await sleep(50);
			}
		})();

		// The app boots no node for those requests, so the namespace can be
		// removed.
		const started = Date.now();
		try {
			await app.delete();
		} finally {
			asking = false;
			await asks;
		}
		deleted = true;
		expect(Date.now() - started).toBeLessThan(15_000);
		// Requests arrived while the delete ran, and the app takes none now.
		expect(answers.length).toBeGreaterThan(1);
		expect(await ask()).not.toBe(200);

		// No VM is left, and none comes back.
		await waitFor(
			"the VMs of the app's nodes to be gone",
			30_000,
			async () => (await nodeVms(id)).length === 0,
		);
		await sleep(3000);
		expect(await nodeVms(id)).toEqual([]);
		// The app and its namespace are gone.
		await expect(apps.get([id]).get()).rejects.toThrow();
		const pool = await engine(`/pools/default?namespace=${namespace}`);
		expect(pool.status).not.toBe(200);
	} finally {
		if (!deleted) await cleanUp(() => app.delete());
	}
});
