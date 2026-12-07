import { expect, test } from "vitest";
import {
	appStatus,
	cleanUp,
	createApp,
	fetchApp,
	SEED_APP,
	seed,
	stack,
	waitFor,
} from "./helpers.ts";

test("fetch returns the app's response with no node running", async () => {
	const { id, app } = await createApp({ env: { LOG_LEVEL: "debug" } });
	try {
		const hello = await fetchApp(id, "/");
		expect(hello.status).toBe(200);
		expect(await hello.text()).toBe("hello from v1");

		const echoed = await fetchApp(id, "/echo?page=2&q=a%20b", {
			method: "POST",
			headers: { "Content-Type": "text/plain", "X-Trace": "t-1" },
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
		expect(echo.headers["content-type"]).toBe("text/plain");
		// The token that reached Rivet does not reach the app's code.
		expect(echo.headers.authorization).toBeUndefined();

		// HTTP runs on a VM of the Services process, not on a node.
		expect(await appStatus(app)).toMatchObject({ state: "idle", nodes: [] });

		const route = `${stack.servicesUrl}/dynamic-apps/v1/apps/${id}/fetch/`;
		expect((await fetch(route)).status).toBe(401);
		expect(
			(await fetch(route, { headers: { Authorization: "Bearer wrong" } }))
				.status,
		).toBe(401);
		const big = await fetchApp(id, "/echo", {
			method: "POST",
			body: "x".repeat(512 * 1024 + 1),
		});
		expect(big.status).toBe(413);
	} finally {
		await cleanUp(() => app.delete());
	}
});

test("an SSE response streams", async () => {
	const { id, app } = await createApp();
	try {
		// The VM is up before the clock starts.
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
		// The handler's call boots the app's first node.
		const first = await fetchApp(id, "/count?key=visits");
		expect({ status: first.status, body: await first.text() }).toEqual({
			status: 200,
			body: '{"count":1}',
		});
		// It also reaches an actor that exists by its key.
		const second = await fetchApp(id, "/count?key=visits&existing=1");
		expect(await second.text()).toBe('{"count":2}');
		const missing = await fetchApp(id, "/count?key=nobody&existing=1");
		expect(missing.status).toBe(500);
		const status = await appStatus(app);
		expect(status.nodes).toHaveLength(1);
		expect(status.actors).toBe(1);
	} finally {
		await cleanUp(() => app.delete());
	}
});

test("activate changes what fetch serves within ten seconds", async () => {
	const { id, app, release } = await createApp();
	try {
		expect(await (await fetchApp(id, "/")).text()).toBe("hello from v1");
		const second = await seed("v2");
		const deployed = await app.deploy({
			from: { app: SEED_APP, release: second },
		});
		expect(deployed.status).toBe("active");
		const started = Date.now();
		await waitFor(
			"fetch to serve the new release",
			30_000,
			async () => (await (await fetchApp(id, "/")).text()) === "hello from v2",
			250,
		);
		expect(Date.now() - started).toBeLessThan(10_000);

		// Rolling back serves the first release again.
		await app.activate({ id: release });
		await waitFor(
			"fetch to serve the first release",
			30_000,
			async () => (await (await fetchApp(id, "/")).text()) === "hello from v1",
			250,
		);
	} finally {
		await cleanUp(() => app.delete());
	}
});

test("two apps never share a vm", async () => {
	const [one, two] = await Promise.all([createApp(), createApp()]);
	try {
		const vm = async (id: string): Promise<string> => {
			const body: any = await (await fetchApp(id, "/vm")).json();
			return body.vm;
		};
		const first = await vm(one.id);
		// The same release and the same config, and still another VM.
		expect(one.release).toBe(two.release);
		expect(await vm(two.id)).not.toBe(first);
		// An app's requests share its VM.
		expect(await vm(one.id)).toBe(first);
		// A missing app and an app with no release serve nothing.
		expect((await fetchApp("no-such-app", "/")).status).toBe(404);
	} finally {
		await cleanUp(
			() => one.app.delete(),
			() => two.app.delete(),
		);
	}
});
