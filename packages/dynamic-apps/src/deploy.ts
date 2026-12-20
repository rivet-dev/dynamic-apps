// The `dynamic-apps` command: deploys a repository's files as an app, for use
// from a terminal or a CI job.
import { execFileSync } from "node:child_process";
import { appendFileSync, lstatSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { parseArgs } from "node:util";
import {
	type CreateInput,
	createDynamicApps,
	type DynamicApps,
	DynamicAppsError,
} from "./index.js";

const USAGE = `Usage:
  dynamic-apps deploy --app <id> [--dir <path>]
  dynamic-apps delete --app <id>

deploy creates the app when there is none, deploys the files git tracks in
--dir (default: the current folder), and prints the app's URL.
delete removes the app and its data. It succeeds when there is no such app.

Experimental, for a deploy that creates the app: start as a preview, with a
copy of the actors and data of
  --experimental-fork-app <id>              another app
  --experimental-fork-namespace <name>      a namespace
  --experimental-fork-pool <name>           and the pool its actors use

Environment:
  RIVET_ENDPOINT    the Rivet Engine, such as https://api.rivet.dev
  RIVET_TOKEN       a token for the namespace Rivet Services runs in
  RIVET_NAMESPACE   that namespace (default: default)
`;

/** A mistake in how the command was called. */
class UsageError extends Error {}

export interface Output {
	log(line: string): void;
	error(line: string): void;
}

/** The files git tracks in `dir`, by path from `dir`. */
export function trackedFiles(dir: string): Record<string, string | Uint8Array> {
	const listed = execFileSync("git", ["ls-files", "-z"], {
		cwd: dir,
		encoding: "utf8",
		maxBuffer: 64 * 1024 * 1024,
	});
	const files: Record<string, string | Uint8Array> = {};
	for (const path of listed.split("\0")) {
		if (!path || path.split("/").includes("node_modules")) continue;
		const stat = lstatSync(join(dir, path), { throwIfNoEntry: false });
		// A tracked file that was removed, a submodule or a link.
		if (!stat?.isFile()) continue;
		files[path] = content(readFileSync(join(dir, path)));
	}
	return files;
}

/** Text stays text, which is smaller on the way than bytes. */
function content(bytes: Uint8Array): string | Uint8Array {
	try {
		return new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(
			bytes,
		);
	} catch {
		return new Uint8Array(bytes);
	}
}

function forkInput(values: {
	"experimental-fork-app"?: string;
	"experimental-fork-namespace"?: string;
	"experimental-fork-pool"?: string;
}): CreateInput["experimentalForkFrom"] {
	const app = values["experimental-fork-app"];
	const namespace = values["experimental-fork-namespace"];
	const pool = values["experimental-fork-pool"];
	if (app && namespace) {
		throw new UsageError("fork an app or a namespace, not both");
	}
	if (pool && !namespace) {
		throw new UsageError(
			"--experimental-fork-pool goes with --experimental-fork-namespace",
		);
	}
	if (app) return { app };
	return namespace ? { namespace, pool } : undefined;
}

/** Runs the command and returns its exit code. */
export async function run(
	args: string[],
	env: Record<string, string | undefined>,
	output: Output = console,
	connect: typeof createDynamicApps = createDynamicApps,
): Promise<number> {
	try {
		const { command, values } = parse(args);
		if (values.help) {
			output.log(USAGE);
			return 0;
		}
		const { app: id } = values;
		if (!id) throw new UsageError("--app is required");
		const { RIVET_ENDPOINT, RIVET_TOKEN, RIVET_NAMESPACE } = env;
		if (!RIVET_ENDPOINT || !RIVET_TOKEN) {
			throw new UsageError("RIVET_ENDPOINT and RIVET_TOKEN are required");
		}
		const fork = forkInput(values);
		const apps = connect({
			endpoint: RIVET_ENDPOINT,
			token: RIVET_TOKEN,
			namespace: RIVET_NAMESPACE || undefined,
		});
		if (command === "delete") await remove(apps, id, output);
		else await deploy(apps, id, values.dir ?? ".", fork, env, output);
		return 0;
	} catch (error) {
		if (error instanceof UsageError) {
			output.error(`${error.message}\n\n${USAGE}`);
			return 2;
		}
		output.error(
			error instanceof DynamicAppsError
				? `${error.code}: ${error.message}`
				: String(error),
		);
		return 1;
	}
}

function parse(args: string[]) {
	const parsed = (() => {
		try {
			return parseArgs({
				args,
				allowPositionals: true,
				options: {
					app: { type: "string" },
					dir: { type: "string" },
					help: { type: "boolean", short: "h" },
					"experimental-fork-app": { type: "string" },
					"experimental-fork-namespace": { type: "string" },
					"experimental-fork-pool": { type: "string" },
				},
			});
		} catch (error) {
			throw new UsageError((error as Error).message);
		}
	})();
	const [command, ...rest] = parsed.positionals;
	const known = command === "deploy" || command === "delete";
	if (!parsed.values.help && (!known || rest.length > 0)) {
		throw new UsageError("the command is deploy or delete");
	}
	return { command, values: parsed.values };
}

async function deploy(
	apps: DynamicApps,
	id: string,
	dir: string,
	fork: CreateInput["experimentalForkFrom"],
	env: Record<string, string | undefined>,
	output: Output,
): Promise<void> {
	const source = trackedFiles(dir);
	const count = Object.keys(source).length;
	if (count === 0) throw new Error(`git tracks no files in ${dir}`);
	try {
		await apps.create(id, { experimentalForkFrom: fork });
		output.log(`Created ${fork ? "preview" : "app"} ${id}`);
	} catch (error) {
		if (!(error instanceof DynamicAppsError && error.code === "app_exists")) {
			throw error;
		}
	}
	output.log(`Deploying ${count} files to ${id}`);
	const release = await apps.deploy(id, { source });
	const { url } = await apps.get(id);
	output.log(`Release ${release.id} is active`);
	if (url) output.log(url);
	// What later steps of a GitHub Actions job read.
	if (env.GITHUB_OUTPUT) {
		appendFileSync(
			env.GITHUB_OUTPUT,
			`url=${url ?? ""}\nrelease=${release.id}\n`,
		);
	}
}

async function remove(
	apps: DynamicApps,
	id: string,
	output: Output,
): Promise<void> {
	try {
		await apps.delete(id);
		output.log(`Deleted ${id}`);
	} catch (error) {
		if (
			!(error instanceof DynamicAppsError && error.code === "app_not_found")
		) {
			throw error;
		}
		output.log(`There is no app ${id}`);
	}
}
