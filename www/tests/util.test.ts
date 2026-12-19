// `latestOnly` carries volume drags (150ms gap) and seeks, `coalesced` the
// device and media-server list refreshes, `refreshOnReturn` the sleevenote and
// playlist sheets' refresh on coming back to the page. What these tests pin is
// what those callers lean on: a stale volume never lands after a newer one, a
// failed request never wedges the control, a refresh asked for mid-flight is
// answered by a run that started after the asking, and coming back asks once
// however many events say so, and nothing once the owner has gone.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { coalesced, latestOnly, refreshOnReturn } from '#lib/util.ts';
import { FakeDocument, FakeWindow } from './fake-browser';

/** A promise the test settles by hand: a request lands when the test says. */
function deferred() {
	let resolve!: () => void;
	let reject!: (reason: unknown) => void;
	const promise = new Promise<void>((res, rej) => {
		resolve = res;
		reject = rej;
	});
	return { promise, resolve, reject };
}

type Deferred = ReturnType<typeof deferred>;

/** Runs every promise callback that is due, without moving the clock. */
const settle = () => vi.advanceTimersByTimeAsync(0);
const advance = (ms: number) => vi.advanceTimersByTimeAsync(ms);

// The gap math reads `Date.now()`, which fake timers move with the clock.
// Pinned, so a run never depends on the wall time it happens to start at.
beforeEach(() => {
	vi.useFakeTimers();
	vi.setSystemTime(new Date('2026-01-01T00:00:00Z'));
});
afterEach(() => {
	vi.useRealTimers();
});

const GAP = 150;

/** A `send` whose requests stay in flight until the test settles them. */
function recorder() {
	const calls: (Deferred & { value: number; at: number })[] = [];
	let inFlight = 0;
	let maxInFlight = 0;
	const send = (value: number) => {
		const call = { ...deferred(), value, at: Date.now() };
		calls.push(call);
		inFlight++;
		maxInFlight = Math.max(maxInFlight, inFlight);
		return call.promise.finally(() => {
			inFlight--;
		});
	};
	return {
		send,
		calls,
		values: () => calls.map((c) => c.value),
		maxInFlight: () => maxInFlight
	};
}

describe('latestOnly', () => {
	it('sends a value pushed while idle at once', () => {
		const r = recorder();
		const q = latestOnly(r.send, GAP);
		q.push(1);
		expect(r.values()).toEqual([1]);
	});

	it('sends only the newest of the values pushed while a send is in flight', async () => {
		const r = recorder();
		const q = latestOnly(r.send, GAP);
		q.push(1);
		q.push(2);
		q.push(3);
		q.push(4);
		r.calls[0].resolve();
		await advance(GAP);
		r.calls[1]?.resolve();
		await advance(10 * GAP);
		expect(r.values()).toEqual([1, 4]);
	});

	it('never has two sends in flight, however long the first one takes', async () => {
		const r = recorder();
		const q = latestOnly(r.send, GAP);
		q.push(1);
		await advance(GAP);
		q.push(2);
		await advance(10 * GAP);
		expect(r.values()).toEqual([1]);
		r.calls[0].resolve();
		await advance(GAP);
		expect(r.values()).toEqual([1, 2]);
		expect(r.maxInFlight()).toBe(1);
	});

	it('waits out the gap from the start of the last send before sending the next', async () => {
		const r = recorder();
		const q = latestOnly(r.send, GAP);
		q.push(1);
		r.calls[0].resolve();
		await settle();
		await advance(50);
		q.push(2);
		await advance(GAP - 50 - 1);
		expect(r.values()).toEqual([1]);
		await advance(1);
		expect(r.values()).toEqual([1, 2]);
		expect(r.calls[1].at - r.calls[0].at).toBe(GAP);
	});

	// The gap runs from the start of a send, not its end: a slow device
	// shouldn't also cost the next value a whole gap on top.
	it('sends the next value as soon as a send slower than the gap lands', async () => {
		const r = recorder();
		const q = latestOnly(r.send, GAP);
		q.push(1);
		await advance(10);
		q.push(2);
		await advance(2 * GAP);
		r.calls[0].resolve();
		await settle();
		expect(r.values()).toEqual([1, 2]);
		expect(r.calls[1].at - r.calls[0].at).toBe(10 + 2 * GAP);
	});

	it('keeps going after a send rejects', async () => {
		const r = recorder();
		const onIdle = vi.fn();
		const q = latestOnly(r.send, GAP, onIdle);
		q.push(1);
		q.push(2);
		r.calls[0].reject(new Error('device went away'));
		await advance(GAP);
		expect(r.values()).toEqual([1, 2]);
		r.calls[1].resolve();
		await settle();
		expect(onIdle).toHaveBeenCalledTimes(1);
		expect(q.idle).toBe(true);
	});

	it('clear drops the queued value, while the send in flight still lands and onIdle follows it', async () => {
		const r = recorder();
		const onIdle = vi.fn();
		const q = latestOnly(r.send, GAP, onIdle);
		q.push(1);
		q.push(2);
		q.clear();
		expect(q.idle).toBe(false);
		expect(onIdle).not.toHaveBeenCalled();
		r.calls[0].resolve();
		await settle();
		expect(onIdle).toHaveBeenCalledTimes(1);
		expect(q.idle).toBe(true);
		await advance(10 * GAP);
		expect(r.values()).toEqual([1]);
	});

	it('clear disarms a value waiting out the gap, and the next push goes out as usual', async () => {
		const r = recorder();
		const onIdle = vi.fn();
		const q = latestOnly(r.send, GAP, onIdle);
		q.push(1);
		r.calls[0].resolve();
		await settle();
		await advance(10);
		q.push(2);
		expect(q.idle).toBe(false);
		q.clear();
		expect(q.idle).toBe(true);
		const idles = onIdle.mock.calls.length;
		// Past the moment the dropped value would have gone out.
		await advance(GAP);
		expect(r.values()).toEqual([1]);
		expect(onIdle).toHaveBeenCalledTimes(idles);
		q.push(3);
		expect(r.values()).toEqual([1, 3]);
	});

	it('is idle only with nothing in flight, nothing queued and no gap to wait out', async () => {
		const r = recorder();
		const q = latestOnly(r.send, GAP);
		expect(q.idle).toBe(true);
		q.push(1);
		expect(q.idle).toBe(false);
		r.calls[0].resolve();
		await settle();
		expect(q.idle).toBe(true);
		await advance(10);
		q.push(2);
		expect(r.values()).toEqual([1]);
		expect(q.idle).toBe(false);
		await advance(GAP);
		expect(r.values()).toEqual([1, 2]);
		expect(q.idle).toBe(false);
		r.calls[1].resolve();
		await settle();
		expect(q.idle).toBe(true);
	});

	it('calls onIdle once the last send lands, not after each send', async () => {
		const r = recorder();
		const onIdle = vi.fn();
		const q = latestOnly(r.send, GAP, onIdle);
		q.push(1);
		q.push(2);
		r.calls[0].resolve();
		await settle();
		expect(onIdle).not.toHaveBeenCalled();
		await advance(GAP);
		r.calls[1].resolve();
		await settle();
		expect(onIdle).toHaveBeenCalledTimes(1);
	});
});

/** A refresh whose runs stay in flight until the test settles them. */
function runner() {
	const runs: Deferred[] = [];
	const run = vi.fn(() => {
		const d = deferred();
		runs.push(d);
		return d.promise;
	});
	return { run, runs };
}

/** Whether a promise has settled yet, either way. */
function watch(p: Promise<unknown>) {
	const seen = { settled: false };
	p.then(
		() => (seen.settled = true),
		() => (seen.settled = true)
	);
	return seen;
}

describe('coalesced', () => {
	it('gives any number of calls made during a run exactly one run after it', async () => {
		const { run, runs } = runner();
		const refresh = coalesced(run);
		const first = refresh();
		const later = [refresh(), refresh(), refresh()];
		expect(run).toHaveBeenCalledTimes(1);
		runs[0].resolve();
		await settle();
		await expect(first).resolves.toBeUndefined();
		expect(run).toHaveBeenCalledTimes(2);
		runs[1].resolve();
		await expect(Promise.all(later)).resolves.toEqual([
			undefined,
			undefined,
			undefined
		]);
		await settle();
		expect(run).toHaveBeenCalledTimes(2);
	});

	it('settles calls made during a run with the run after it, not the one they found in flight', async () => {
		const { run, runs } = runner();
		const refresh = coalesced(run);
		const first = refresh();
		const second = refresh();
		const seen = watch(second);
		runs[0].resolve();
		await settle();
		await expect(first).resolves.toBeUndefined();
		expect(seen.settled).toBe(false);
		runs[1].reject(new Error('second run failed'));
		await expect(second).rejects.toThrow('second run failed');
	});

	it('runs again after a run rejects, for those who called during it and those who call later', async () => {
		const { run, runs } = runner();
		const refresh = coalesced(run);
		const first = refresh();
		const second = refresh();
		runs[0].reject(new Error('first run failed'));
		await expect(first).rejects.toThrow('first run failed');
		await settle();
		expect(run).toHaveBeenCalledTimes(2);
		runs[1].resolve();
		await expect(second).resolves.toBeUndefined();
		const third = refresh();
		expect(run).toHaveBeenCalledTimes(3);
		runs[2].resolve();
		await expect(third).resolves.toBeUndefined();
	});
});

describe('refreshOnReturn', () => {
	const GAP_MS = 1000;

	let win: FakeWindow;
	let doc: FakeDocument;

	beforeEach(() => {
		win = new FakeWindow();
		doc = new FakeDocument();
		vi.stubGlobal('window', win);
		vi.stubGlobal('document', doc);
	});
	afterEach(() => {
		vi.unstubAllGlobals();
	});

	const focus = () => win.dispatchEvent(new Event('focus'));

	it('asks when the window gains focus', () => {
		const refresh = vi.fn();
		refreshOnReturn(refresh, GAP_MS).listen();
		focus();
		expect(refresh).toHaveBeenCalledTimes(1);
	});

	it('asks when the page becomes visible, and not when it becomes hidden', () => {
		const refresh = vi.fn();
		refreshOnReturn(refresh, GAP_MS).listen();
		doc.hide();
		expect(refresh).not.toHaveBeenCalled();
		doc.show();
		expect(refresh).toHaveBeenCalledTimes(1);
	});

	it('does not ask on focus while the page is hidden', () => {
		const refresh = vi.fn();
		refreshOnReturn(refresh, GAP_MS).listen();
		doc.visibilityState = 'hidden';
		focus();
		expect(refresh).not.toHaveBeenCalled();
	});

	it('asks once when focus and visibility both fire on coming back', () => {
		const refresh = vi.fn();
		refreshOnReturn(refresh, GAP_MS).listen();
		doc.show();
		focus();
		expect(refresh).toHaveBeenCalledTimes(1);
	});

	it('asks again once the gap has passed since the last ask, and not before', async () => {
		const refresh = vi.fn();
		refreshOnReturn(refresh, GAP_MS).listen();
		focus();
		await advance(GAP_MS - 1);
		focus();
		expect(refresh).toHaveBeenCalledTimes(1);
		await advance(1);
		focus();
		expect(refresh).toHaveBeenCalledTimes(2);
	});

	it('holds a direct ask to the same gap', async () => {
		const refresh = vi.fn();
		const back = refreshOnReturn(refresh, GAP_MS);
		back.ask();
		back.ask();
		expect(refresh).toHaveBeenCalledTimes(1);
		await advance(GAP_MS);
		back.ask();
		expect(refresh).toHaveBeenCalledTimes(2);
	});

	it('asks at once after a reset, however recently it asked', () => {
		const refresh = vi.fn();
		const back = refreshOnReturn(refresh, GAP_MS);
		back.listen();
		focus();
		back.reset();
		focus();
		expect(refresh).toHaveBeenCalledTimes(2);
		back.reset();
		back.ask();
		expect(refresh).toHaveBeenCalledTimes(3);
	});

	it('asks nothing while it is not wanted, and then does not make the first ask wait', () => {
		const refresh = vi.fn();
		let wanted = false;
		const back = refreshOnReturn(refresh, GAP_MS, () => wanted);
		back.listen();
		focus();
		doc.show();
		back.ask();
		expect(refresh).not.toHaveBeenCalled();
		wanted = true;
		focus();
		expect(refresh).toHaveBeenCalledTimes(1);
	});

	it('asks nothing once stopped, and leaves no listener behind', () => {
		const refresh = vi.fn();
		const stop = refreshOnReturn(refresh, GAP_MS).listen();
		expect(win.listening).toBe(1);
		expect(doc.listening).toBe(1);
		stop();
		focus();
		doc.show();
		expect(refresh).not.toHaveBeenCalled();
		expect(win.listening).toBe(0);
		expect(doc.listening).toBe(0);
	});
});
