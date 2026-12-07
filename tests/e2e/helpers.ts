import { createClient } from "rivetkit/client";
import { inject } from "vitest";
import type { Stack } from "./stack.ts";

export { waitFor } from "./stack.ts";

export const stack: Stack = inject("stack");

/** An actor handle or accessor whose actions are not typed. */
export type Loose = any;

/** The actors Services hosts: namespace `default`, pool `services`. */
export const services: Loose = createClient({
	endpoint: stack.endpoint,
	token: stack.token,
	namespace: "default",
	poolName: "services",
	disableMetadataLookup: true,
});

/** A name no earlier run used. */
export function unique(prefix: string): string {
	return `${prefix}-${Date.now().toString(36)}${Math.floor(Math.random() * 1296).toString(36)}`;
}

/** Calls the Engine's API with the admin token. */
export async function engine(
	path: string,
	init: { method?: string; body?: unknown; token?: string } = {},
): Promise<{ status: number; body: any }> {
	const response = await fetch(`${stack.endpoint}${path}`, {
		method: init.method ?? "GET",
		headers: {
			Authorization: `Bearer ${init.token ?? stack.token}`,
			"Content-Type": "application/json",
		},
		body: init.body === undefined ? undefined : JSON.stringify(init.body),
	});
	const text = await response.text();
	let body: unknown = text;
	try {
		body = JSON.parse(text);
	} catch {
		// Not JSON.
	}
	return { status: response.status, body };
}

/** Runs every step even when one fails, so a failed cleanup never hides a test's own error. */
export async function cleanUp(
	...steps: Array<() => Promise<unknown>>
): Promise<void> {
	for (const step of steps) {
		try {
			await step();
		} catch (error) {
			console.warn("cleanup failed:", error);
		}
	}
}
