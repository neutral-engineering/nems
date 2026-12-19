// `startLive` is how every page hears from nems: one `EventSource` on
// `/api/events`, with `/api/state` polls to cover while the stream is down.
// These tests drive both by hand on fake timers and pin what a remote left
// open on a phone leans on: it never hammers a dead server, never shows an
// older state over a newer one, says "down" only when nems is unreachable,
// finds out about a stream that died without an error, and stops for good
// when the page lets go of it.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { PlayerState, Snapshot } from '#lib/api.ts';
import {
	DOWN_AFTER_MS,
	POLL_MS,
	POLL_TIMEOUT_MS,
	RETRY_MAX_MS,
	RETRY_MIN_MS,
	SSE_IDLE_RESEND_MS,
	STALE_PLAYING_MS,
	STREAM_SILENT_MS,
	WAKE_MS,
	WATCHDOG_MS
} from '#lib/live.svelte.ts';
import {
	FakeEventSource,
	installFakeBrowser,
	type FakeBrowser,
	type StatePoll
} from './fake-browser';

type LiveModule = typeof import('#lib/live.svelte.ts');

let browser: FakeBrowser;
let live: LiveModule['live'];
let startLive: LiveModule['startLive'];
let stop: () => void = () => {};

// `live` is a module singleton: each test takes a fresh copy of the module,
// so none starts from the state another left behind. The clock starts at a
// fixed date, so no run depends on when it ran.
beforeEach(async () => {
	vi.useFakeTimers();
	vi.setSystemTime(new Date('2026-12-04T13:00:00Z'));
	browser = installFakeBrowser(snapshot());
	vi.resetModules();
	({ live, startLive } = await import('#lib/live.svelte.ts'));
});

afterEach(() => {
	const unexpected = browser.server.unexpected;
	// A teardown that throws must not leave fake timers or globals behind
	// for the next test.
	try {
		stop();
	} finally {
		stop = () => {};
		vi.useRealTimers();
		vi.unstubAllGlobals();
		vi.restoreAllMocks();
	}
	expect(unexpected).toEqual([]);
});

const advance = (ms: number) => vi.advanceTimersByTimeAsync(ms);
/** Runs every promise callback that is due, without moving the clock. */
const settle = () => advance(0);

function snapshot(player: Partial<PlayerState> = {}): Snapshot {
	return {
		connection: {
			state: 'connected',
			device: {
				name: 'Kitchen',
				host: '192.0.2.10',
				model: null,
				firmware: null,
				uuid: null
			}
		},
		player: {
			transport: 'paused',
			title: 'Blue in Green',
			artist: 'Miles Davis',
			album: 'Kind of Blue',
			art_url: null,
			position_ms: 60_000,
			duration_ms: 337_000,
			volume: 30,
			muted: false,
			source: 'dlna',
			quality: null,
			track_id: null,
			...player
		},
		queue: null,
		web_url: null,
		discovery: 0
	};
}

/** A track with a length, playing: the server speaks every second. */
const playing = () => snapshot({ transport: 'playing' });

/** Starts following the fake server; `stop` (and the test's end) stops it. */
function start(): void {
	stop = startLive();
}

/** Starts, then lets the startup poll land and the stream open and send `s`. */
async function startedLive(s: Snapshot = snapshot()): Promise<FakeEventSource> {
	start();
	await settle();
	const es = latest();
	es.open();
	es.frame(s);
	return es;
}

/** The stream asked for most recently. */
function latest(): FakeEventSource {
	const es = FakeEventSource.made.at(-1);
	if (!es) throw new Error('no EventSource has been made');
	return es;
}

const polls = () => browser.server.polls.length;

/** The `/api/state` asked for most recently. */
function lastPoll(): StatePoll {
	const p = browser.server.polls.at(-1);
	if (!p) throw new Error('no /api/state has been asked for');
	return p;
}

describe('reconnecting', () => {
	it('retries a failing stream after 1s, doubling up to 30s, and from 1s again once one sends a frame', async () => {
		browser.server.answering = 'refuse';
		start();
		const delays: number[] = [];
		for (let d = RETRY_MIN_MS; delays.length < 8; d *= 2) {
			delays.push(Math.min(d, RETRY_MAX_MS));
		}
		// Otherwise this test never reaches the cap it is meant to pin.
		expect(delays.slice(-2)).toEqual([RETRY_MAX_MS, RETRY_MAX_MS]);
		for (const delay of delays) {
			const made = FakeEventSource.made.length;
			latest().fail();
			await advance(delay - 1);
			expect(FakeEventSource.made).toHaveLength(made);
			await advance(1);
			expect(FakeEventSource.made).toHaveLength(made + 1);
		}
		// Opening proves nothing: a proxy can answer and then hold the stream.
		latest().open();
		latest().fail();
		let made = FakeEventSource.made.length;
		await advance(RETRY_MAX_MS - 1);
		expect(FakeEventSource.made).toHaveLength(made);
		await advance(1);
		expect(FakeEventSource.made).toHaveLength(made + 1);
		latest().open();
		latest().frame(snapshot());
		latest().fail();
		made = FakeEventSource.made.length;
		await advance(RETRY_MIN_MS - 1);
		expect(FakeEventSource.made).toHaveLength(made);
		await advance(1);
		expect(FakeEventSource.made).toHaveLength(made + 1);
	});

	it('takes a stream that cannot even be made for a failed one: polls, stops calling itself live, and retries after the backoff', async () => {
		const es = await startedLive();
		vi.stubGlobal(
			'EventSource',
			class {
				constructor() {
					throw new SyntaxError('cannot make an EventSource');
				}
			}
		);
		const asked = polls();
		browser.window.online();
		expect(es.closed).toBe(true);
		expect(live.link).toBe('polling');
		vi.stubGlobal('EventSource', FakeEventSource);
		await advance(RETRY_MIN_MS);
		expect(FakeEventSource.made).toHaveLength(2);
		expect(polls()).toBeGreaterThan(asked);
	});
});

describe('the stream and polls together', () => {
	it('drops a poll answer when a stream frame landed while it was in flight', async () => {
		browser.server.answering = 'hold';
		start();
		const es = latest();
		es.open();
		es.frame(snapshot({ title: 'newer, from the stream' }));
		browser.server.polls[0].answer(snapshot({ title: 'older, from a poll' }));
		await settle();
		expect(live.snapshot?.player.title).toBe('newer, from the stream');
		// With no frame since it went out, a poll answer is the newest there is.
		es.fail();
		browser.server.polls[1].answer(snapshot({ title: 'newest, from a poll' }));
		await settle();
		expect(live.snapshot?.player.title).toBe('newest, from a poll');
	});

	it('polls from the start until the stream sends its first frame', async () => {
		start();
		await settle();
		latest().open();
		await advance(3 * POLL_MS);
		expect(polls()).toBe(4);
		latest().frame(snapshot());
		await advance(3 * POLL_MS);
		expect(polls()).toBe(4);
	});

	it('keeps polling after a failure until a new stream sends a frame, not merely until it opens', async () => {
		const es = await startedLive();
		es.fail();
		await advance(RETRY_MIN_MS);
		const quiet = latest();
		// Open, as a proxy that buffers the stream answers, with nothing in it.
		quiet.open();
		const asked = polls();
		await advance(5 * POLL_MS);
		expect(polls()).toBe(asked + 5);
		expect(live.link).toBe('polling');
		quiet.frame(snapshot());
		expect(live.link).toBe('live');
		const after = polls();
		await advance(5 * POLL_MS);
		expect(polls()).toBe(after);
	});

	it('keeps one /api/state in flight at a time, and gives up on one unanswered for 4s', async () => {
		const es = await startedLive();
		browser.server.answering = 'hold';
		es.fail();
		const asked = polls();
		// Polling ticks every 2s meanwhile, and finds the request still out.
		await advance(POLL_TIMEOUT_MS - 1);
		expect(polls()).toBe(asked);
		await advance(1 + POLL_MS);
		expect(polls()).toBe(asked + 1);
	});
});

describe('the link', () => {
	it('is connecting until something answers, live only on a frame, and polling once the stream fails while /api/state answers', async () => {
		browser.server.answering = 'hold';
		start();
		expect(live.link).toBe('connecting');
		browser.server.polls[0].answer(snapshot());
		await settle();
		expect(live.link).toBe('polling');
		latest().open();
		expect(live.link).toBe('polling');
		latest().frame(snapshot());
		expect(live.link).toBe('live');
		browser.server.answering = 'answer';
		latest().fail();
		await settle();
		expect(polls()).toBe(2);
		expect(live.link).toBe('polling');
		await advance(RETRY_MIN_MS);
		latest().open();
		latest().frame(snapshot());
		expect(live.link).toBe('live');
	});

	it('stays live when a poll sent before the first frame fails after it', async () => {
		browser.server.answering = 'hold';
		start();
		latest().open();
		latest().frame(snapshot());
		// The startup poll times out on a stream that is healthy and, paused,
		// may say nothing more for 15s: its failure is older news than the frame.
		await advance(POLL_TIMEOUT_MS + DOWN_AFTER_MS);
		expect(live.link).toBe('live');
	});

	it('goes down only once 4s pass after a failure with nothing heard, and the next answer brings it back', async () => {
		const es = await startedLive();
		browser.server.answering = 'refuse';
		es.fail();
		await advance(DOWN_AFTER_MS - 1);
		expect(live.link).toBe('polling');
		await advance(1);
		expect(live.link).toBe('down');
		browser.server.answering = 'answer';
		await advance(POLL_MS);
		expect(live.link).toBe('polling');
	});

	it('stays up when an answer lands inside the 4s, and counts a full 4s again from the next failure', async () => {
		const es = await startedLive();
		browser.server.answering = 'hold';
		es.fail();
		await advance(1000);
		lastPoll().answer(snapshot());
		browser.server.answering = 'refuse';
		// The next polling tick fails, 2s after the first failure.
		await advance(POLL_MS - 1000);
		await advance(DOWN_AFTER_MS - 1);
		expect(live.link).toBe('polling');
		await advance(1);
		expect(live.link).toBe('down');
	});
});

describe('the watchdog', () => {
	it('lets a stream that resends every 15s, even a few seconds late, run on with no polls and no reconnects', async () => {
		const es = await startedLive();
		const asked = polls();
		// On time, and late as a slow network can deliver them.
		for (const late of [0, 0, 3000, 0, 3000, 3000, 0, 3000]) {
			await advance(SSE_IDLE_RESEND_MS + late);
			expect(live.link).toBe('live');
			es.frame(snapshot());
		}
		expect(polls()).toBe(asked);
		expect(FakeEventSource.made).toEqual([es]);
	});

	it('replaces a paused stream gone silent past the resend deadline, and polls until a new one sends a frame', async () => {
		const es = await startedLive();
		const asked = polls();
		// Until the deadline, silence is a healthy stream between resends.
		await advance(STREAM_SILENT_MS);
		expect(polls()).toBe(asked);
		expect(es.closed).toBe(false);
		await advance(WATCHDOG_MS);
		expect(es.closed).toBe(true);
		expect(polls()).toBe(asked + 1);
		// That poll answered, but says nothing of the stream: not live.
		expect(live.link).toBe('polling');
		await advance(RETRY_MIN_MS + POLL_MS);
		expect(FakeEventSource.made).toHaveLength(2);
		expect(polls()).toBe(asked + 2);
		expect(live.link).toBe('polling');
		latest().open();
		latest().frame(snapshot());
		expect(live.link).toBe('live');
		const after = polls();
		await advance(SSE_IDLE_RESEND_MS);
		expect(polls()).toBe(after);
	});

	it('replaces a stream silent for over 5s while a timed track plays, but not one that ticks every second', async () => {
		const es = await startedLive(playing());
		for (let s = 0; s < 30; s++) {
			await advance(1000);
			es.frame(playing());
		}
		const asked = polls();
		await advance(STALE_PLAYING_MS);
		expect(es.closed).toBe(false);
		await advance(WATCHDOG_MS);
		expect(es.closed).toBe(true);
		expect(live.link).toBe('polling');
		expect(polls()).toBe(asked + 1);
		await advance(RETRY_MIN_MS);
		expect(FakeEventSource.made).toHaveLength(2);
	});

	it('times a paused stream by what the server said, not by a play pressed on the page and not yet answered', async () => {
		const es = await startedLive();
		// Quiet, as a paused stream is between resends.
		await advance(SSE_IDLE_RESEND_MS - WATCHDOG_MS);
		// Play is pressed, and its /api/cmd is still out.
		void live.optimistic({ transport: 'playing' }, () => new Promise(() => {}));
		expect(live.snapshot?.player.transport).toBe('playing');
		await advance(WATCHDOG_MS);
		expect(es.closed).toBe(false);
		// Once the server says it plays, a few seconds' silence does count.
		es.frame(playing());
		await advance(STALE_PLAYING_MS);
		expect(es.closed).toBe(false);
		await advance(WATCHDOG_MS);
		expect(es.closed).toBe(true);
	});

	it('holds an input playing with no track length to the resend deadline, since nothing about it ticks', async () => {
		const es = await startedLive(
			snapshot({ transport: 'playing', duration_ms: 0, source: 'line_in' })
		);
		const asked = polls();
		await advance(STREAM_SILENT_MS);
		expect(es.closed).toBe(false);
		expect(polls()).toBe(asked);
		await advance(WATCHDOG_MS);
		expect(es.closed).toBe(true);
	});

	it('gives a new stream the whole deadline for its first frame, then replaces it even while polls answer', async () => {
		const es = await startedLive();
		await advance(SSE_IDLE_RESEND_MS);
		es.frame(snapshot());
		await advance(4000);
		es.fail();
		await advance(RETRY_MIN_MS);
		const stuck = latest();
		expect(stuck).not.toBe(es);
		const asked = polls();
		await advance(stuck.madeAt + STREAM_SILENT_MS - Date.now());
		expect(stuck.closed).toBe(false);
		expect(polls()).toBeGreaterThan(asked);
		expect(live.link).toBe('polling');
		await advance(WATCHDOG_MS);
		expect(stuck.closed).toBe(true);
	});
});

describe('waking and the network', () => {
	it('polls and reconnects at once after more than 5s in the background, and does neither after less', async () => {
		const es = await startedLive();
		const asked = polls();
		browser.document.hide();
		await advance(WAKE_MS / 2);
		browser.document.show();
		expect(polls()).toBe(asked);
		expect(FakeEventSource.made).toEqual([es]);
		browser.document.hide();
		await advance(2 * WAKE_MS);
		browser.document.show();
		expect(polls()).toBe(asked + 1);
		expect(es.closed).toBe(true);
		expect(FakeEventSource.made).toHaveLength(2);
	});

	it('polls and reconnects at once when the network comes back', async () => {
		const es = await startedLive();
		const asked = polls();
		browser.window.online();
		expect(polls()).toBe(asked + 1);
		expect(es.closed).toBe(true);
		latest().open();
		latest().frame(snapshot({ title: 'after the network came back' }));
		expect(live.link).toBe('live');
		expect(live.snapshot?.player.title).toBe('after the network came back');
	});
});

describe('teardown', () => {
	it('is final: a poll still in flight cannot call the link down after it', async () => {
		browser.server.answering = 'hold';
		start();
		latest().open();
		latest().frame(snapshot());
		stop();
		expect(latest().closed).toBe(true);
		// The startup poll times out, fails, and must change nothing.
		await advance(POLL_TIMEOUT_MS + DOWN_AFTER_MS + 1);
		expect(live.link).toBe('live');
		expect(vi.getTimerCount()).toBe(0);
	});

	it('leaves no timer, listener or stream behind, and a poll answered after it changes nothing', async () => {
		const es = await startedLive(snapshot({ title: 'before teardown' }));
		browser.server.answering = 'hold';
		// A poll in flight, a retry, a down countdown and polling all pending.
		es.fail();
		expect(browser.document.listening).toBe(1);
		expect(browser.window.listening).toBe(1);
		stop();
		expect(browser.document.listening).toBe(0);
		expect(browser.window.listening).toBe(0);
		lastPoll().answer(snapshot({ title: 'after teardown' }));
		// Nothing pending, not merely nothing left once it has all run.
		expect(vi.getTimerCount()).toBe(0);
		await advance(RETRY_MAX_MS + STREAM_SILENT_MS);
		expect(live.snapshot?.player.title).toBe('before teardown');
		expect(live.link).toBe('polling');
		expect(FakeEventSource.made).toEqual([es]);
		expect(polls()).toBe(2);
		expect(vi.getTimerCount()).toBe(0);
	});
});
