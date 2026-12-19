// `request` is the one door every API call goes through, so what these tests
// pin is what the UI leans on when something goes wrong: which message the
// user reads, which status the callers branch on, and which refusals turn
// into a `DeviceChanged` or a `PlaylistError`. `fetch` is a stub throughout:
// nothing here touches a socket or a real timer.

import { afterEach, describe, expect, it, vi } from 'vitest';
import {
	ApiError,
	DeviceChanged,
	PlaylistError,
	api,
	collisionOf,
	outcomeOf,
	type Collision,
	type ErrorBody,
	type PlaylistProblem,
	type Skipped,
	type UploadOutcome,
	type UploadResult
} from '#lib/api.ts';

afterEach(() => {
	vi.unstubAllGlobals();
	vi.restoreAllMocks();
});

type Fetch = typeof fetch;

/**
 * Stubs `fetch` with a canned answer and returns the mock to inspect. A
 * Response body can be read once, so a test that calls twice passes a
 * function and gets a fresh one each time.
 */
function answerWith(res: Response | (() => Response)) {
	const mock = vi.fn<Fetch>(async () =>
		typeof res === 'function' ? res() : res
	);
	vi.stubGlobal('fetch', mock);
	return mock;
}

/** Stubs `fetch` so that the request itself fails. */
function failWith(reason: unknown) {
	const mock = vi.fn<Fetch>(async () => {
		throw reason;
	});
	vi.stubGlobal('fetch', mock);
	return mock;
}

/** Runs `call` and hands back what it threw; a call that succeeds fails the test. */
async function thrownBy(call: () => Promise<unknown>): Promise<unknown> {
	try {
		await call();
	} catch (e) {
		return e;
	}
	throw new Error('expected the call to throw');
}

/** The `ApiError` a call refused with. */
async function refusal(call: () => Promise<unknown>): Promise<ApiError> {
	const e = await thrownBy(call);
	expect(e).toBeInstanceOf(ApiError);
	return e as ApiError;
}

const json = (body: unknown, status = 200) =>
	new Response(JSON.stringify(body), { status });

describe('request, as seen through api.version', () => {
	it('a JSON error body is the message, whatever the status text says', async () => {
		const body: ErrorBody = { error: 'no such thing' };
		answerWith(
			new Response(JSON.stringify(body), {
				status: 404,
				statusText: 'Not Found'
			})
		);
		const e = await refusal(() => api.version());
		expect(e.message).toBe('no such thing');
		expect(e.status).toBe(404);
	});

	it('a plain text body is kept, trimmed', async () => {
		answerWith(new Response('  upstream timed out\n', { status: 504 }));
		const e = await refusal(() => api.version());
		expect(e.message).toBe('upstream timed out');
		expect(e.status).toBe(504);
	});

	it('an empty body becomes the status and its text', async () => {
		answerWith(new Response('', { status: 502, statusText: 'Bad Gateway' }));
		const e = await refusal(() => api.version());
		expect(e.message).toBe('502 Bad Gateway');
	});

	it('a JSON body without a string error keeps the text as it came', async () => {
		answerWith(new Response('{"error":5}', { status: 500 }));
		const e = await refusal(() => api.version());
		expect(e.message).toBe('{"error":5}');
	});

	it('a JSON null body does not crash the error path', async () => {
		answerWith(new Response('null', { status: 500 }));
		const e = await refusal(() => api.version());
		expect(e.message).toBe('null');
		expect(e.status).toBe(500);
	});

	it('a request that cannot be made is an ApiError with status 0', async () => {
		failWith(new TypeError('Failed to fetch'));
		const e = await refusal(() => api.version());
		expect(e.status).toBe(0);
		expect(e.message).toBe('nems is unreachable');
	});

	it('an aborted request is rethrown as it is, not as unreachable', async () => {
		const abort = new DOMException('aborted', 'AbortError');
		failWith(abort);
		const e = await thrownBy(() => api.version());
		expect(e).toBe(abort);
		expect(e).not.toBeInstanceOf(ApiError);
	});

	it('a timeout is unreachable, not an abort', async () => {
		// What `AbortSignal.timeout` rejects fetch with.
		failWith(new DOMException('timed out', 'TimeoutError'));
		const e = await refusal(() => api.version());
		expect(e.status).toBe(0);
	});

	it('a body that breaks off mid-read is unreachable, not a raw TypeError', async () => {
		const broken = () =>
			new Response(
				new ReadableStream({
					start(c) {
						c.error(new TypeError('network error'));
					}
				}),
				{ status: 200 }
			);
		answerWith(broken);
		const e = await refusal(() => api.version());
		expect(e.kind).toBe('unreachable');
		expect(e.status).toBe(0);
		// And a playlist call turns it into a PlaylistError like any other.
		const p = await thrownBy(() => api.playlist(1));
		expect(p).toBeInstanceOf(PlaylistError);
		expect((p as PlaylistError).problem).toBe('unreachable');
	});

	it('a body read that is aborted is rethrown as it is', async () => {
		const abort = new DOMException('aborted', 'AbortError');
		answerWith(
			() =>
				new Response(
					new ReadableStream({
						start(c) {
							c.error(abort);
						}
					}),
					{ status: 200 }
				)
		);
		expect(await thrownBy(() => api.version())).toBe(abort);
	});

	it('a 204 answers undefined, whatever the call expects', async () => {
		answerWith(new Response(null, { status: 204 }));
		expect(await api.selectDevice('10.0.0.5')).toBeUndefined();
	});

	it('an empty 200 answers undefined', async () => {
		answerWith(new Response('', { status: 200 }));
		expect(await api.version()).toBeUndefined();
	});

	it('a JSON 200 is parsed', async () => {
		answerWith(json({ version: '1.2.3' }));
		expect(await api.version()).toEqual({ version: '1.2.3' });
	});

	it('a 200 that is not JSON is a malformed ApiError that keeps its status', async () => {
		answerWith(new Response('<html>', { status: 200 }));
		const e = await refusal(() => api.version());
		expect(e.kind).toBe('malformed');
		expect(e.status).toBe(200);
		expect(e.message).toBe('unexpected reply from nems');
	});

	it('a 202 with a body that is not JSON is malformed too', async () => {
		answerWith(new Response('ok', { status: 202 }));
		const e = await refusal(() => api.selectDevice('h'));
		expect(e.kind).toBe('malformed');
		expect(e.status).toBe(202);
	});

	it('an unreachable nems is unreachable and an error status is refused', async () => {
		failWith(new TypeError('Failed to fetch'));
		expect((await refusal(() => api.version())).kind).toBe('unreachable');
		answerWith(json({ error: 'no' } satisfies ErrorBody, 500));
		expect((await refusal(() => api.version())).kind).toBe('refused');
	});

	it('a playlist call keeps the kind of what went wrong', async () => {
		answerWith(new Response('<html>', { status: 200 }));
		const e = await thrownBy(() => api.playlist(1));
		expect(e).toBeInstanceOf(PlaylistError);
		expect((e as PlaylistError).kind).toBe('malformed');
		expect((e as PlaylistError).problem).toBe('failed');
	});

	it('a body is sent as JSON, and no body sends no content type', async () => {
		const mock = answerWith(() => new Response(null, { status: 204 }));
		await api.selectDevice('10.0.0.5');
		await api.version();
		const [post, get] = mock.mock.calls;
		expect(post[0]).toBe('/api/device');
		expect(post[1]).toMatchObject({
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: '{"host":"10.0.0.5"}'
		});
		expect(get[1]).toMatchObject({ method: 'GET', headers: {} });
		expect(get[1]?.body).toBeUndefined();
	});

	it("the caller's abort signal reaches fetch", async () => {
		const mock = answerWith(json({}));
		const ctl = new AbortController();
		await api.state(ctl.signal);
		expect(mock.mock.calls[0][1]?.signal).toBe(ctl.signal);
	});
});

describe('DeviceChanged', () => {
	it('a 409 on cmd names the device the command was for', async () => {
		answerWith(json({ error: 'device changed' } satisfies ErrorBody, 409));
		const e = await thrownBy(() => api.cmd('10.0.0.5', { cmd: 'toggle' }));
		expect(e).toBeInstanceOf(DeviceChanged);
		expect((e as DeviceChanged).sentFor).toBe('10.0.0.5');
		expect((e as DeviceChanged).status).toBe(409);
	});

	it('a 409 on play names the device too', async () => {
		answerWith(json({ error: 'device changed' } satisfies ErrorBody, 409));
		const e = await thrownBy(() => api.play('10.0.0.6', 'srv', 'obj'));
		expect(e).toBeInstanceOf(DeviceChanged);
		expect((e as DeviceChanged).sentFor).toBe('10.0.0.6');
	});

	it('cmd and play send the device along in the body', async () => {
		const mock = answerWith(() => new Response(null, { status: 204 }));
		await api.cmd('10.0.0.5', { cmd: 'volume', value: 30 });
		await api.play('10.0.0.5', 'srv', 'obj');
		expect(JSON.parse(mock.mock.calls[0][1]?.body as string)).toEqual({
			cmd: 'volume',
			value: 30,
			device: '10.0.0.5'
		});
		expect(JSON.parse(mock.mock.calls[1][1]?.body as string)).toEqual({
			server: 'srv',
			id: 'obj',
			device: '10.0.0.5'
		});
	});

	it('other refusals on cmd stay plain ApiErrors', async () => {
		answerWith(json({ error: 'device is busy' } satisfies ErrorBody, 502));
		const e = await refusal(() => api.cmd('10.0.0.5', { cmd: 'toggle' }));
		expect(e).not.toBeInstanceOf(DeviceChanged);
		expect(e.status).toBe(502);
		expect(e.message).toBe('device is busy');
	});

	it('an unreachable nems on play stays status 0, not DeviceChanged', async () => {
		failWith(new TypeError('Failed to fetch'));
		const e = await refusal(() => api.play('10.0.0.5', 'srv', 'obj'));
		expect(e).not.toBeInstanceOf(DeviceChanged);
		expect(e.status).toBe(0);
	});

	it('a 409 on any other route stays a plain ApiError', async () => {
		answerWith(json({ error: 'conflict' } satisfies ErrorBody, 409));
		const e = await refusal(() => api.selectDevice('10.0.0.5'));
		expect(e).not.toBeInstanceOf(DeviceChanged);
		expect(e.status).toBe(409);
		expect(e.message).toBe('conflict');
	});
});

describe('PlaylistError.problem', () => {
	const cases: [number, PlaylistProblem][] = [
		[404, 'gone'],
		[422, 'rejected'],
		[503, 'read_only'],
		[500, 'failed'],
		[409, 'failed'],
		[400, 'failed']
	];
	for (const [status, problem] of cases) {
		it(`a ${status} on a playlist call is "${problem}"`, async () => {
			answerWith(json({ error: 'nope' } satisfies ErrorBody, status));
			const e = await thrownBy(() => api.deletePlaylist(1));
			expect(e).toBeInstanceOf(PlaylistError);
			expect((e as PlaylistError).problem).toBe(problem);
			expect((e as PlaylistError).status).toBe(status);
			expect((e as PlaylistError).message).toBe('nope');
		});
	}

	it('no answer at all on a playlist call is "unreachable"', async () => {
		failWith(new TypeError('Failed to fetch'));
		const e = await thrownBy(() => api.playlist(1));
		expect(e).toBeInstanceOf(PlaylistError);
		expect((e as PlaylistError).problem).toBe('unreachable');
		expect((e as PlaylistError).status).toBe(0);
	});

	it('an abort on a playlist call is not wrapped', async () => {
		const abort = new DOMException('aborted', 'AbortError');
		failWith(abort);
		expect(await thrownBy(() => api.playlist(1))).toBe(abort);
	});

	it('the playlists list is a plain ApiError, so a 404 can mean "no library"', async () => {
		answerWith(json({ error: 'no library' } satisfies ErrorBody, 404));
		const e = await refusal(() => api.playlists());
		expect(e).not.toBeInstanceOf(PlaylistError);
		expect(e.status).toBe(404);
	});
});

describe('outcomeOf', () => {
	const result: UploadResult = {
		albums: [
			{
				artist: 'Boards of Canada',
				title: 'Geogaddi',
				tracks: 23,
				server: 'srv',
				id: 'obj',
				replaced: false
			}
		],
		skipped: [{ name: 'cover.jpg', reason: 'unsupported_type' }]
	};
	const skipped: Skipped[] = [
		{ name: 'notes.txt', reason: 'unsupported_type' }
	];

	/** Narrows an outcome to one kind, failing the test if it is another. */
	function expectKind<K extends UploadOutcome['kind']>(
		outcome: UploadOutcome,
		kind: K
	): Extract<UploadOutcome, { kind: K }> {
		expect(outcome.kind).toBe(kind);
		return outcome as Extract<UploadOutcome, { kind: K }>;
	}

	it('a 201 is the albums added and what was skipped', () => {
		const out = expectKind(outcomeOf(201, JSON.stringify(result)), 'added');
		expect(out.result).toEqual(result);
	});

	it('a 201 without a skipped list reads it as empty', () => {
		const out = expectKind(
			outcomeOf(201, JSON.stringify({ albums: result.albums })),
			'added'
		);
		expect(out.result.skipped).toEqual([]);
		expect(out.result.albums).toEqual(result.albums);
	});

	it('a 201 with a malformed body is a failure that says so', () => {
		for (const text of ['not json', '{}', '{"albums":"x"}', 'null', '']) {
			const out = expectKind(outcomeOf(201, text), 'failed');
			expect(out.status).toBe(201);
			expect(out.message).toBe('unexpected reply from nems');
		}
	});

	it('a 409 with an album conflict is a collision on the album', () => {
		const body: ErrorBody = {
			error: 'already there',
			conflict: { artist: 'Autechre', title: 'Amber', track: null }
		};
		const out = expectKind(outcomeOf(409, JSON.stringify(body)), 'conflict');
		expect(out.collision).toEqual({
			kind: 'album',
			artist: 'Autechre',
			album: 'Amber'
		} satisfies Collision);
	});

	it('a 409 with a track conflict is a collision on the track', () => {
		const body: ErrorBody = {
			error: 'already there',
			conflict: { artist: 'Autechre', title: 'Amber', track: 'Foil' }
		};
		const out = expectKind(outcomeOf(409, JSON.stringify(body)), 'conflict');
		expect(out.collision).toEqual({
			kind: 'track',
			artist: 'Autechre',
			album: 'Amber',
			track: 'Foil'
		} satisfies Collision);
	});

	it('a 409 without conflict detail is a failure carrying the message', () => {
		const out = expectKind(
			outcomeOf(409, JSON.stringify({ error: 'busy' } satisfies ErrorBody)),
			'failed'
		);
		expect(out.status).toBe(409);
		expect(out.message).toBe('busy');
	});

	it('a 422 with skipped is "no audio", with the list', () => {
		const body: ErrorBody = { error: 'no audio in that zip', skipped };
		const out = expectKind(outcomeOf(422, JSON.stringify(body)), 'no_audio');
		expect(out.message).toBe('no audio in that zip');
		expect(out.skipped).toEqual(skipped);
	});

	it('a 422 without skipped is a plain failure', () => {
		const out = expectKind(
			outcomeOf(422, JSON.stringify({ error: 'bad zip' } satisfies ErrorBody)),
			'failed'
		);
		expect(out.status).toBe(422);
		expect(out.message).toBe('bad zip');
	});

	it('a body that is not JSON is the failure message, trimmed', () => {
		const out = expectKind(outcomeOf(502, ' Bad Gateway\n'), 'failed');
		expect(out.status).toBe(502);
		expect(out.message).toBe('Bad Gateway');
	});

	it('an empty body names the status', () => {
		const out = expectKind(outcomeOf(500, ''), 'failed');
		expect(out.status).toBe(500);
		expect(out.message).toBe('error 500');
	});

	it('a conflict body on a status other than 409 is not a collision', () => {
		const body: ErrorBody = {
			error: 'odd',
			conflict: { artist: 'A', title: 'B', track: null }
		};
		const out = expectKind(outcomeOf(400, JSON.stringify(body)), 'failed');
		expect(out.message).toBe('odd');
	});
});

describe('collisionOf', () => {
	it('nothing, or no artist, is no collision', () => {
		expect(collisionOf(undefined)).toBeNull();
		expect(collisionOf(null)).toBeNull();
		expect(collisionOf({ title: 'Amber' })).toBeNull();
		expect(collisionOf({ artist: 7, title: 'Amber' })).toBeNull();
	});

	it('a missing title reads as an empty album name', () => {
		expect(collisionOf({ artist: 'Autechre' })).toEqual({
			kind: 'album',
			artist: 'Autechre',
			album: ''
		});
	});

	it('a null track is the album, a string track is the track', () => {
		expect(collisionOf({ artist: 'A', title: 'B', track: null })?.kind).toBe(
			'album'
		);
		expect(collisionOf({ artist: 'A', title: 'B', track: 'C' })).toEqual({
			kind: 'track',
			artist: 'A',
			album: 'B',
			track: 'C'
		});
	});
});
