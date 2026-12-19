// uploadFile turns what an XMLHttpRequest does into one `UploadOutcome`, and
// its promise never rejects. These tests drive a fake request by hand: the
// events that never reach `outcomeOf` (a broken connection, a cancel, an
// upload gone quiet), the progress callbacks, and a load handing over to
// `outcomeOf`.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
	UPLOAD_STALL_MS,
	uploadFile,
	type UploadHooks,
	type UploadOutcome
} from '#lib/api.ts';
import { FakeXhr, installFakeXhr } from './fake-browser';

beforeEach(() => {
	vi.useFakeTimers();
	installFakeXhr();
});
afterEach(() => {
	vi.useRealTimers();
	vi.unstubAllGlobals();
});

/** What `done` has settled as so far: undefined while it is still open. */
function watching(
	done: Promise<UploadOutcome>
): () => UploadOutcome | undefined {
	let outcome: UploadOutcome | undefined;
	void done.then((o) => (outcome = o));
	return () => outcome;
}

interface Started {
	xhr: FakeXhr;
	done: Promise<UploadOutcome>;
	abort: () => void;
	progress: [number, number][];
	sent: () => number;
}

function start(name = 'a.flac', hooks: Partial<UploadHooks> = {}): Started {
	const progress: [number, number][] = [];
	let sent = 0;
	const { done, abort } = uploadFile(new File(['x'], name), {
		replace: false,
		onProgress: (loaded, total) => progress.push([loaded, total]),
		onSent: () => sent++,
		...hooks
	});
	return { xhr: FakeXhr.made.at(-1)!, done, abort, progress, sent: () => sent };
}

describe('uploadFile', () => {
	it('posts the file as the raw body with a non-simple content type', () => {
		const { xhr } = start('My Song.flac');
		expect(xhr.method).toBe('POST');
		expect(xhr.url).toBe('/api/library/upload?filename=My%20Song.flac');
		expect(xhr.headers.get('Content-Type')).toBe('application/octet-stream');
		expect(xhr.body).toBeInstanceOf(File);
	});

	it('asks to replace only when told to', () => {
		const { xhr } = start('a.zip', { replace: true });
		expect(xhr.url).toBe('/api/library/upload?filename=a.zip&replace=true');
		expect(xhr.headers.get('Content-Type')).toBe('application/zip');
	});

	it('a broken connection is unreachable', async () => {
		const s = start();
		s.xhr.fail();
		expect(await s.done).toEqual({ kind: 'unreachable' });
	});

	it('an upload that sends nothing for too long is given up as unreachable', async () => {
		const s = start();
		const outcome = watching(s.done);
		await vi.advanceTimersByTimeAsync(UPLOAD_STALL_MS - 1);
		expect(outcome()).toBeUndefined();
		expect(s.xhr.aborted).toBe(false);
		await vi.advanceTimersByTimeAsync(1);
		// The request is hung up, and that isn't mistaken for a cancel.
		expect(s.xhr.aborted).toBe(true);
		expect(outcome()).toEqual({ kind: 'unreachable' });
	});

	it('every byte that leaves starts the wait again', async () => {
		const s = start();
		const outcome = watching(s.done);
		await vi.advanceTimersByTimeAsync(UPLOAD_STALL_MS - 1);
		// Counted or not, it is a sign of life.
		s.xhr.progress(5, 0);
		await vi.advanceTimersByTimeAsync(UPLOAD_STALL_MS - 1);
		expect(outcome()).toBeUndefined();
		await vi.advanceTimersByTimeAsync(1);
		expect(outcome()).toEqual({ kind: 'unreachable' });
	});

	it('once every byte is out nems may take as long as it needs', async () => {
		const s = start('big.zip');
		const outcome = watching(s.done);
		s.xhr.progress(100, 100);
		s.xhr.sent();
		expect(vi.getTimerCount()).toBe(0);
		await vi.advanceTimersByTimeAsync(20 * UPLOAD_STALL_MS);
		expect(outcome()).toBeUndefined();
		expect(s.xhr.aborted).toBe(false);
		s.xhr.respond(201, JSON.stringify({ albums: [], skipped: [] }));
		expect(await s.done).toMatchObject({ kind: 'added' });
	});

	it('nothing is left waiting once an upload has settled', async () => {
		const failed = start();
		failed.xhr.fail();
		await failed.done;
		// A straggling progress event must not start the wait again.
		failed.xhr.progress(1, 2);
		expect(vi.getTimerCount()).toBe(0);

		const cancelled = start();
		cancelled.abort();
		await cancelled.done;
		expect(vi.getTimerCount()).toBe(0);

		const refused = start();
		refused.xhr.respond(415, JSON.stringify({ error: 'not audio' }));
		await refused.done;
		expect(vi.getTimerCount()).toBe(0);
	});

	it('aborting through the handle cancels the request and says cancelled', async () => {
		const s = start();
		s.abort();
		expect(s.xhr.aborted).toBe(true);
		expect(await s.done).toEqual({ kind: 'cancelled' });
	});

	it('a load hands the status and body to outcomeOf', async () => {
		const added = start();
		added.xhr.respond(201, JSON.stringify({ albums: [], skipped: [] }));
		expect(await added.done).toEqual({
			kind: 'added',
			result: { albums: [], skipped: [] }
		});

		const refused = start();
		refused.xhr.respond(415, JSON.stringify({ error: 'not audio' }));
		expect(await refused.done).toEqual({
			kind: 'failed',
			status: 415,
			message: 'not audio'
		});
	});

	it('a load that is not JSON still settles, as failed', async () => {
		const s = start();
		s.xhr.respond(502, 'Bad Gateway');
		expect(await s.done).toEqual({
			kind: 'failed',
			status: 502,
			message: 'Bad Gateway'
		});
	});

	it('reports progress only when the total is known', () => {
		const s = start();
		s.xhr.progress(10, 100);
		s.xhr.progress(5, 0);
		s.xhr.progress(100, 100);
		expect(s.progress).toEqual([
			[10, 100],
			[100, 100]
		]);
	});

	it('says every byte is out once, when the upload finishes', () => {
		const s = start();
		expect(s.sent()).toBe(0);
		s.xhr.sent();
		expect(s.sent()).toBe(1);
	});

	it('the first outcome stands when events pile up', async () => {
		const s = start();
		s.xhr.fail();
		s.xhr.respond(201, JSON.stringify({ albums: [] }));
		expect(await s.done).toEqual({ kind: 'unreachable' });
	});
});
