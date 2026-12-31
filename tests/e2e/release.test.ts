import { createHash, randomBytes } from "node:crypto";
import { expect, test } from "vitest";
import {
	appClient,
	buildRelease,
	cleanUp,
	engine,
	releaseUrl,
	services,
	stack,
	unique,
	vanillaApp,
	vmWithRelease,
	waitFor,
} from "./helpers.ts";
import { NATIVE_PACKAGE } from "./tarballs.ts";

const sha256 = (bytes: string | Uint8Array) =>
	createHash("sha256").update(bytes).digest("hex");

test("a vanilla rivetkit app builds into an aospkg with no .node file and boots", {
	timeout: 600_000,
}, async () => {
	const appId = unique("release");
	const { id, release } = await buildRelease(appId, vanillaApp());
	expect(release).toMatchObject({ status: "built", entry: "dist/main.mjs" });
	expect(release.digest).toMatch(/^sha256:[0-9a-f]{64}$/);

	// The package is in the release store, which gives it out only for a
	// signed URL. It is what its digest says, and is under the artifact limit.
	const signed = releaseUrl(release.digest);
	expect((await fetch(signed.split("?")[0])).status).toBe(403);
	const artifact = await fetch(signed);
	expect(artifact.status).toBe(200);
	const bytes = Buffer.from(await artifact.arrayBuffer());
	expect(`sha256:${sha256(bytes)}`).toBe(release.digest);
	expect(bytes.length).toBe(Number(release.sizeBytes));
	expect(bytes.length).toBeLessThan(64 * 1024 * 1024);

	// The build's output is in the app's logs.
	const logs = services["dynamicApps.logs"].getOrCreate([appId]);
	const { rows } = await logs.read({ afterSeq: 0 });
	expect(rows.every((row: any) => row.source === "build")).toBe(true);
	expect(rows.every((row: any) => row.release === id)).toBe(true);
	const lines = rows.map((row: any) => row.message);
	expect(lines).toContain("$ npm install");
	expect(lines.some((line: string) => line.startsWith("built sha256:"))).toBe(
		true,
	);

	// The build VM is gone.
	const buildVm = services.agentOS.get(["dynamic-apps-build", appId, id]);
	await expect(buildVm.v1.vm.lease({ ttlMs: 0 })).rejects.toThrow();

	// A VM that mounts the package finds no native addon in it and runs the
	// app as a node of a pool.
	const namespace = unique("e2e-release");
	expect(
		(
			await engine("/namespaces", {
				method: "POST",
				body: { name: namespace },
			})
		).status,
	).toBe(200);
	expect(
		(
			await engine(`/pools/default?namespace=${namespace}`, {
				method: "PUT",
				body: {},
			})
		).status,
	).toBe(200);
	const { vm, root } = vmWithRelease(id, release.digest, {
		permissions: { network: "allow" },
		loopbackExemptPorts: [stack.port],
		limits: { jsRuntime: { v8HeapLimitMb: 128, cpuTimeLimitMs: 0 } },
		logSink: {
			actor: { name: "dynamicApps.logs", key: [appId] },
			action: "append",
			labels: { source: "node", node: "n1", release: id },
		},
	});
	try {
		const found = await vm.v1.process.run({
			command: "sh",
			args: [
				"-c",
				`find ${root}/ -name '*.node' | wc -l; ls ${root}/node_modules/.bin 2>/dev/null | wc -l; ls ${root}`,
			],
		});
		expect(found.stdout.split("\n").slice(0, 2)).toEqual(["0", "0"]);
		expect(found.stdout).toContain("dist");
		expect(found.stdout).not.toContain("agentos-package.json");

		const modules = await vm.v1.process.run({
			command: "sh",
			args: [
				"-c",
				`cd ${root}/node_modules && ls && ls @rivetkit && find @rivetkit/rivetkit-wasm -name '*.wasm'`,
			],
		});
		const [scope, runtime, wasm] = modules.stdout.trim().split("\n");
		expect(scope).toBe("@rivetkit");
		expect(runtime).toBe("rivetkit-wasm");
		expect(wasm).toMatch(/\.wasm$/);

		const node = await vm.v1.process.spawn({
			command: "node",
			args: [`${root}/dist/main.mjs`],
			options: {
				env: {
					RIVET_ENDPOINT: stack.endpoint,
					RIVET_NAMESPACE: namespace,
					RIVET_TOKEN: stack.token,
					RIVET_POOL: "default",
					RIVET_NODE_VERSION: "1",
					RIVETKIT_RUNTIME: "wasm",
				},
			},
		});
		await waitFor("the app's node to connect", 90_000, async () => {
			const { body } = await engine(
				`/pools/default/nodes?namespace=${namespace}`,
			);
			return body.nodes?.length > 0;
		}).catch(async (error) => {
			// What the app printed says why it is not a node.
			const printed = await logs.read({ afterSeq: 0 });
			const lines = printed.rows
				.filter((row: any) => row.source === "node")
				.map((row: any) => row.message);
			const state = await vm.v1.process
				.get({ process: node })
				.catch((error: Error) => error.message);
			throw new Error(
				`${error.message}\nprocess: ${JSON.stringify(state, (_, value) => (typeof value === "bigint" ? Number(value) : value))}\n${lines.join("\n")}`,
			);
		});
		const counter = appClient(namespace).counter.getOrCreate(["a"]);
		expect(await counter.increment()).toBe(1);
		expect(await counter.increment(4)).toBe(5);
	} finally {
		await cleanUp(
			() => vm.v1.vm.lease({ ttlMs: 0 }),
			() => logs.destroy(),
		);
	}
});

test("an app with its own native addon fails with native_addon_unsupported", async () => {
	const appId = unique("release-native");
	const { release } = await buildRelease(appId, {
		"package.json": JSON.stringify({
			name: "e2e-native-app",
			private: true,
			type: "module",
			dependencies: { [NATIVE_PACKAGE]: "1.0.0" },
		}),
		"index.mjs": `import addon from "${NATIVE_PACKAGE}";\nconsole.log(addon);\n`,
	});
	expect(release.status).toBe("failed");
	expect(release.code).toBe("native_addon_unsupported");
	expect(release.message).toContain(
		`node_modules/${NATIVE_PACKAGE}/build/Release/addon.node`,
	);
	await cleanUp(() =>
		services["dynamicApps.logs"].getOrCreate([appId]).destroy(),
	);
});

test("a 4 MiB source uploads through the gateway", async () => {
	const appId = unique("release-large");
	// Text and bytes that add up to the limit, to the byte.
	const files: Record<string, string | Uint8Array> = {
		"package.json": JSON.stringify({ name: "e2e-large-app", private: true }),
		"index.mjs": "console.log('large');\n",
		"assets/random.bin": randomBytes(700 * 1024),
	};
	const used = Object.values(files).reduce((sum, file) => sum + file.length, 0);
	files["assets/text.txt"] = "0123456789abcdef".repeat(
		(4 * 1024 * 1024 - used) / 16,
	);
	files["assets/pad.txt"] = "x".repeat(
		4 * 1024 * 1024 - used - files["assets/text.txt"].length,
	);

	const { id, release } = await buildRelease(appId, files);
	expect(release).toMatchObject({ status: "built" });

	// Every file arrived whole, the ones sent in parts included.
	const { vm, root } = vmWithRelease(id, release.digest);
	try {
		const sums = await vm.v1.process.run({
			command: "sh",
			args: ["-c", `cd ${root}/assets && sha256sum random.bin text.txt`],
		});
		expect(sums.stdout.split("\n").filter(Boolean)).toEqual([
			`${sha256(files["assets/random.bin"])}  random.bin`,
			`${sha256(files["assets/text.txt"])}  text.txt`,
		]);
	} finally {
		await cleanUp(
			() => vm.v1.vm.lease({ ttlMs: 0 }),
			() => services["dynamicApps.logs"].getOrCreate([appId]).destroy(),
		);
	}

	// One byte more is refused before anything is built.
	const over = { ...files, "assets/pad.txt": `${files["assets/pad.txt"]}x` };
	await expect(
		services["dynamicApps.release"]
			.getOrCreate([appId, "0000000000000000"])
			.build({ files: over }),
	).rejects.toMatchObject({ code: "source_too_large" });
});
