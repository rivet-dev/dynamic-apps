// Serves npm tarballs to build VMs from a loopback port: the RivetKit builds in
// the folder DYNAMIC_APPS_E2E_RIVETKIT_TARBALLS names, which are not on npm
// yet, and a package that holds a native addon.
import { execFileSync } from "node:child_process";
import {
	createReadStream,
	existsSync,
	mkdirSync,
	readdirSync,
	writeFileSync,
} from "node:fs";
import { createServer } from "node:http";
import { basename, join } from "node:path";

/** The package with a native addon. Its version is 1.0.0. */
export const NATIVE_PACKAGE = "dynamic-apps-e2e-native";

function packNative(dir: string): string {
	const root = join(dir, "native", "package");
	mkdirSync(join(root, "build", "Release"), { recursive: true });
	writeFileSync(
		join(root, "package.json"),
		JSON.stringify({
			name: NATIVE_PACKAGE,
			version: "1.0.0",
			main: "index.js",
		}),
	);
	writeFileSync(
		join(root, "index.js"),
		"module.exports = require('./build/Release/addon.node');\n",
	);
	writeFileSync(join(root, "build", "Release", "addon.node"), "\x7fELF");
	const tarball = join(dir, `${NATIVE_PACKAGE}-1.0.0.tgz`);
	execFileSync("tar", ["-czf", tarball, "-C", join(dir, "native"), "package"]);
	return tarball;
}

function packageName(tarball: string): string {
	const manifest = execFileSync(
		"tar",
		["-xzOf", tarball, "package/package.json"],
		{ encoding: "utf8" },
	);
	return JSON.parse(manifest).name;
}

/**
 * Starts the server. `overrides` is the URL of every package it serves, by
 * package name, which is the value of DYNAMIC_APPS_NPM_OVERRIDES.
 */
export async function serveTarballs(
	dir: string,
	port: number,
): Promise<{ overrides: Record<string, string>; close: () => void }> {
	mkdirSync(dir, { recursive: true });
	const tarballs = [packNative(dir)];
	const rivetkit = process.env.DYNAMIC_APPS_E2E_RIVETKIT_TARBALLS;
	if (rivetkit) {
		for (const name of readdirSync(rivetkit)) {
			if (name.endsWith(".tgz")) tarballs.push(join(rivetkit, name));
		}
	}
	const files = new Map(tarballs.map((path) => [basename(path), path]));
	const server = createServer((request, response) => {
		const path = files.get((request.url ?? "").slice(1));
		if (!path || !existsSync(path)) {
			response.writeHead(404).end();
			return;
		}
		response.writeHead(200, { "Content-Type": "application/octet-stream" });
		createReadStream(path).pipe(response);
	});
	await new Promise<void>((resolve, reject) => {
		server.once("error", reject);
		server.listen(port, "127.0.0.1", resolve);
	});
	const overrides = Object.fromEntries(
		tarballs.map((path) => [
			packageName(path),
			`http://127.0.0.1:${port}/${basename(path)}`,
		]),
	);
	return {
		overrides,
		close: () => {
			server.close();
			server.closeAllConnections();
		},
	};
}
