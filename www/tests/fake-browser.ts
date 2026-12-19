/**
 * Just enough browser for `startLive`, every part of it driven by the test:
 * an `EventSource` that does nothing until told, a `document` and `window`
 * that count their listeners, and a `fetch` that is nems's `/api/state`.
 *
 * `AbortSignal.timeout` is replaced too. Node runs it on an internal timer
 * that fake timers never reach, so a poll's time limit would otherwise run on
 * the real clock, long after the test that started it. A real limit's timer
 * is invisible once its request is over; the fake's would still show in
 * `vi.getTimerCount()`, so the request it limits clears it on settling.
 */

import { vi } from 'vitest';
import { assertNever, type Snapshot } from '#lib/api.ts';

/** An `EventSource` that stays connecting until the test says otherwise. */
export class FakeEventSource {
	/** Every one made since `installFakeBrowser`, oldest first. */
	static made: FakeEventSource[] = [];

	readonly url: string;
	/** `Date.now()` when it was made, so when it was asked for. */
	readonly madeAt = Date.now();
	closed = false;
	onopen: ((e: Event) => void) | null = null;
	onmessage: ((e: MessageEvent) => void) | null = null;
	onerror: ((e: Event) => void) | null = null;

	constructor(url: string | URL) {
		this.url = String(url);
		FakeEventSource.made.push(this);
	}

	close(): void {
		this.closed = true;
	}

	/** The response came back 200: the stream is up, with nothing in it yet. */
	open(): void {
		this.firing().onopen?.(new Event('open'));
	}

	/** One `data:` frame carrying `s`, as the server sends every snapshot. */
	frame(s: Snapshot): void {
		this.firing().onmessage?.(
			new MessageEvent('message', { data: JSON.stringify(s) })
		);
	}

	/** The connection failed, or dropped. */
	fail(): void {
		this.firing().onerror?.(new Event('error'));
	}

	/**
	 * A closed `EventSource` fires nothing, so a test driving one has lost
	 * track of which stream is current: say so rather than pretend.
	 */
	private firing(): this {
		if (this.closed) {
			throw new Error(`the EventSource on ${this.url} is closed`);
		}
		return this;
	}
}

/**
 * An `EventTarget` that can say how many listeners it still holds. Like the
 * real one it tells listeners apart by type, callback and capture, so a
 * removal that misses one leaves it counted. A `signal` needs nothing more:
 * Node's `EventTarget` removes on abort by calling `removeEventListener`,
 * which lands here. It refuses `once`, since Node drops such a listener
 * without telling this class: better to say so than to miscount.
 */
class CountingTarget extends EventTarget {
	/** Keyed by type and capture, as the real one tells listeners apart. */
	readonly #held = new Map<string, Set<EventListenerOrEventListenerObject>>();

	override addEventListener(
		type: string,
		listener: EventListenerOrEventListenerObject | null,
		options?: AddEventListenerOptions | boolean
	): void {
		if (typeof options === 'object' && options.once) {
			throw new Error('CountingTarget cannot count a once listener');
		}
		super.addEventListener(type, listener, options);
		const signal = typeof options === 'object' ? options.signal : undefined;
		// The real one ignores a listener whose signal has already aborted.
		if (listener && !signal?.aborted) this.#of(type, options).add(listener);
	}

	override removeEventListener(
		type: string,
		listener: EventListenerOrEventListenerObject | null,
		options?: EventListenerOptions | boolean
	): void {
		super.removeEventListener(type, listener, options);
		if (listener) this.#of(type, options).delete(listener);
	}

	/** Listeners attached and not yet removed, of every type. */
	get listening(): number {
		let n = 0;
		for (const set of this.#held.values()) n += set.size;
		return n;
	}

	#of(
		type: string,
		options: EventListenerOptions | boolean | undefined
	): Set<EventListenerOrEventListenerObject> {
		const capture =
			typeof options === 'boolean' ? options : (options?.capture ?? false);
		const key = `${type} ${capture}`;
		let set = this.#held.get(key);
		if (!set) {
			set = new Set();
			this.#held.set(key, set);
		}
		return set;
	}
}

export class FakeDocument extends CountingTarget {
	visibilityState: DocumentVisibilityState = 'visible';

	/** The tab went to the background, or the phone to sleep. */
	hide(): void {
		this.visibilityState = 'hidden';
		this.dispatchEvent(new Event('visibilitychange'));
	}

	show(): void {
		this.visibilityState = 'visible';
		this.dispatchEvent(new Event('visibilitychange'));
	}
}

export class FakeWindow extends CountingTarget {
	/** The OS says the network is back. */
	online(): void {
		this.dispatchEvent(new Event('online'));
	}
}

/** What `/api/state` does with the next request. */
export type Answering =
	/** Lands at once with `FakeServer.snapshot`. */
	| 'answer'
	/** Fails at once, as `fetch` does when nothing is listening. */
	| 'refuse'
	/** Stays in flight until the test settles it or its signal aborts. */
	| 'hold';

export interface StatePoll {
	/** `Date.now()` when it was asked for. */
	readonly at: number;
	answer(s: Snapshot): void;
	fail(): void;
}

/** nems, as far as `/api/state` goes. */
export class FakeServer {
	answering: Answering = 'answer';
	snapshot: Snapshot;
	/** Every `/api/state` asked for, oldest first. */
	readonly polls: StatePoll[] = [];
	/** Anything else asked for. `startLive` should ask nothing else. */
	readonly unexpected: string[] = [];

	constructor(snapshot: Snapshot) {
		this.snapshot = snapshot;
	}

	readonly fetch = (
		input: RequestInfo | URL,
		init?: RequestInit
	): Promise<Response> => {
		const asked = `${init?.method ?? 'GET'} ${String(input)}`;
		if (asked !== 'GET /api/state') {
			this.unexpected.push(asked);
			return Promise.reject(new TypeError(`not served: ${asked}`));
		}
		const signal = init?.signal;
		// As real `fetch` does: a signal aborted already sends nothing.
		if (signal?.aborted) return Promise.reject(signal.reason);
		return new Promise<Response>((resolve, reject) => {
			let settled = false;
			// As real `fetch` does: an abort rejects with the signal's reason,
			// and one after the answer changes nothing.
			const onAbort = () => {
				settle();
				reject(signal?.reason);
			};
			// The test settling a request twice has lost track of it.
			const settle = () => {
				if (settled) throw new Error('this /api/state has already settled');
				settled = true;
				signal?.removeEventListener('abort', onAbort);
				if (signal) clearTimeout(timeLimits.get(signal));
			};
			const answer = (s: Snapshot) => {
				settle();
				resolve(
					new Response(JSON.stringify(s), {
						headers: { 'content-type': 'application/json' }
					})
				);
			};
			const fail = () => {
				settle();
				reject(new TypeError('Failed to fetch'));
			};
			this.polls.push({ at: Date.now(), answer, fail });
			signal?.addEventListener('abort', onAbort);
			switch (this.answering) {
				case 'answer':
					answer(this.snapshot);
					break;
				case 'refuse':
					fail();
					break;
				case 'hold':
					break;
				default:
					assertNever(this.answering);
			}
		});
	};
}

/**
 * The timer behind each faked `AbortSignal.timeout`. Every poll is given a
 * signal of its own, so the request it limits may clear it.
 */
const timeLimits = new WeakMap<AbortSignal, ReturnType<typeof setTimeout>>();

export interface FakeBrowser {
	server: FakeServer;
	document: FakeDocument;
	window: FakeWindow;
}

/**
 * Puts the fakes in place of the real globals. Call after
 * `vi.useFakeTimers()`; `vi.unstubAllGlobals()` and `vi.restoreAllMocks()`
 * take them away again.
 */
export function installFakeBrowser(snapshot: Snapshot): FakeBrowser {
	FakeEventSource.made = [];
	const browser: FakeBrowser = {
		server: new FakeServer(snapshot),
		document: new FakeDocument(),
		window: new FakeWindow()
	};
	vi.stubGlobal('EventSource', FakeEventSource);
	vi.stubGlobal('fetch', browser.server.fetch);
	vi.stubGlobal('document', browser.document);
	vi.stubGlobal('window', browser.window);
	vi.spyOn(AbortSignal, 'timeout').mockImplementation((ms: number) => {
		const controller = new AbortController();
		const timer = setTimeout(
			() =>
				controller.abort(
					new DOMException('The operation timed out.', 'TimeoutError')
				),
			ms
		);
		timeLimits.set(controller.signal, timer);
		return controller.signal;
	});
	return browser;
}

/** Where a `FakeXhr` is: only one sent and not yet done can be aborted. */
type XhrState = 'unsent' | 'sent' | 'done';

/**
 * An `XMLHttpRequest` that sends nothing: it records what `uploadFile` asked
 * for and fires the events the test tells it to, as a browser would.
 */
export class FakeXhr {
	/** Every one made since `installFakeXhr`, oldest first. */
	static made: FakeXhr[] = [];

	method = '';
	url = '';
	/**
	 * Case-insensitive, and a repeated name joins its values, as on the real
	 * one.
	 */
	readonly headers = new Headers();
	body: unknown = undefined;
	/** `abort()` was called, whether or not it fired `abort`. */
	aborted = false;
	state: XhrState = 'unsent';
	status = 0;
	responseText = '';
	readonly upload: {
		onprogress: ((e: ProgressEvent) => void) | null;
		onload: ((e: Event) => void) | null;
	} = { onprogress: null, onload: null };
	onload: ((e: Event) => void) | null = null;
	onerror: ((e: Event) => void) | null = null;
	onabort: ((e: Event) => void) | null = null;

	constructor() {
		FakeXhr.made.push(this);
	}

	open(method: string, url: string): void {
		this.method = method;
		this.url = url;
	}

	setRequestHeader(name: string, value: string): void {
		this.headers.append(name, value);
	}

	send(body: unknown): void {
		this.body = body;
		this.state = 'sent';
	}

	/**
	 * As the real one: aborting a request in flight fires `abort`; aborting
	 * one not yet sent, or already answered or failed, fires nothing.
	 */
	abort(): void {
		this.aborted = true;
		switch (this.state) {
			case 'unsent':
			case 'done':
				return;
			case 'sent':
				this.state = 'done';
				this.onabort?.(new Event('abort'));
				return;
			default:
				assertNever(this.state);
		}
	}

	/** `loaded` of `total` bytes are out; `total` is 0 when not computable. */
	progress(loaded: number, total: number): void {
		this.upload.onprogress?.({
			lengthComputable: total > 0,
			loaded,
			total
		} as ProgressEvent);
	}

	/** Every byte is out. */
	sent(): void {
		this.upload.onload?.(new Event('load'));
	}

	/** The server answered. */
	respond(status: number, text: string): void {
		this.state = 'done';
		this.status = status;
		this.responseText = text;
		this.onload?.(new Event('load'));
	}

	/** The connection broke. */
	fail(): void {
		this.state = 'done';
		this.onerror?.(new Event('error'));
	}
}

export function installFakeXhr(): void {
	FakeXhr.made = [];
	vi.stubGlobal('XMLHttpRequest', FakeXhr);
}
