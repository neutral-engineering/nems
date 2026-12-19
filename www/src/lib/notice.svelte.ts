/**
 * The one place a failed action is reported: a line of text in the footer
 * that clears itself. Never an alert — the remote is used one-handed from
 * across the room, and a modal there is worse than the error.
 */

import { assertNever, DeviceChanged, errorMessage } from './api';

const SHOW_MS = 4000;

/**
 * - `error`: something failed.
 * - `info`: nothing is wrong, but the user should know (the device changed
 *   under a tap, so it wasn't sent; dropped files that weren't music).
 */
export type Tone = 'error' | 'info';

export const notice = $state<{ message: string | null; tone: Tone }>({
	message: null,
	tone: 'error'
});

let timer: ReturnType<typeof setTimeout> | undefined;

export function flash(message: string, tone: Tone = 'error') {
	notice.message = message;
	notice.tone = tone;
	clearTimeout(timer);
	timer = setTimeout(() => (notice.message = null), SHOW_MS);
}

/** A failed action, in the tone it deserves. */
export function report(e: unknown) {
	flash(errorMessage(e), e instanceof DeviceChanged ? 'info' : 'error');
}

/** Run an action; report a failure instead of throwing it. */
export async function attempt<T>(work: Promise<T>): Promise<T | undefined> {
	try {
		return await work;
	} catch (e) {
		report(e);
		return undefined;
	}
}

export function toneClass(t: Tone): string {
	switch (t) {
		case 'error':
			return 'error-text';
		case 'info':
			return 'muted';
		default:
			return assertNever(t);
	}
}
