/**
 * Send only the newest value, one request at a time, at most every `gapMs`.
 *
 * For controls that fire continuously (a volume drag): throttling alone still
 * lets two requests race and land out of order, leaving the device on a
 * value the user had already moved past.
 */
export function latestOnly<T>(
	send: (value: T) => Promise<unknown>,
	gapMs: number,
	onIdle?: () => void
) {
	let pending: { value: T } | null = null;
	let busy = false;
	let lastSent = 0;
	let timer: ReturnType<typeof setTimeout> | undefined;

	async function pump() {
		if (busy || timer) return;
		if (!pending) {
			onIdle?.();
			return;
		}
		const wait = lastSent + gapMs - Date.now();
		if (wait > 0) {
			timer = setTimeout(() => {
				timer = undefined;
				pump();
			}, wait);
			return;
		}
		const { value } = pending;
		pending = null;
		busy = true;
		lastSent = Date.now();
		try {
			await send(value);
		} catch {
			// `send` reports its own failures; the pump just keeps going.
		} finally {
			busy = false;
			pump();
		}
	}

	return {
		push(value: T) {
			pending = { value };
			pump();
		},
		/**
		 * Forget what hasn't gone out yet. A request already in flight
		 * still lands (or fails) on its own.
		 */
		clear() {
			pending = null;
			clearTimeout(timer);
			timer = undefined;
		},
		get idle() {
			return !busy && !pending && !timer;
		}
	};
}

/**
 * Make a refresh safe to fire from anywhere, as often as anyone likes: one
 * run at a time, and however many calls arrive while it is in flight become
 * a single run afterwards.
 *
 * Not a plain "share the request in flight": that one may have been answered
 * before whatever prompted the later call happened, so the later callers get
 * a run that started after they asked. Each call's promise settles with the
 * run that covers it.
 */
export function coalesced(run: () => Promise<void>): () => Promise<void> {
	let current: Promise<void> | null = null;
	let next: Promise<void> | null = null;

	function call(): Promise<void> {
		if (!current) {
			current = run().finally(() => {
				current = null;
			});
			return current;
		}
		next ??= current
			.catch(() => {})
			.then(() => {
				next = null;
				return call();
			});
		return next;
	}
	return call;
}

/**
 * Ask for a fresh copy of something on screen whenever the page comes back
 * in view (the tab is raised, the phone wakes), and whenever the caller
 * says it has gone stale (a sheet opening), but never twice within `gapMs`.
 *
 * Focus and visibility both fire on coming back; the gap is what lets one
 * ask cover both. `wanted` is looked at before the gap, and a refusal does
 * not use it up: a closed sheet asks for nothing, and must not make the
 * moment it opens wait.
 *
 * Nothing touches `window` or `document` until `listen`, so one can be
 * built wherever a component's script runs.
 */
export function refreshOnReturn(
	refresh: () => void,
	gapMs: number,
	wanted: () => boolean = () => true
) {
	let lastAsked = -Infinity;

	function ask() {
		if (!wanted()) return;
		const now = Date.now();
		if (now - lastAsked < gapMs) return;
		lastAsked = now;
		refresh();
	}

	return {
		/** Ask now, unless it isn't wanted or it asked less than `gapMs` ago. */
		ask,
		/** Forget the last ask, so the next one goes out at once. */
		reset() {
			lastAsked = -Infinity;
		},
		/**
		 * Ask whenever the page is back in view: on focus, and on becoming
		 * visible (not on becoming hidden). Returns what stops it.
		 */
		listen(): () => void {
			const onBack = () => {
				if (document.visibilityState === 'visible') ask();
			};
			window.addEventListener('focus', onBack);
			document.addEventListener('visibilitychange', onBack);
			return () => {
				window.removeEventListener('focus', onBack);
				document.removeEventListener('visibilitychange', onBack);
			};
		}
	};
}
