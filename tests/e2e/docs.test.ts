// Runs every code sample of the public docs against the stack. A page's `ts`
// samples run top to bottom as one script, the way a reader follows them.
import {
	mkdirSync,
	readdirSync,
	readFileSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { dirname, join } from "node:path";
import { afterAll, beforeAll, expect, test, vi } from "vitest";
import { run as runCommand } from "../../packages/dynamic-apps/src/deploy.ts";
import {
	appUrl,
	cleanUp,
	fetchApp,
	type Loose,
	plain,
	SEED_APP,
	type Source,
	seedFiles,
	services,
	stack,
	unique,
	waitFor,
} from "./helpers.ts";

const DOCS = join(import.meta.dirname, "../../docs");
const PAGES = join(DOCS, "content/docs");
/** Where a page's script and the app it shows are written for a run. */
const RUN = join(import.meta.dirname, ".docs");

interface Page {
	/** The page's `ts` samples, in order. */
	script: string;
	/** The files of the app the page shows, by path inside the app. */
	files: Source;
	/** Every sample's fence line. */
	fences: string[];
}

function readPage(name: string): Page {
	const text = readFileSync(join(PAGES, `${name}.mdx`), "utf8");
	const page: Page = { script: "", files: {}, fences: [] };
	for (const [, fence, body] of text.matchAll(
		/^```([^\n]*)\n([\s\S]*?)^```$/gm,
	)) {
		page.fences.push(fence);
		const [language, path] = fence.split(" ");
		if (path?.startsWith("my-app/")) {
			page.files[path.slice("my-app/".length)] = body;
		} else if (fence === "ts") {
			page.script += `${body}\n`;
		} else if (language !== "sh" && language !== "yaml") {
			throw new Error(`${name}: the sample marked "${fence}" is not run`);
		}
	}
	return page;
}

const apps: string[] = [];
/** The app the Quickstart deployed, which the other pages continue from. */
let quickstart: { app: string; release: string } | undefined;

/**
 * Runs a page's samples with each name the page uses replaced by `names`, and
 * returns what they logged.
 */
async function run(
	name: string,
	names: Record<string, string>,
): Promise<string[]> {
	let { script } = readPage(name);
	for (const [written, used] of Object.entries(names)) {
		script = script.replaceAll(`"${written}`, `"${used}`);
	}
	const file = join(RUN, `${name}-${unique("run")}.ts`);
	writeFileSync(file, script);
	const logged: string[] = [];
	const log = vi.spyOn(console, "log").mockImplementation((...args) => {
		logged.push(args.map(String).join(" "));
	});
	try {
		await import(file);
	} finally {
		log.mockRestore();
	}
	return logged;
}

function newApp(): { id: string; app: Loose } {
	const id = unique("docs");
	apps.push(id);
	return { id, app: services["dynamicApps.app"].getOrCreate([id]) };
}

/** An app that serves the Quickstart's app, as every later page assumes. */
async function quickstartApp(): Promise<{ id: string; app: Loose }> {
	const created = newApp();
	await created.app.create({});
	const from = quickstart ?? {
		app: SEED_APP,
		release: await seedFiles(readPage("quickstart").files),
	};
	const release = await created.app.deploy({ from });
	expect(release.status).toBe("active");
	return created;
}

beforeAll(() => {
	mkdirSync(RUN, { recursive: true });
	// What the samples read their connection from.
	process.env.RIVET_ENDPOINT = stack.endpoint;
	process.env.RIVET_TOKEN = stack.token;
});

afterAll(async () => {
	await cleanUp(
		...apps.map((id) => () => services["dynamicApps.app"].get([id]).delete()),
	);
	rmSync(RUN, { recursive: true, force: true });
});

test("every page is in the sidebar and has a test here", () => {
	const pages = readdirSync(PAGES)
		.map((file) => file.replace(/\.mdx$/, ""))
		.sort();
	expect(pages).toEqual([
		"actors",
		"deploy",
		"github-actions",
		"http",
		"limitations",
		"logs",
		"quickstart",
		"scaling",
	]);
	const sidebar = JSON.parse(readFileSync(join(DOCS, "sidebar.json"), "utf8"));
	const linked = sidebar.docs
		.flatMap((group: any) => group.pages)
		.map((page: any) => page.href.replace("/dynamic-apps/docs/", ""))
		.sort();
	expect(linked).toEqual(pages);
	// A link between pages names a page that exists.
	for (const page of pages) {
		const text = readFileSync(join(PAGES, `${page}.mdx`), "utf8");
		for (const [, target] of text.matchAll(
			/\]\(\/dynamic-apps\/docs\/([a-z-]+)/g,
		)) {
			expect(pages, `${page} links to ${target}`).toContain(target);
		}
	}
});

test("quickstart", async () => {
	const { id, app } = newApp();
	const page = readPage("quickstart");
	// The one sample that is not run names the packages the others import.
	expect(page.fences.filter((fence) => fence === "sh")).toHaveLength(1);
	expect(Object.keys(page.files).sort()).toEqual([
		"package.json",
		"src/index.ts",
	]);
	// The app's files are on disk where the deploy sample reads them.
	const dir = join(RUN, id);
	for (const [path, content] of Object.entries(page.files)) {
		mkdirSync(dirname(join(dir, path)), { recursive: true });
		writeFileSync(join(dir, path), content);
	}

	const logged = await run("quickstart", {
		"my-app/": `${dir}/`,
		'my-app"': `${id}"`,
	});

	expect(logged.slice(0, 3)).toEqual(["active", "hello from my-app", "1"]);
	// The rest is the app's log: its build, and the request it served.
	const rows = logged.slice(3);
	expect(rows.some((row) => row.startsWith("build "))).toBe(true);
	const active = plain(await app.get()).activeRelease;
	expect(active).toMatch(/^[0-9a-f]{16}$/);
	quickstart = { app: id, release: active };
});

test("deploying and releases", async () => {
	const { id, app } = await quickstartApp();
	const production = newApp();
	const first = plain(await app.get()).activeRelease;

	const logged = await run("deploy", {
		'my-app"': `${id}"`,
		'my-app-production"': `${production.id}"`,
	});

	expect(logged[0]).toBe("active");
	expect(logged[1]).toBe("entry_not_found");
	// The two releases, newest first, each with its size.
	const listed = logged.slice(2, 4).map((line) => line.split(" "));
	expect(listed.map(([, status]) => status)).toEqual(["active", "built"]);
	expect(listed[1][0]).toBe(first);
	expect(Number(listed[0][2])).toBeGreaterThan(0);
	expect(logged.slice(4)).toEqual(["true"]);

	// The rollback serves the first release again.
	expect(plain(await app.get()).activeRelease).toBe(first);
	await waitFor("the first release to serve", 30_000, async () => {
		return (await (await fetchApp(id, "/")).text()) === "hello from my-app";
	});
	expect(plain(await production.app.get())).toMatchObject({
		activeRelease: first,
		config: { env: { LOG_LEVEL: "info" } },
	});
	expect(await (await fetchApp(production.id, "/")).text()).toBe(
		"hello from my-app",
	);
});

test("http", async () => {
	const { id } = await quickstartApp();
	const logged = await run("http", { 'my-app"': `${id}"` });
	expect(logged).toEqual([appUrl(id), "200 visit 1", "app_not_found"]);
});

test("github actions", async () => {
	const { id } = await quickstartApp();
	const logged = await run("github-actions", {
		'my-app"': `${id}"`,
		'my-app-preview"': `${id}-preview"`,
	});
	expect(logged).toEqual(["true", "hello from my-app"]);

	// The workflows call the command with options it has. What the calls do
	// is tested in deploy.test.ts.
	const text = readFileSync(join(PAGES, "github-actions.mdx"), "utf8");
	const calls = [
		...text.matchAll(/run: npx --yes @rivet-dev\/dynamic-apps (.*)$/gm),
	].map(([, args]) => args.replace(/\$\{\{.*?\}\}/g, "7").split(" "));
	expect(calls).toHaveLength(3);
	for (const args of calls) {
		const lines: string[] = [];
		const output = {
			log: (line: string) => void lines.push(line),
			error: (line: string) => void lines.push(line),
		};
		// Without a token it stops once it has understood its options.
		expect(await runCommand(args, {}, output)).toBe(2);
		expect(lines[0]).toMatch(/^RIVET_ENDPOINT and RIVET_TOKEN are required/);
	}
});

test("actors and tokens", async () => {
	const { id } = await quickstartApp();
	const logged = await run("actors", { 'my-app"': `${id}"` });
	expect(logged).toEqual(["5", "count is 6"]);
});

test("scaling", async () => {
	const { id, app } = await quickstartApp();
	const logged = await run("scaling", { 'my-app"': `${id}"` });
	expect(logged[0]).toBe("256");
	// An app nobody calls has no node. One that the page's earlier calls
	// started may still be up.
	expect(logged[1]).toMatch(/^(idle 0|starting 1|running 1)$/);
	expect(plain(await app.get()).config).toEqual({
		env: {},
		vm: { memoryMb: 256, network: "deny" },
	});
});

test("logs", async () => {
	const { id } = await quickstartApp();
	const logs = services["dynamicApps.logs"].getOrCreate([id]);
	// The app prints each request it serves.
	expect((await fetchApp(id, "/first")).status).toBe(200);
	await waitFor("the request's line", 60_000, async () => {
		const { rows } = await logs.read({ afterSeq: 0 });
		return rows.some((row: any) => row.message === "GET /first");
	});
	// A line printed while the page follows the logs.
	const later = setTimeout(() => void fetchApp(id, "/later"), 3000);

	const logged = await run("logs", { 'my-app"': `${id}"` });

	clearTimeout(later);
	expect(logged.some((line) => line.endsWith(" node GET /first"))).toBe(true);
	expect(logged[logged.length - 1]).toBe("GET /later");
});

test("limitations", () => {
	const page = readPage("limitations");
	expect(page.fences).toEqual([]);
	const text = readFileSync(join(PAGES, "limitations.mdx"), "utf8");
	const accepted = text.slice(
		text.indexOf("## Accepted limitations"),
		text.indexOf("## Other limits"),
	);
	expect(accepted.match(/^\d+\. \*\*/gm)).toHaveLength(10);
});
