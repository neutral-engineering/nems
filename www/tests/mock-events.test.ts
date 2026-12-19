// The mock's /api/events keeps one timer and one set entry per open stream
// (/api/info counts them as `listeners`). A stream the client has closed
// must leave neither behind, or a long dev session leaks one per reload and
// the mock keeps resending to nobody.

import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { startMock, type MockServer } from './mock-server';

describe('the mock drops an event stream when the client closes it', () => {
	let mock: MockServer;

	beforeAll(async () => {
		mock = await startMock();
	}, 20_000);

	afterAll(async () => {
		await mock?.stop();
	});

	async function listeners(): Promise<number> {
		const res = await fetch(mock.base + '/api/info');
		return ((await res.json()) as { listeners: number }).listeners;
	}

	async function until(want: number): Promise<number> {
		let seen = -1;
		for (let i = 0; i < 50; i++) {
			seen = await listeners();
			if (seen === want) break;
			await new Promise((r) => setTimeout(r, 20));
		}
		return seen;
	}

	it('counts a stream while it is open and none once it is cancelled', async () => {
		expect(await listeners()).toBe(0);
		const streams = await Promise.all(
			[0, 1, 2].map(() => fetch(mock.base + '/api/events'))
		);
		const readers = streams.map((s) => s.body!.getReader());
		for (const r of readers) {
			// The first frame is the snapshot, sent on connect.
			const { value } = await r.read();
			expect(new TextDecoder().decode(value)).toMatch(/^data: /);
		}
		expect(await until(3)).toBe(3);
		for (const r of readers) await r.cancel();
		expect(await until(0)).toBe(0);
	});
});
