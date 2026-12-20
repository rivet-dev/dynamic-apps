// Experimental: previews. An app that starts as a copy of another app, or of
// a namespace that Dynamic Apps did not make.
import { spawn } from "node:child_process";
import { join } from "node:path";
import { createDynamicApps } from "@rivet-dev/dynamic-apps";
import { createClient } from "rivetkit/client";
import { afterAll, expect, test } from "vitest";
import {
	appClient,
	cleanUp,
	createApp,
	engine,
	fetchApp,
	type Loose,
	poolNodes,
	SEED_APP,
	seed,
	stack,
	stateSaved,
	unique,
	waitFor,
} from "./helpers.ts";
import { PLAIN_NAMESPACE, startServices, stopServices } from "./stack.ts";

const apps = createDynamicApps({
	endpoint: stack.endpoint,
	token: stack.token,
});

async function deploySeed(id: string, version = "v1"): Promise<void> {
	await apps.deploy(id, {
		from: { app: SEED_APP, release: await seed(version) },
	});
}

test("a preview starts with the app's data, and neither sees what the other writes", async () => {
	const production = await createApp();
	const id = unique("preview");
	let made = false;
	try {
		const before = appClient(production.namespace).counter;
		expect(await before.getOrCreate(["room"]).increment(5)).toBe(5);
		await stateSaved();

		const preview = await apps.create(id, {
			experimentalForkFrom: { app: production.id },
		});
		made = true;
		expect(preview.experimentalPreview?.forkedFrom).toBe(production.namespace);
		const week = 7 * 24 * 3600 * 1000;
		const left = (preview.experimentalPreview?.expiresAt ?? 0) - Date.now();
		expect(Math.abs(left - week)).toBeLessThan(60_000);
		// It has the data and not the release: another one is deployed to it.
		expect(preview.activeRelease).toBeNull();
		await deploySeed(id, "v2");

		const copy: Loose = (apps.client(preview) as Loose).counter;
		expect(await copy.get(["room"]).info()).toMatchObject({
			count: 5,
			version: "v2",
		});
		expect(await copy.get(["room"]).increment(10)).toBe(15);
		expect(await before.get(["room"]).increment(1)).toBe(6);
		expect(await copy.get(["room"]).increment(1)).toBe(16);
		// Its fetch handler calls its own actors, on its own URL.
		const counted = await fetchApp(id, "/count?key=room&existing=1");
		expect(await counted.json()).toEqual({ count: 17 });
		expect((await before.get(["room"]).info()).count).toBe(6);
		expect(await (await fetchApp(production.id, "/")).text()).toBe(
			"hello from v1",
		);

		// The preview reads the app's data, so the app cannot go first, and
		// asking for it leaves the app as it was.
		await expect(apps.delete(production.id)).rejects.toMatchObject({
			code: "app_has_previews",
		});
		expect(await before.get(["room"]).increment(1)).toBe(7);
		await apps.delete(id);
		made = false;
	} finally {
		if (made) await cleanUp(() => apps.delete(id));
		await cleanUp(() => production.app.delete());
	}
});

test("an id is used again after its app was deleted, for a preview and for an app", async () => {
	const production = await createApp();
	const id = unique("pr");
	try {
		const counter = appClient(production.namespace).counter;
		const namespaces: string[] = [];
		// A pull request that is opened, closed and opened again, after which
		// its name becomes an ordinary app.
		for (const fork of [true, true, false]) {
			await counter.getOrCreate(["room"]).increment(1);
			await stateSaved();
			const app = await apps.create(id, {
				experimentalForkFrom: fork ? { app: production.id } : undefined,
			});
			namespaces.push(app.namespace);
			await deploySeed(id);
			const own: Loose = (apps.client(id) as Loose).counter;
			// Each one starts from the data as it is now, or from none.
			const count = await own.getOrCreate(["room"]).increment(100);
			expect(count).toBe(fork ? 100 + namespaces.length : 100);
			expect(await (await fetchApp(id, "/")).text()).toBe("hello from v1");
			await apps.delete(id);
		}
		expect(namespaces).toEqual([
			`dynamic-app-${id}`,
			`dynamic-app2-${id}`,
			`dynamic-app3-${id}`,
		]);
	} finally {
		await cleanUp(() => production.app.delete());
	}
});

test("a production namespace that runs no Dynamic App is copied, and keeps serving unchanged", async () => {
	const pool = "workers";
	const created = await engine("/namespaces", {
		method: "POST",
		body: { name: PLAIN_NAMESPACE },
	});
	expect(created.status, JSON.stringify(created.body)).toBe(200);
	const node = spawn(
		process.execPath,
		[join(import.meta.dirname, "plain-app.ts")],
		{
			env: {
				...process.env,
				RIVET_ENDPOINT: stack.endpoint,
				RIVET_TOKEN: stack.token,
				RIVET_NAMESPACE: PLAIN_NAMESPACE,
				RIVET_POOL: pool,
			},
			stdio: ["ignore", "inherit", "inherit"],
		},
	);
	const id = unique("preview");
	let made = false;
	try {
		await waitFor("the production node to connect", 60_000, async () => {
			const path = `/pools/${pool}/nodes?namespace=${PLAIN_NAMESPACE}`;
			return ((await engine(path)).body.nodes ?? []).length === 1;
		});
		const production: Loose = createClient({
			endpoint: stack.endpoint,
			token: stack.token,
			namespace: PLAIN_NAMESPACE,
			poolName: pool,
			disableMetadataLookup: true,
		});
		const keys = Array.from({ length: 20 }, (_, index) => `k${index}`);
		await Promise.all(
			keys.map((key, index) =>
				production.counter.getOrCreate([key]).increment(index + 1),
			),
		);
		await stateSaved();
		const settings = async () =>
			(await engine(`/pools/${pool}?namespace=${PLAIN_NAMESPACE}`)).body;
		const poolBefore = await settings();

		const preview = await apps.create(id, {
			experimentalForkFrom: { namespace: PLAIN_NAMESPACE, pool },
		});
		made = true;
		expect(preview.pool).toBe(pool);
		await deploySeed(id);
		const copy: Loose = (apps.client(preview) as Loose).counter;
		// The copies run in the preview's VM, with production's state, and a
		// new actor can be made beside them.
		const infos = await Promise.all(keys.map((key) => copy.get([key]).info()));
		expect(infos.map((info) => info.count)).toEqual(
			keys.map((_, index) => index + 1),
		);
		expect(new Set(infos.map((info) => info.version))).toEqual(new Set(["v1"]));
		await Promise.all(keys.map((key) => copy.get([key]).increment(1000)));
		expect(await copy.getOrCreate(["new"]).increment(1)).toBe(1);
		expect(await (await fetchApp(id, "/count?key=k0")).json()).toEqual({
			count: 1002,
		});

		// Production's own node still runs its actors, on its own state.
		const after = await Promise.all(
			keys.map((key) => production.counter.get([key]).info()),
		);
		expect(after).toEqual(
			keys.map((_, index) => ({ count: index + 1, version: "production" })),
		);
		await expect(production.counter.get(["new"]).info()).rejects.toThrow();
		expect(await settings()).toEqual(poolBefore);
		expect(await poolNodes(preview.namespace)).toEqual([]);

		// Deleting the preview leaves production as it was.
		await apps.delete(id);
		made = false;
		expect(await production.counter.get(["k3"]).increment(1)).toBe(5);
	} finally {
		if (made) await cleanUp(() => apps.delete(id));
		node.kill("SIGTERM");
	}
});

test("a namespace that Services does not list is not copied", async () => {
	const id = unique("preview");
	await expect(
		apps.create(id, { experimentalForkFrom: { namespace: "default" } }),
	).rejects.toMatchObject({ code: "fork_not_allowed" });
	// Nothing was made: the id takes an app.
	await expect(apps.get(id)).rejects.toMatchObject({ code: "app_not_found" });
	const app = await apps.create(id);
	expect(app.namespace).toBe(`dynamic-app-${id}`);
	await apps.delete(id);
});

test("a preview deletes itself when its time is over, which a deploy extends", async () => {
	await stopServices(stack, "SIGTERM");
	await startServices(stack, {
		DYNAMIC_APPS_EXPERIMENTAL_PREVIEW_TTL_MS: "40000",
	});
	const production = await createApp();
	try {
		const id = unique("preview");
		const created = Date.now();
		await apps.create(id, { experimentalForkFrom: { app: production.id } });
		await new Promise((resolve) => setTimeout(resolve, 15_000));
		await deploySeed(id);
		const deployed = Date.now();
		// Past the first time, it is there because of the deploy.
		await new Promise((resolve) =>
			setTimeout(resolve, Math.max(0, created + 45_000 - Date.now())),
		);
		expect(await (await fetchApp(id, "/")).text()).toBe("hello from v1");
		await waitFor(
			"the preview to be gone",
			60_000,
			() =>
				apps.get(id).then(
					() => false,
					(error) => error.code === "app_not_found",
				),
			500,
		);
		expect(Date.now() - deployed).toBeGreaterThan(35_000);
		// An app that is no preview stays, and can go now.
		expect((await apps.get(production.id)).experimentalPreview).toBeUndefined();
		await apps.delete(production.id);
	} catch (error) {
		await cleanUp(() => production.app.delete());
		throw error;
	}
});

afterAll(async () => {
	await cleanUp(
		() => stopServices(stack, "SIGTERM"),
		() => startServices(stack),
	);
});
