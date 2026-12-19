/**
 * Live player state: one `Snapshot` at a time, from `GET /api/events` (SSE),
 * with `GET /api/state` polling to cover whenever the stream is down.
 *
 * We drive reconnection ourselves instead of leaving it to `EventSource`: the
 * browser retries a dead server every ~3s forever, and gives up for good the
 * first time it gets a non-200 — neither is what a remote left open on a
 * phone wants. On any stream error, or a silence no live stream keeps, we
 * close it, poll every 2s so the page keeps moving, and retry the stream with
 * exponential backoff. Only a frame proves a stream: until one arrives,
 * polls carry the page however the stream looks, since a proxy can answer
 * 200 and then hold everything back.
 */

import {
	api,
	connectedDevice,
	type DeviceInfo,
	type PlayerState,
	type Snapshot
} from './api';
import { coalesced } from './util';

/**
 * - `connecting`: nothing heard yet.
 * - `live`: the event stream is up.
 * - `polling`: the stream is down (failed, or gone silent) but
 *   `/api/state` answers.
 * - `down`: neither has answered for a while — nems itself is unreachable.
 */
export type Link = 'connecting' | 'live' | 'polling' | 'down';

class Live {
	/** Replaced wholesale on every update, so `$state.raw`: no deep proxy. */
	snapshot = $state.raw<Snapshot | null>(null);
	/** `performance.now()` when `snapshot` arrived; interpolation starts here. */
	at = $state.raw(0);
	link = $state<Link>('connecting');
	/**
	 * Every WiiM discovery has seen. The header switches between them; the
	 * library names each WiiM's media server after its device.
	 */
	devices = $state.raw<DeviceInfo[]>([]);

	/** Fire at will: calls made while one is in flight share one more. */
	refreshDevices = coalesced(async () => {
		try {
			this.devices = await api.devices();
		} catch {
			// Keep the last list; the header still shows the snapshot's device.
		}
	});

	/** The WiiM we're attached to, connected or lost. */
	get device(): DeviceInfo | null {
		return this.snapshot ? connectedDevice(this.snapshot.connection) : null;
	}

	/**
	 * The address of the WiiM on screen: what every command and play names,
	 * so nems refuses one meant for a device that has since been switched
	 * away from. A string, so an effect keyed on it runs on a change of
	 * device rather than on every snapshot.
	 */
	get host(): string | null {
		return this.device?.host ?? null;
	}

	/**
	 * Discovery's change counter (see `Snapshot.discovery`). A number, so an
	 * effect keyed on it runs when discovery has news rather than on every
	 * snapshot. It restarts with nems, so compare for change, not for order.
	 */
	get discovery(): number | null {
		return this.snapshot?.discovery ?? null;
	}

	/** `player` describes a real device (live, or last-known while lost). */
	get hasPlayer(): boolean {
		return (
			this.link !== 'down' &&
			!!this.snapshot &&
			this.snapshot.connection.state !== 'searching'
		);
	}

	/** Controls make sense: we can reach nems and nems can reach a device. */
	get usable(): boolean {
		return (
			this.link !== 'down' && this.snapshot?.connection.state === 'connected'
		);
	}

	/** Where playback is now, between server updates. */
	position(now = performance.now()): number {
		const p = this.snapshot?.player;
		if (!p) return 0;
		// Lost, the last-known position is all there is; don't invent progress.
		if (p.transport !== 'playing' || !this.usable) return p.position_ms;
		const pos = p.position_ms + (now - this.at);
		return p.duration_ms > 0 ? Math.min(pos, p.duration_ms) : pos;
	}

	/**
	 * An optimistic local edit, shown until the next server snapshot replaces
	 * it. Position is pinned to "now" first so pausing freezes the bar where it
	 * visibly was, not where the last snapshot said.
	 */
	patch(player: Partial<PlayerState>) {
		const s = this.snapshot;
		if (!s) return;
		const now = performance.now();
		this.snapshot = {
			...s,
			player: { ...s.player, position_ms: this.position(now), ...player }
		};
		this.at = now;
	}

	/**
	 * `patch`, then run `work`; if it fails and nothing newer has arrived from
	 * the server meanwhile, put the old state back. While paused the server
	 * only speaks on change, so a failed guess would otherwise stick.
	 */
	async optimistic(player: Partial<PlayerState>, work: () => Promise<unknown>) {
		const before = this.snapshot;
		const beforeAt = this.at;
		this.patch(player);
		const guessed = this.snapshot;
		try {
			await work();
		} catch (e) {
			if (this.snapshot === guessed) {
				this.snapshot = before;
				this.at = beforeAt;
			}
			throw e;
		}
	}
}

export const live = new Live();

/** How often to ask `/api/state` while the stream is down. */
export const POLL_MS = 2000;
/** A poll unanswered this long is a dead request, not a slow one. */
export const POLL_TIMEOUT_MS = 4000;
export const RETRY_MIN_MS = 1000;
export const RETRY_MAX_MS = 30_000;
/** Silence this long after a failure before calling the link down. */
export const DOWN_AFTER_MS = 4000;
/** How often the watchdog checks the stream for silence. */
export const WATCHDOG_MS = 2500;
/** Playing, the server speaks every ~1s; this much silence is a dead stream. */
export const STALE_PLAYING_MS = 5000;
/**
 * Otherwise the server repeats the snapshot after this long with nothing new:
 * its `:` keep-alives are comments, which `EventSource` never surfaces, so
 * the resend is the only sign of life a quiet stream gives. Mirrors
 * `SSE_IDLE_RESEND` in `src/server.rs`; change the two together.
 */
export const SSE_IDLE_RESEND_MS = 15_000;
/**
 * No frame for this long and the stream is dead. The 5s margin over the
 * resend absorbs a frame held up by a slow network or a busy server. Erring
 * long costs little, since a dead stream is still found within 22.5s (this
 * plus a watchdog tick), while erring short would tear down a healthy stream
 * on every late resend.
 */
export const STREAM_SILENT_MS = SSE_IDLE_RESEND_MS + 5000;
/** Back from the background after this long: assume the socket did not survive. */
export const WAKE_MS = 5000;

/** Start following the server. Returns a teardown. */
export function startLive(): () => void {
	let source: EventSource | null = null;
	let retryDelay = RETRY_MIN_MS;
	let retryTimer: ReturnType<typeof setTimeout> | undefined;
	let pollTimer: ReturnType<typeof setInterval> | undefined;
	let downTimer: ReturnType<typeof setTimeout> | undefined;
	/**
	 * When `source` last sent a frame, or was asked for. Polls don't move it:
	 * they answer for nems, not for the stream.
	 */
	let lastFrame = 0;
	let hiddenAt = 0;
	/** Stream frames so far; a poll answer older than the newest is dropped. */
	let frames = 0;
	/**
	 * The last snapshot the server sent, by either path, before any optimistic
	 * edit the page laid over it: the watchdog times the stream by what the
	 * server last said, and a Play pressed but not yet answered has not
	 * quickened the stream.
	 */
	let said: Snapshot | null = null;
	let asking: Promise<void> | null = null;
	let stopped = false;

	function accept(s: Snapshot, via: 'stream' | 'poll') {
		if (stopped) return;
		said = s;
		live.snapshot = s;
		live.at = performance.now();
		clearTimeout(downTimer);
		downTimer = undefined;
		if (via === 'stream') {
			frames++;
			lastFrame = Date.now();
			live.link = 'live';
			// The stream has proved itself, and its first frame is the current
			// snapshot, so polls have nothing left to catch up on.
			retryDelay = RETRY_MIN_MS;
			stopPolling();
		} else if (live.link !== 'live') live.link = 'polling';
	}

	/** Any answer before DOWN_AFTER_MS cancels this; see `accept`. */
	function trouble() {
		if (stopped || downTimer) return;
		downTimer = setTimeout(() => {
			downTimer = undefined;
			live.link = 'down';
		}, DOWN_AFTER_MS);
	}

	/**
	 * One `/api/state` at a time, given up on after POLL_TIMEOUT_MS: a
	 * request stuck on a dead socket would otherwise stack another behind it
	 * every POLL_MS.
	 */
	function poll(): Promise<void> {
		asking ??= (async () => {
			const seen = frames;
			try {
				const s = await api.state(AbortSignal.timeout(POLL_TIMEOUT_MS));
				// A stream frame that landed meanwhile is newer than this.
				if (frames === seen) accept(s, 'poll');
			} catch {
				// And newer than this failure: nems has spoken since it was asked.
				if (frames === seen) trouble();
			} finally {
				asking = null;
			}
		})();
		return asking;
	}

	function startPolling() {
		if (pollTimer) return;
		poll();
		pollTimer = setInterval(poll, POLL_MS);
	}

	function stopPolling() {
		clearInterval(pollTimer);
		pollTimer = undefined;
	}

	function onEvent(e: MessageEvent) {
		let s: Snapshot;
		try {
			s = JSON.parse(e.data) as Snapshot;
		} catch {
			return;
		}
		accept(s, 'stream');
	}

	/**
	 * The stream failed, or went silent: poll so the page keeps moving, and
	 * try it again after the backoff.
	 */
	function dropStream() {
		source?.close();
		source = null;
		if (live.link === 'live') live.link = 'polling';
		trouble();
		startPolling();
		retryTimer = setTimeout(connect, retryDelay);
		retryDelay = Math.min(retryDelay * 2, RETRY_MAX_MS);
	}

	function connect() {
		clearTimeout(retryTimer);
		retryTimer = undefined;
		source?.close();
		// Polls carry the page until the new stream's first frame stops them.
		startPolling();
		// A new stream gets the whole deadline to send its first frame.
		lastFrame = Date.now();

		let es: EventSource;
		try {
			es = new EventSource(api.eventsUrl);
		} catch {
			// A stream that cannot be made has failed: back off and try again.
			dropStream();
			return;
		}
		source = es;
		es.onmessage = onEvent;
		es.onerror = () => {
			if (source === es) dropStream();
		};
	}

	// A half-open socket (phone slept, wifi hopped, a proxy holding on to a
	// dead upstream) never errors; it just goes quiet. So it is judged by its
	// own frames alone: a poll answering says nems is up, not the stream.
	const watchdog = setInterval(() => {
		if (!source) return;
		const p = said?.player;
		// Only a track with a length ticks; an input "plays" in silence.
		const ticking = p?.transport === 'playing' && p.duration_ms > 0;
		const deadline = ticking ? STALE_PLAYING_MS : STREAM_SILENT_MS;
		if (Date.now() - lastFrame > deadline) dropStream();
	}, WATCHDOG_MS);

	function onVisibility() {
		if (document.visibilityState === 'hidden') {
			hiddenAt = Date.now();
			return;
		}
		if (hiddenAt && Date.now() - hiddenAt > WAKE_MS) {
			poll();
			connect();
		}
		hiddenAt = 0;
	}

	function onOnline() {
		poll();
		connect();
	}

	poll();
	connect();
	document.addEventListener('visibilitychange', onVisibility);
	window.addEventListener('online', onOnline);

	// Final: `stopped` keeps a poll still in flight from touching `live`.
	return () => {
		stopped = true;
		document.removeEventListener('visibilitychange', onVisibility);
		window.removeEventListener('online', onOnline);
		clearInterval(watchdog);
		clearTimeout(retryTimer);
		clearTimeout(downTimer);
		stopPolling();
		source?.close();
		source = null;
	};
}
