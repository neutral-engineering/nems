/**
 * Small pure formatters. The switches are exhaustive over the known names:
 * a new one on the Rust side is a type error here until it has a label.
 */

import {
	assertNever,
	isKnownClass,
	isKnownSource,
	type KnownClass,
	type KnownSource,
	type Quality,
	type SkipReason,
	type Source,
	type Transport,
	type UpnpClass
} from './api';

/** `mm:ss`, or `h:mm:ss` from an hour up. Fixed width, for tabular-nums. */
export function formatDuration(ms: number): string {
	const total = Math.max(0, Math.floor(ms / 1000));
	const h = Math.floor(total / 3600);
	const m = Math.floor((total % 3600) / 60);
	const ss = String(total % 60).padStart(2, '0');
	return h > 0
		? `${h}:${String(m).padStart(2, '0')}:${ss}`
		: `${String(m).padStart(2, '0')}:${ss}`;
}

/** Two digits, for the minute or second after a larger unit. */
function pad2(n: number): string {
	return String(n).padStart(2, '0');
}

/**
 * How long a library plays, to the two largest units that matter:
 * "3d 4h", "5h 12m", "42m", "30s". Rounded down.
 */
export function formatSpan(ms: number): string {
	const total = Math.max(0, Math.floor(ms / 1000));
	const d = Math.floor(total / 86400);
	const h = Math.floor((total % 86400) / 3600);
	const m = Math.floor((total % 3600) / 60);
	if (d > 0) return `${d}d ${h}h`;
	if (h > 0) return `${h}h ${m}m`;
	if (m > 0) return `${m}m`;
	return `${total}s`;
}

/** Time since start: "2d 3h 14m", "5h 02m", "14m 08s", "9s". Fixed-ish width. */
export function formatUptime(seconds: number): string {
	const total = Math.max(0, Math.floor(seconds));
	const d = Math.floor(total / 86400);
	const h = Math.floor((total % 86400) / 3600);
	const m = Math.floor((total % 3600) / 60);
	if (d > 0) return `${d}d ${h}h ${m}m`;
	if (h > 0) return `${h}h ${pad2(m)}m`;
	if (m > 0) return `${m}m ${pad2(total % 60)}s`;
	return `${total}s`;
}

/** CPU time used: "12.4s", "3m 10s", "2h 05m". */
export function formatCpu(seconds: number): string {
	const s = Math.max(0, seconds);
	if (s < 60) return `${Math.floor(s * 10) / 10}s`;
	const total = Math.floor(s);
	const h = Math.floor(total / 3600);
	const m = Math.floor((total % 3600) / 60);
	if (h > 0) return `${h}h ${pad2(m)}m`;
	return `${m}m ${pad2(total % 60)}s`;
}

function knownSourceLabel(s: KnownSource): string {
	switch (s) {
		case 'usb':
			return 'usb';
		case 'spotify':
			return 'spotify';
		case 'airplay':
			return 'airplay';
		case 'dlna':
			return 'dlna';
		case 'network':
			return 'network';
		case 'tidal':
			return 'tidal';
		case 'qobuz':
			return 'qobuz';
		case 'line_in':
			return 'line in';
		case 'bluetooth':
			return 'bluetooth';
		case 'optical':
			return 'optical';
		case 'coaxial':
			return 'coaxial';
		case 'hdmi':
			return 'hdmi';
		case 'usb_dac':
			return 'usb dac';
		case 'idle':
			return 'idle';
		default:
			return assertNever(s);
	}
}

/** Lowercase like the rest of the UI; an unknown mode shows as sent. */
export function sourceLabel(s: Source): string {
	return isKnownSource(s) ? knownSourceLabel(s) : s;
}

/**
 * `n` to one decimal as Rust's `{:.1}` does (src/tui/text.rs): the exact
 * value rounded, and a value exactly between two, which only a multiple of
 * a quarter can be, to the even digit. `toFixed` and `Math.round` both
 * send those up (44.25 would read 44.3 here and 44.2 in the TUI).
 */
function oneDecimal(n: number): string {
	const tie = Number.isInteger(n * 4) && !Number.isInteger(n * 2);
	return tie ? String((Math.round((n * 10) / 2) * 2) / 10) : n.toFixed(1);
}

/** 44100 → "44.1 kHz"; DSD rates read better in MHz. */
function formatRate(hz: number): string {
	const trim = (n: number) =>
		oneDecimal(n).replace(/0+$/, '').replace(/\.$/, '');
	return hz >= 1_000_000
		? `${trim(hz / 1_000_000)} MHz`
		: `${trim(hz / 1000)} kHz`;
}

/** Each known fact on its own, so a narrow screen can wrap between them. */
export function qualityParts(q: Quality | null): string[] {
	if (!q) return [];
	const parts: string[] = [];
	if (q.sample_rate_hz > 0) parts.push(formatRate(q.sample_rate_hz));
	if (q.bit_depth !== null) parts.push(`${q.bit_depth} bit`);
	if (q.bitrate_kbps !== null) parts.push(`${q.bitrate_kbps} kbps`);
	return parts;
}

/** "44.1 kHz · 16 bit · 320 kbps", or null when nothing is known. */
export function formatQuality(q: Quality | null): string | null {
	const parts = qualityParts(q);
	return parts.length ? parts.join(' · ') : null;
}

export function transportLabel(t: Transport): string {
	switch (t) {
		case 'playing':
			return 'playing';
		case 'paused':
			return 'paused';
		case 'stopped':
			return 'stopped';
		case 'loading':
			return 'loading…';
		case 'idle':
			return 'idle';
		case 'unknown':
			return '';
		default:
			return assertNever(t);
	}
}

/** Whether play/pause should offer "pause". */
export function isActive(t: Transport): boolean {
	switch (t) {
		case 'playing':
		case 'loading':
			return true;
		case 'paused':
		case 'stopped':
		case 'idle':
		case 'unknown':
			return false;
		default:
			return assertNever(t);
	}
}

/** Nothing loaded: no track, no input worth naming. */
export function isIdle(t: Transport): boolean {
	switch (t) {
		case 'stopped':
		case 'idle':
		case 'unknown':
			return true;
		case 'playing':
		case 'paused':
		case 'loading':
			return false;
		default:
			return assertNever(t);
	}
}

/** What to call a few of a class: "albums", "tracks", "photos". */
function knownClassPlural(c: KnownClass): string {
	switch (c) {
		case 'album':
			return 'albums';
		case 'artist':
			return 'artists';
		case 'genre':
			return 'genres';
		case 'playlist':
			return 'playlists';
		case 'folder':
			return 'folders';
		case 'track':
		case 'audio':
			return 'tracks';
		case 'video':
			return 'videos';
		case 'image':
			return 'photos';
		default:
			return assertNever(c);
	}
}

export function classPlural(c: UpnpClass, fallback: string): string {
	return isKnownClass(c) ? knownClassPlural(c) : fallback;
}

/** "12 albums", "1 album", "3 folders": singular by dropping the "s". */
export function countOf(n: number, plural: string): string {
	return `${n} ${n === 1 ? plural.replace(/s$/, '') : plural}`;
}

/** 4.2 GB, 143 MB, 12 kB. Decimal, like a transfer rate. */
export function formatBytes(n: number): string {
	if (n >= 1e9) return `${Math.round(n / 1e8) / 10} GB`;
	if (n >= 1e6)
		return `${n >= 1e8 ? Math.round(n / 1e6) : Math.round(n / 1e5) / 10} MB`;
	if (n >= 1e3) return `${Math.round(n / 1e3)} kB`;
	return `${n} B`;
}

/** "3.2 MB/s" */
export function formatRateBps(bytesPerSec: number): string {
	return `${formatBytes(bytesPerSec)}/s`;
}

export function skipReasonLabel(r: SkipReason): string {
	switch (r) {
		case 'unsupported_type':
			return 'unsupported type';
		case 'unsafe_path':
			return 'unsafe path';
		case 'unreadable':
			return 'unreadable';
		case 'too_large':
			return 'too large';
		default:
			return assertNever(r);
	}
}

/**
 * Why an upload failed, in words. The server's own text says what went
 * wrong (too many zip entries, too large unpacked, which content type, the
 * read-only directory), so it is used as is, byte counts made readable.
 * Only the plain size limit gets our wording, which names the limit.
 */
export function uploadErrorMessage(
	status: number,
	serverMessage: string,
	fileBytes: number,
	limitBytes: number | null
): string {
	if (status === 413 && limitBytes !== null && fileBytes > limitBytes) {
		return tooLarge(limitBytes);
	}
	return readableBytes(serverMessage);
}

export function tooLarge(limitBytes: number): string {
	return `too large (limit ${formatBytes(limitBytes)})`;
}

/**
 * "4294967296-byte limit" → "4.3 GB limit", "1500000000 bytes needed,
 * 2000000 free" → "1.5 GB needed, 2 MB free". Counts of anything else
 * (zip entries) are left alone.
 */
export function readableBytes(text: string): string {
	return text
		.replace(/\b(\d{4,})(?:-byte| bytes)\b/g, (_, n: string) =>
			formatBytes(Number(n))
		)
		.replace(
			/\b(\d{4,}) free\b/g,
			(_, n: string) => `${formatBytes(Number(n))} free`
		);
}
