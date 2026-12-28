import { execFileSync } from "node:child_process";
import {
	mkdirSync,
	mkdtempSync,
	readFileSync,
	rmSync,
	symlinkSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, expect, test } from "vitest";
import { run, trackedFiles } from "../src/deploy.ts";
import { type DynamicApps, DynamicAppsError } from "../src/index.ts";

let dir: string;

beforeEach(() => {
	dir = mkdtempSync(join(tmpdir(), "dynamic-apps-deploy-"));
	const write = (path: string, content: string | Uint8Array) => {
		mkdirSync(join(dir, path, ".."), { recursive: true });
		writeFileSync(join(dir, path), content);
	};
	write("app/package.json", "{}");
	write("app/src/index.ts", "export {}; // é");
	write("app/logo.png", new Uint8Array([0x89, 0x50, 0xff]));
	write("app/gone.ts", "");
	write("app/node_modules/x/index.js", "");
	write("README.md", "");
	symlinkSync("package.json", join(dir, "app/link.json"));
	const git = (...args: string[]) => execFileSync("git", args, { cwd: dir });
	git("init", "-q");
	git("add", "-A", "-f");
	rmSync(join(dir, "app/gone.ts"));
	// Never added, as a local secret should not be.
	write("app/.env", "SECRET=1");
});

afterEach(() => rmSync(dir, { recursive: true, force: true }));

const ENV = { RIVET_ENDPOINT: "http://engine.test", RIVET_TOKEN: "t" };

/** Runs the command against stubbed apps and returns all it did. */
async function command(
	args: string[],
	options: { env?: Record<string, string>; apps?: Partial<DynamicApps> } = {},
) {
	const calls: unknown[][] = [];
	const lines: string[] = [];
	const apps = {
		create: async (...args: unknown[]) => void calls.push(["create", ...args]),
		deploy: async (...args: unknown[]) => {
			calls.push(["deploy", ...args]);
			return { id: "r1" };
		},
		get: async () => ({ url: "https://shop.apps.test" }),
		delete: async (...args: unknown[]) => void calls.push(["delete", ...args]),
		...options.apps,
	} as unknown as DynamicApps;
	const code = await run(
		args,
		options.env ?? ENV,
		{ log: (line) => lines.push(line), error: (line) => lines.push(line) },
		() => apps,
	);
	return { code, calls, output: lines.join("\n") };
}

test("only the files git tracks in the folder are sent", () => {
	expect(trackedFiles(join(dir, "app"))).toEqual({
		"package.json": "{}",
		"src/index.ts": "export {}; // é",
		"logo.png": new Uint8Array([0x89, 0x50, 0xff]),
	});
});

test("deploy creates the app, deploys and tells later steps the URL", async () => {
	const file = join(dir, "output");
	const { code, calls, output } = await command(
		["deploy", "--app", "shop", "--dir", join(dir, "app")],
		{ env: { ...ENV, GITHUB_OUTPUT: file } },
	);
	expect(code).toBe(0);
	expect(calls.map(([name, id]) => [name, id])).toEqual([
		["create", "shop"],
		["deploy", "shop"],
	]);
	expect(output).toContain("https://shop.apps.test");
	expect(readFileSync(file, "utf8")).toBe(
		"url=https://shop.apps.test\nrelease=r1\n",
	);
});

test("an app that exists is deployed to, and any other refusal ends the command", async () => {
	const args = ["deploy", "--app", "shop", "--dir", join(dir, "app")];
	const refuse = (code: string) => ({
		create: async () => {
			throw new DynamicAppsError(code, "refused");
		},
	});
	const exists = await command(args, { apps: refuse("app_exists") });
	expect(exists.code).toBe(0);
	expect(exists.calls).toHaveLength(1);

	const refused = await command(args, { apps: refuse("fork_not_allowed") });
	expect(refused.code).toBe(1);
	expect(refused.output).toBe("fork_not_allowed: refused");
	expect(refused.calls).toEqual([]);
});

test("a preview is forked from an app or from a namespace and its pool", async () => {
	const deploy = ["deploy", "--app", "pr-1", "--dir", join(dir, "app")];
	const app = await command([...deploy, "--experimental-fork-app", "shop"]);
	expect(app.calls[0][2]).toEqual({ experimentalForkFrom: { app: "shop" } });
	const namespace = await command([
		...deploy,
		"--experimental-fork-namespace",
		"production",
		"--experimental-fork-pool",
		"workers",
	]);
	expect(namespace.calls[0][2]).toEqual({
		experimentalForkFrom: { namespace: "production", pool: "workers" },
	});
});

test("delete succeeds when the app is already gone", async () => {
	const gone = {
		delete: async () => {
			throw new DynamicAppsError("app_not_found", "no such app");
		},
	};
	expect((await command(["delete", "--app", "pr-1"])).calls).toEqual([
		["delete", "pr-1"],
	]);
	expect(
		(await command(["delete", "--app", "pr-1"], { apps: gone })).code,
	).toBe(0);
});

test("a wrong call explains itself and does nothing", async () => {
	const deploy = ["deploy", "--app", "shop"];
	for (const args of [
		[],
		["publish", "--app", "shop"],
		["deploy"],
		[...deploy, "extra"],
		[...deploy, "--nope"],
		[...deploy, "--experimental-fork-pool", "workers"],
		[
			...deploy,
			"--experimental-fork-app",
			"a",
			"--experimental-fork-namespace",
			"b",
		],
	]) {
		const { code, calls, output } = await command(args);
		expect(code, args.join(" ")).toBe(2);
		expect(calls).toEqual([]);
		expect(output).toContain("Usage:");
	}
	const { code, output } = await command(deploy, { env: {} });
	expect(code).toBe(2);
	expect(output).toContain("RIVET_TOKEN");
});
