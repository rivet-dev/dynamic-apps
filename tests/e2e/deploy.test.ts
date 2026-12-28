// The `dynamic-apps` command as a CI job runs it: the built program, in a git
// checkout, with its settings in the environment.
import { execFileSync, spawnSync } from "node:child_process";
import {
	mkdirSync,
	mkdtempSync,
	readFileSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { beforeAll, expect, test } from "vitest";
import {
	appUrl,
	fetchApp,
	stack,
	stateSaved,
	testApp,
	unique,
} from "./helpers.ts";

const PACKAGE = join(import.meta.dirname, "../../packages/dynamic-apps");

beforeAll(() => {
	execFileSync("pnpm", ["build"], { cwd: PACKAGE });
});

/** Runs the command and returns what it printed and gave to later steps. */
function command(cwd: string, ...args: string[]) {
	const file = join(cwd, ".git", "github-output");
	writeFileSync(file, "");
	const { status, stdout, stderr } = spawnSync(
		process.execPath,
		[join(PACKAGE, "dist/cli.js"), ...args],
		{
			cwd,
			encoding: "utf8",
			env: {
				PATH: process.env.PATH,
				RIVET_ENDPOINT: stack.endpoint,
				RIVET_TOKEN: stack.token,
				GITHUB_OUTPUT: file,
			},
		},
	);
	return { status, stdout, stderr, output: readFileSync(file, "utf8") };
}

test("a push deploys, a pull request gets a preview, and closing it deletes it", async () => {
	const dir = mkdtempSync(join(tmpdir(), "deploy-"));
	const git = (...args: string[]) => execFileSync("git", args, { cwd: dir });
	const write = (version: string) => {
		for (const [path, content] of Object.entries(testApp(version))) {
			mkdirSync(dirname(join(dir, path)), { recursive: true });
			writeFileSync(join(dir, path), content);
		}
		git("add", "-A");
	};
	const app = unique("cli");
	const preview = `${app}-pr-1`;
	const previewArgs = ["--app", preview, "--experimental-fork-app", app];
	try {
		git("init", "-q");
		write("v1");
		const first = command(dir, "deploy", "--app", app);
		expect(first.stderr).toBe("");
		expect(first.status).toBe(0);
		expect(first.stdout).toContain(`Created app ${app}`);
		expect(first.stdout).toContain(appUrl(app));
		expect(first.output).toMatch(
			new RegExp(`^url=${appUrl(app)}\nrelease=[0-9a-f]{16}\n$`),
		);
		expect(await (await fetchApp(app, "/")).text()).toBe("hello from v1");
		expect(await (await fetchApp(app, "/count?key=a")).json()).toEqual({
			count: 1,
		});

		// The pull request changes the code, and starts from the app's data.
		write("v2");
		await stateSaved();
		const opened = command(dir, "deploy", ...previewArgs);
		expect(opened.status, opened.stderr).toBe(0);
		expect(await (await fetchApp(preview, "/")).text()).toBe("hello from v2");
		expect(await (await fetchApp(preview, "/count?key=a")).json()).toEqual({
			count: 2,
		});
		// A second push to it keeps the preview and what it wrote.
		const again = command(dir, "deploy", ...previewArgs);
		expect(again.status, again.stderr).toBe(0);
		expect(again.stdout).not.toContain("Created");
		expect(await (await fetchApp(preview, "/count?key=a")).json()).toEqual({
			count: 3,
		});

		// The app did not change.
		expect(await (await fetchApp(app, "/")).text()).toBe("hello from v1");
		expect(await (await fetchApp(app, "/count?key=a")).json()).toEqual({
			count: 2,
		});

		// A build that fails fails the job, and the app keeps serving.
		writeFileSync(join(dir, "src/index.ts"), "export const = 1;");
		const broken = command(dir, "deploy", "--app", app);
		expect(broken.status).toBe(1);
		expect(broken.stderr).toContain("bundle_failed");
		expect(broken.output).toBe("");
		expect(await (await fetchApp(app, "/")).text()).toBe("hello from v1");
	} finally {
		const closed = [preview, preview, app].map((id) =>
			command(dir, "delete", "--app", id),
		);
		rmSync(dir, { recursive: true, force: true });
		expect(closed.map((run) => run.status)).toEqual([0, 0, 0]);
		expect(closed[1].stdout).toContain("There is no app");
	}
});
