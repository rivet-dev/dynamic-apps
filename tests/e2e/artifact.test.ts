import { createHash, randomBytes } from "node:crypto";
import { expect, test } from "vitest";
import { services, stack } from "./helpers.ts";

const CHUNK_BYTES = 512 * 1024;

test("a temp artifact uploads in chunks and downloads byte for byte", async () => {
	// Three chunks, the last one short.
	const bytes = randomBytes(CHUNK_BYTES * 2 + 4321);
	const digest = `sha256:${createHash("sha256").update(bytes).digest("hex")}`;
	const url = `${stack.servicesUrl}/agentos/v1/temp-artifacts/${digest}`;
	const artifact = services.tempArtifact.getOrCreate([digest]);

	expect((await fetch(url)).status).toBe(404);
	expect(await artifact.begin({ sizeBytes: bytes.length })).toEqual({
		committed: false,
	});
	for (let index = 0; index * CHUNK_BYTES < bytes.length; index++) {
		const chunk = bytes.subarray(
			index * CHUNK_BYTES,
			(index + 1) * CHUNK_BYTES,
		);
		await artifact.write({ index, data: chunk.toString("base64") });
	}
	// Uploaded but not committed is still absent.
	expect((await fetch(url)).status).toBe(404);
	const stat = await artifact.commit();
	expect(Number(stat.sizeBytes)).toBe(bytes.length);

	const response = await fetch(url);
	expect(response.status).toBe(200);
	expect(response.headers.get("content-length")).toBe(String(bytes.length));
	expect(Buffer.from(await response.arrayBuffer()).equals(bytes)).toBe(true);

	// The same digest again has nothing to upload.
	expect(await artifact.begin({ sizeBytes: bytes.length })).toEqual({
		committed: true,
	});
});
