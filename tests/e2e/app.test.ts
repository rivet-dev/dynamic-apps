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

test("create makes a namespace and a pool that asks Services to scale up", async () => {
	const id = unique("e2e");
	const app = apps.getOrCreate([id]);
	try {
		const created = plain(
			await app.create({
				env: { LOG_LEVEL: "info" },
				vm: { memoryMb: 256 },
			}),
		);
		expect(created).toMatchObject({
			id,
			activeRelease: null,
			generation: 0,
			config: {
				env: { LOG_LEVEL: "info" },
				vm: { memoryMb: 256, network: "deny" },
			},
		});
		expect(plain(await app.get())).toEqual(created);

		// The Engine posts to this URL when an actor of the app finds no
		// node, and waits this long for the answer. Experimental: it also
		// posts when a node of the app holds this many actors.
		const { status, body } = await engine(
			`/pools/default?namespace=dynamic-app-${id}`,
		);
		expect(status).toBe(200);
		expect(body.pool).toMatchObject({
			drain_on_version_upgrade: true,
			scale_up: {
				timeout_ms: 35_000,
				experimental_actors_per_node_hint: 900,
			},
		});
		expect(body.pool.scale_up.url).toMatch(
			new RegExp(
				`^${stack.servicesUrl}/dynamic-apps/v1/apps/${id}/scale-up\\?key=[0-9a-f]{64}$`,
			),
		);
		// The settings of the multi-node design are gone.
		await expect(app.update({ scaling: { maxNodes: 2 } })).rejects.toThrow();

		// An update keeps what it does not name. A changed `vm` raises the
		// generation, which would replace a node if the app had one.
		const updated = plain(await app.update({ vm: { network: "allow" } }));
		expect(updated.config).toEqual({
			env: { LOG_LEVEL: "info" },
			vm: { memoryMb: 256, network: "allow" },
		});
		expect(plain(await app.update({})).config).toEqual(updated.config);
		expect(plain(await app.status())).toEqual({
			state: "empty",
			activeRelease: null,
			generation: 1,
			nodes: [],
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

test("delete removes an app whose actors are awake", async () => {
	const { id, app, namespace } = await createApp();
	let deleted = false;
	try {
		const client = appClient(namespace);
		const keys = Array.from({ length: 10 }, (_, index) => `k${index}`);
		expect(
			await Promise.all(
				keys.map((key) => client.counter.getOrCreate([key]).increment()),
			),
		).toEqual(Array(10).fill(1));
		// All ten are awake on the app's one node.
		const infos = await Promise.all(
			keys.map((key) => client.counter.get([key]).info()),
		);
		const status = await appStatus(app);
		expect(status.nodes).toHaveLength(1);
		expect(new Set(infos.map((info) => info.node))).toEqual(
			new Set([status.nodes[0].id]),
		);
		// The Engine's actor list can be a moment behind on a busy machine.
		await waitFor(
			"the node's VM to be listed",
			10_000,
			async () => (await nodeVms(id)).length === 1,
		);

		// The Engine asks for a node again the moment the node goes, because
		// its actors were awake. When it does depends on its timing, so the
		// test sends the same request all through the delete. Every other
		// one is a load request, as from the node at its actor hint, which
		// would add a second node.
		const { body } = await engine(`/pools/default?namespace=${namespace}`);
		const ask = async (load = false) => {
			const response = await fetch(body.pool.scale_up.url, {
				method: "POST",
				headers: { "Content-Type": "application/json" },
				body: JSON.stringify({
					namespace,
					pool: "default",
					actor_name: "counter",
					actor_id: "none",
					...(load
						? { reason: "load", node: status.nodes[0].id, actor_count: 900 }
						: {}),
				}),
			});
			return response.status;
		};
		// While the node is connected the request is answered at once.
		expect(await ask()).toBe(200);
		const answers: number[] = [];
		let asking = true;
		const asks = (async () => {
			while (asking) {
				answers.push(await ask(answers.length % 2 === 1));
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
		expect(await ask(true)).not.toBe(200);

		// No VM is left, and none comes back.
		await waitFor(
			"the VM of the app's node to be gone",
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

/** The ids of the logs actors of this app that are not destroyed. */
async function logsActors(id: string): Promise<string[]> {
	const ids: string[] = [];
	let cursor: string | undefined;
	do {
		const query = new URLSearchParams({
			namespace: "default",
			name: "dynamicApps.logs",
		});
		if (cursor) query.set("cursor", cursor);
		const { body } = await engine(`/actors?${query}`);
		for (const actor of body.actors ?? []) {
			if (actor.key === id && actor.destroy_ts == null) {
				ids.push(actor.actor_id);
			}
		}
		cursor = body.pagination?.cursor ?? undefined;
	} while (cursor);
	return ids;
}

test("delete removes an app whose first actor call is still booting its node", async () => {
	const { id, app, namespace } = await createApp();
	let deleted = false;
	try {
		// The call finds no node, and the Engine asks for one. It is not
		// awaited: the app is deleted while its node boots.
		const call = appClient(namespace)
			.counter.getOrCreate(["a"])
			.increment()
			.then(
				() => "answered",
				() => "failed",
			);
		await waitFor(
			"the app's node to be booting",
			30_000,
			async () => (await appStatus(app)).nodes.length === 1,
			20,
		);
		const started = Date.now();
		await app.delete();
		deleted = true;
		expect(Date.now() - started).toBeLessThan(15_000);

		// The call ends, the node's VM goes and none comes back.
		expect(await call).toBe("failed");
		await waitFor(
			"the VM of the app's node to be gone",
			30_000,
			async () => (await nodeVms(id)).length === 0,
		);
		await sleep(3000);
		expect(await nodeVms(id)).toEqual([]);
		await expect(apps.get([id]).get()).rejects.toThrow();
		const pool = await engine(`/pools/default?namespace=${namespace}`);
		expect(pool.status).not.toBe(200);
	} finally {
		if (!deleted) await cleanUp(() => app.delete());
	}
});

test("delete empties the app's logs, and a line a node prints on its way out makes no second logs actor", async () => {
	const { id, app, namespace } = await createApp();
	let deleted = false;
	try {
		// An awake actor, whose sleep hook prints when the node is stopped.
		expect(
			await appClient(namespace).counter.getOrCreate(["a"]).increment(),
		).toBe(1);
		await waitFor(
			"the app to have logs",
			30_000,
			async () => (await logsActors(id)).length === 1,
		);
		const [before] = await logsActors(id);

		const deleting = Date.now();
		await app.delete();
		deleted = true;

		// The node gets SIGTERM, its actor's sleep hook prints, and the line
		// reaches Services after the delete has returned. It finds the logs
		// actor that was there, emptied, and makes no other. That actor
		// destroys itself six minutes later, which this test does not wait
		// for.
		const seen = new Set<string>();
		for (let look = 0; look < 15; look++) {
			for (const actor of await logsActors(id)) seen.add(actor);
			await sleep(1000);
		}
		expect([...seen]).toEqual([before]);
		const logs = services["dynamicApps.logs"].get([id]);
		const { rows } = plain(await logs.read({ afterSeq: 0 }));
		// The rows from before the delete went with it.
		expect(
			rows.filter((row: any) => Number(row.tsMs) < deleting - 1000),
		).toEqual([]);
	} finally {
		if (!deleted) await cleanUp(() => app.delete());
	}
});
