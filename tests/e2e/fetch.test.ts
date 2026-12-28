import { createDynamicApps } from "@rivet-dev/dynamic-apps";
import { expect, test } from "vitest";
import {
	appClient,
	appStatus,
	appUrl,
	cleanUp,
	createApp,
	engine,
	fetchApp,
	plain,
	poolNodes,
	SEED_APP,
	seed,
	seedFiles,
	services,
	stack,
	unique,
	vanillaApp,
	waitFor,
} from "./helpers.ts";

const apps = createDynamicApps({
	endpoint: stack.endpoint,
	token: stack.token,
});

test("a request with no token boots a cold app's node and gets its answer", async () => {
	const { id, app } = await createApp({ env: { LOG_LEVEL: "debug" } });
	try {
		expect(plain(await app.get()).url).toBe(appUrl(id));
		expect(await appStatus(app)).toMatchObject({ state: "idle", nodes: [] });
		const hello = await fetchApp(id, "/");
		expect(hello.status).toBe(200);
		expect(await hello.text()).toBe("hello from v1");
		const { nodes } = await appStatus(app);
		expect(nodes).toHaveLength(1);

		const echoed = await fetchApp(id, "/echo?page=2&q=a%20b", {
			method: "POST",
			headers: {
				"Content-Type": "text/plain",
				"X-Trace": "t-1",
				Authorization: "Bearer a-user-session",
			},
			body: "a body",
		});
		// The app's status and headers come back.
		expect(echoed.status).toBe(201);
		expect(echoed.headers.get("x-app-version")).toBe("v1");
		const echo: any = await echoed.json();
		expect(echo).toMatchObject({
			method: "POST",
			url: "/echo?page=2&q=a%20b",
			body: "a body",
			env: "debug",
		});
		expect(echo.headers["x-trace"]).toBe("t-1");
		// The caller's own credential reaches the app. A Rivet token does not.
		expect(echo.headers.authorization).toBe("Bearer a-user-session");
		const token = `Bearer ${stack.token}`;
		const withToken: any = await (
			await fetchApp(id, "/echo", { headers: { Authorization: token } })
		).json();
		expect(withToken.headers.authorization).toBeUndefined();
		expect(JSON.stringify(withToken)).not.toContain(stack.token);

		// HTTP and the actors share the one node.
		const node: any = await (await fetchApp(id, "/node")).json();
		expect(node.node).toBe(nodes[0].id);
		const counter = appClient(`dynamic-app-${id}`).counter.getOrCreate(["a"]);
		expect((await counter.info()).node).toBe(nodes[0].id);

		// A body larger than the old route took.
		const big = await fetchApp(id, "/upload", {
			method: "POST",
			body: "x".repeat(3 * 1024 * 1024),
		});
		expect(await big.json()).toEqual({ bytes: 3 * 1024 * 1024 });
	} finally {
		await cleanUp(() => app.delete());
	}
});

test("an SSE response streams", async () => {
	const { id, app } = await createApp();
	try {
		// The node is up before the clock starts.
		expect((await fetchApp(id, "/")).status).toBe(200);
		const response = await fetchApp(id, "/sse");
		expect(response.status).toBe(200);
		expect(response.headers.get("content-type")).toBe("text/event-stream");
		const reader = response.body?.getReader();
		if (!reader) throw new Error("the response has no body");
		const arrivals: number[] = [];
		let text = "";
		for (;;) {
			const { done, value } = await reader.read();
			if (done) break;
			arrivals.push(Date.now());
			text += new TextDecoder().decode(value);
		}
		expect(text).toBe(
			"data: 0\n\ndata: 1\n\ndata: 2\n\ndata: 3\n\ndata: 4\n\n",
		);
		// The events are 400 ms apart. They arrive apart, not in one piece.
		expect(arrivals.length).toBeGreaterThanOrEqual(3);
		expect(arrivals[arrivals.length - 1] - arrivals[0]).toBeGreaterThan(800);
	} finally {
		await cleanUp(() => app.delete());
	}
});

test("a handler that calls an actor gets an answer", async () => {
	const { id, app } = await createApp();
	try {
		// One request boots the node, and its handler creates an actor there.
		const first = await fetchApp(id, "/count?key=visits");
		expect({ status: first.status, body: await first.json() }).toEqual({
			status: 200,
			body: { count: 1 },
		});
		// It also reaches an actor that exists by its key.
		const second = await fetchApp(id, "/count?key=visits&existing=1");
		expect(await second.json()).toEqual({ count: 2 });
		const missing = await fetchApp(id, "/count?key=nobody&existing=1");
		expect(missing.status).toBe(500);
		expect((await appStatus(app)).nodes).toHaveLength(1);
	} finally {
		await cleanUp(() => app.delete());
	}
});

test("the SDK's fetch reaches the app it names, whatever host the request came with", async () => {
	const [one, two] = await Promise.all([
		createApp({ env: { LOG_LEVEL: "one" } }),
		createApp({ env: { LOG_LEVEL: "two" } }),
	]);
	try {
		// As a server passes a visitor's request on: with its `Host`, which a
		// visitor can set to the other app's.
		const visitor = new Request(`${appUrl(one.id)}/echo`, {
			headers: { host: new URL(appUrl(two.id)).host },
		});
		const echo: any = await (await apps.fetch(one.id, visitor)).json();
		expect(echo.env).toBe("one");
	} finally {
		await cleanUp(
			() => one.app.delete(),
			() => two.app.delete(),
		);
	}
});

test("activate changes what serves without a failed request", async () => {
	const { id, app, release } = await createApp();
	try {
		expect(await (await fetchApp(id, "/")).text()).toBe("hello from v1");
		const second = await seed("v2");
		let asking = true;
		const failed: string[] = [];
		const served = new Set<string>();
		const asks = (async () => {
			while (asking) {
				const response = await fetchApp(id, "/");
				const text = await response.text();
				if (response.status !== 200) failed.push(`${response.status} ${text}`);
				else served.add(text);
			}
		})();
		try {
			await app.deploy({ from: { app: SEED_APP, release: second } });
			await waitFor("the new release to serve", 60_000, () =>
				served.has("hello from v2"),
			);
			// Rolling back serves the first release again.
			served.clear();
			await app.activate({ id: release });
			await waitFor(
				"the first release to serve",
				60_000,
				async () =>
					(await (await fetchApp(id, "/")).text()) === "hello from v1",
			);
		} finally {
			asking = false;
			await asks;
		}
		expect(failed).toEqual([]);
	} finally {
		await cleanUp(() => app.delete());
	}
});

test("an app without a fetch handler, with no release or with no name answers 404", async () => {
	const release = await seedFiles(vanillaApp());
	const actorsOnly = await createApp();
	const empty = services["dynamicApps.app"].getOrCreate([unique("e2e")]);
	try {
		await empty.create({});
		await actorsOnly.app.deploy({ from: { app: SEED_APP, release } });
		const none = await fetchApp(actorsOnly.id, "/");
		expect({ status: none.status, body: await none.text() }).toMatchObject({
			status: 404,
			body: expect.stringContaining("no_handler"),
		});
		// An app nobody deployed to has nothing to boot, and says so at once.
		const started = Date.now();
		const id = plain(await empty.get()).id;
		expect((await fetchApp(id, "/")).status).toBe(503);
		expect(Date.now() - started).toBeLessThan(10_000);
		expect((await fetchApp("no-such-app", "/")).status).toBe(404);
	} finally {
		await cleanUp(
			() => actorsOnly.app.delete(),
			() => empty.delete(),
		);
	}
});

test("a node stays for its requests, and leaves a minute after the last", async () => {
	const { id, app, namespace } = await createApp();
	try {
		const process = async (path = "/node"): Promise<string> =>
			((await (await fetchApp(id, path)).json()) as any).process;
		const first = await process();
		// No actor ever runs here. Requests hold the node on their own, each
		// well inside the idle minute, for longer than it.
		const started = Date.now();
		while (Date.now() - started < 80_000) {
			await new Promise((resolve) => setTimeout(resolve, 20_000));
			expect(await process()).toBe(first);
		}
		// One request that takes 50 s and then work that goes on for 75 s
		// after its answer, with nothing else asked of the node meanwhile.
		expect(await process("/slow?ms=50000")).toBe(first);
		expect((await fetchApp(id, "/later?ms=75000")).status).toBe(202);
		const logs = services["dynamicApps.logs"].getOrCreate([id]);
		await waitFor(
			"the work after the response to finish",
			100_000,
			async () => {
				const { rows } = plain(await logs.read({ afterSeq: 0 }));
				return rows.some(
					(row: any) => row.message === `finished later on ${first}`,
				);
			},
			1000,
		);
		// Then nothing holds it, and it leaves by itself.
		await waitFor(
			"the node to leave",
			150_000,
			async () =>
				(await appStatus(app)).nodes.length === 0 &&
				(await poolNodes(namespace)).length === 0,
			2000,
		);
		// The next request boots another.
		expect(await process()).not.toBe(first);
	} finally {
		await cleanUp(() => app.delete());
	}
}, 600_000);

test("requests that arrive as a node leaves are all answered", async () => {
	// The same race every minute of an app's life: asks land in the second
	// around the idle exit, spread out, over several exits.
	const fixtures = await Promise.all(
		Array.from({ length: 6 }, () => createApp()),
	);
	try {
		const bad = (
			await Promise.all(
				fixtures.map(async ({ id }, index) => {
					expect((await fetchApp(id, "/")).status).toBe(200);
					// 59.4 s to 60.9 s after the request that armed the timer.
					await new Promise((resolve) =>
						setTimeout(resolve, 59_400 + index * 300),
					);
					const burst = await Promise.all(
						Array.from({ length: 5 }, async (_, nth) => {
							await new Promise((resolve) => setTimeout(resolve, nth * 60));
							const response = await fetchApp(id, "/");
							return `${response.status} ${await response.text()}`;
						}),
					);
					return burst.filter((answer) => answer !== "200 hello from v1");
				}),
			)
		).flat();
		expect(bad).toEqual([]);
	} finally {
		await cleanUp(
			...fixtures.map(
				({ app }) =>
					() =>
						app.delete(),
			),
		);
	}
});

test("the app's pool holds the hostname, and a deleted app serves nothing", async () => {
	const { id, app, namespace } = await createApp();
	const { body } = await engine(`/pools/default?namespace=${namespace}`);
	expect(body.pool.hostnames).toEqual([new URL(appUrl(id)).hostname]);
	expect((await fetchApp(id, "/")).status).toBe(200);
	await app.delete();
	// The Engine keeps the hostname on the removed namespace's pool until an
	// app takes it again, so this is a 503 and not a 404.
	expect([404, 503]).toContain((await fetchApp(id, "/")).status);
	expect(await poolNodes(namespace)).toEqual([]);
});
