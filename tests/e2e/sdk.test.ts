import { createDynamicApps, type LogRow } from "@rivet-dev/dynamic-apps";
import { createClient } from "rivetkit/client";
import { expect, test } from "vitest";
import {
	cleanUp,
	type Loose,
	stack,
	testApp,
	unique,
	waitFor,
} from "./helpers.ts";

test("create, deploy, fetch, call an actor, read logs, delete", async () => {
	const apps = createDynamicApps({
		endpoint: stack.endpoint,
		token: stack.token,
	});
	const id = unique("sdk");
	let deleted = false;
	try {
		const created = await apps.create(id, { env: { LOG_LEVEL: "warn" } });
		expect(created).toMatchObject({
			id,
			activeRelease: null,
			generation: 0,
			config: { env: { LOG_LEVEL: "warn" }, vm: { memoryMb: 128 } },
		});
		expect(await apps.list()).toContain(id);
		expect((await apps.status(id)).state).toBe("empty");

		// The source is built in Rivet. `deploy` returns when it serves.
		const release = await apps.deploy(id, { source: testApp("sdk") });
		expect(release.status).toBe("active");
		expect(release.sizeBytes).toBeGreaterThan(0);
		expect((await apps.get(id)).activeRelease).toBe(release.id);
		expect(await apps.releases(id)).toEqual([release]);
		const updated = await apps.update(id, { vm: { memoryMb: 192 } });
		expect(updated.config.vm.memoryMb).toBe(192);
		expect(updated.config.env).toEqual({ LOG_LEVEL: "warn" });

		const response = await apps.fetch(
			id,
			new Request("https://example.com/echo?page=2", {
				method: "POST",
				headers: { "X-Trace": "t-1", Authorization: "Bearer a-user-session" },
				body: "a body",
			}),
		);
		expect(response.status).toBe(201);
		const echo: any = await response.json();
		expect(echo).toMatchObject({
			method: "POST",
			url: "/echo?page=2",
			body: "a body",
			env: "warn",
		});
		expect(echo.headers["x-trace"]).toBe("t-1");
		// The caller's own credential reaches the app, and the SDK's token does not.
		expect(echo.headers.authorization).toBe("Bearer a-user-session");
		expect(JSON.stringify(echo)).not.toContain(stack.token);
		expect(
			await (await apps.fetch(id, new Request("https://x.test/"))).text(),
		).toBe("hello from sdk");

		// The app's own actors, called with the management token.
		const client: Loose = apps.client(id);
		expect(await client.counter.getOrCreate(["room"]).increment(2)).toBe(2);
		const status = await apps.status(id);
		expect(status.state === "running" || status.state === "starting").toBe(
			true,
		);
		expect(status.activeRelease).toBe(release.id);
		expect(status.nodes).toHaveLength(1);

		// A browser gets a token for one actor.
		const token = await apps.actorToken(id, {
			actor: { name: "counter", key: ["room"] },
		});
		expect(token.namespace).toBe(`dynamic-app-${id}`);
		const browser: Loose = createClient({
			endpoint: stack.endpoint,
			token: token.token,
			namespace: token.namespace,
		});
		expect(await browser.counter.getForId(token.actorId).increment(1)).toBe(3);

		// The build's output and the app's own lines, in order. The actor goes
		// idle and its sleep hook prints a line, which a follow waits for.
		const rows: LogRow[] = [];
		for await (const row of apps.logs(id)) rows.push(row);
		expect(rows.length).toBeGreaterThan(0);
		expect(rows.map((row) => row.seq)).toEqual(
			[...rows.map((row) => row.seq)].sort((a, b) => a - b),
		);
		expect(rows.some((row) => row.source === "build")).toBe(true);
		const stop = new AbortController();
		const timer = setTimeout(() => stop.abort(), 90_000);
		let hook: LogRow | undefined;
		for await (const row of apps.logs(id, {
			follow: true,
			signal: stop.signal,
		})) {
			if (row.message.startsWith("sleep hook ran for ")) {
				hook = row;
				break;
			}
		}
		clearTimeout(timer);
		expect(hook).toMatchObject({
			source: "node",
			release: release.id,
			node: status.nodes[0].id,
			message: 'sleep hook ran for ["room"]',
		});

		// Another app takes the built release without a build.
		const copy = unique("sdk");
		try {
			await apps.create(copy);
			const promoted = await apps.deploy(copy, {
				from: { app: id, release: release.id },
			});
			expect(promoted).toMatchObject({ id: release.id, status: "active" });
			await apps.activate(copy, release.id);
			expect((await apps.get(copy)).generation).toBeGreaterThan(0);
		} finally {
			await cleanUp(() => apps.delete(copy));
		}

		await apps.delete(id);
		deleted = true;
		// The app leaves the list once its actor is gone, a moment later.
		await waitFor("the app to leave the list", 30_000, async () => {
			return !(await apps.list()).includes(id);
		});
		await expect(apps.get(id)).rejects.toMatchObject({ code: "app_not_found" });
		await expect(
			apps.deploy(id, { source: { "package.json": "{" } }),
		).rejects.toMatchObject({ code: "app_not_found" });
	} finally {
		if (!deleted) await cleanUp(() => apps.delete(id));
	}
});
