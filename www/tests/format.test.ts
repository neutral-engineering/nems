// The web's formatters and the TUI's (src/tui/text.rs) show the same facts the
// same way. The first describe block is the Rust test formats_like_the_web,
// assertion for assertion; the rest are the other text.rs functions that have
// a counterpart in src/lib/format.ts, with the values the Rust code returns.

import { describe, expect, it } from 'vitest';
import {
	classPlural,
	countOf,
	formatDuration,
	isActive,
	isIdle,
	qualityParts,
	sourceLabel,
	transportLabel
} from '#lib/format.ts';
import type { Quality, Transport, UpnpClass } from '#lib/api.ts';

describe('formats_like_the_web in src/tui/text.rs', () => {
	it('writes durations as mm:ss, or h:mm:ss from an hour', () => {
		expect(formatDuration(415_320)).toBe('06:55');
		expect(formatDuration(3_725_000)).toBe('1:02:05');
		expect(formatDuration(0)).toBe('00:00');
	});

	it('lists the known facts of a quality, one by one', () => {
		const q: Quality = {
			sample_rate_hz: 44_100,
			bit_depth: 16,
			bitrate_kbps: 320
		};
		expect(qualityParts(q)).toEqual(['44.1 kHz', '16 bit', '320 kbps']);
		const dsd: Quality = {
			sample_rate_hz: 2_822_400,
			bit_depth: null,
			bitrate_kbps: null
		};
		expect(qualityParts(dsd)).toEqual(['2.8 MHz']);
	});

	it('rounds a sample rate as Rust does, an exact tie to the even digit', () => {
		// Each pair is what `rate()` in src/tui/text.rs printed for it
		// (Rust's `{:.1}`): a tie goes to the even digit, anything else by
		// its exact value, which 44.15 and 22.05 are not what they look like.
		const rust: [number, string][] = [
			[44_250, '44.2 kHz'],
			[44_750, '44.8 kHz'],
			[45_250, '45.2 kHz'],
			[45_750, '45.8 kHz'],
			[44_150, '44.1 kHz'],
			[44_050, '44 kHz'],
			[22_050, '22.1 kHz'],
			[44_349, '44.3 kHz'],
			[44_350, '44.4 kHz'],
			[44_351, '44.4 kHz'],
			[999_950, '1000 kHz'],
			[2_250_000, '2.2 MHz'],
			[2_750_000, '2.8 MHz'],
			[2_850_000, '2.9 MHz'],
			[5_644_800, '5.6 MHz'],
			[48_000, '48 kHz'],
			[11_025, '11 kHz']
		];
		for (const [hz, text] of rust) {
			const q: Quality = {
				sample_rate_hz: hz,
				bit_depth: null,
				bitrate_kbps: null
			};
			expect(qualityParts(q), String(hz)).toEqual([text]);
		}
	});

	it('names sources in lower case, and shows an unknown mode as sent', () => {
		expect(sourceLabel('line_in')).toBe('line in');
		expect(sourceLabel('mode 47')).toBe('mode 47');
	});

	it('counts in the singular only for one', () => {
		expect(countOf(1, 'albums')).toBe('1 album');
		expect(countOf(92, 'albums')).toBe('92 albums');
	});
});

describe('the rest of the text.rs formatters', () => {
	it('names every known source as source_label does', () => {
		const rust: [string, string][] = [
			['usb', 'usb'],
			['spotify', 'spotify'],
			['airplay', 'airplay'],
			['dlna', 'dlna'],
			['network', 'network'],
			['tidal', 'tidal'],
			['qobuz', 'qobuz'],
			['line_in', 'line in'],
			['bluetooth', 'bluetooth'],
			['optical', 'optical'],
			['coaxial', 'coaxial'],
			['hdmi', 'hdmi'],
			['usb_dac', 'usb dac'],
			['idle', 'idle']
		];
		for (const [source, label] of rust) {
			expect(sourceLabel(source), source).toBe(label);
		}
	});

	it('labels every transport as transport_label does', () => {
		const rust: [Transport, string][] = [
			['playing', 'playing'],
			['paused', 'paused'],
			['stopped', 'stopped'],
			['loading', 'loading…'],
			['idle', 'idle'],
			['unknown', '']
		];
		for (const [transport, label] of rust) {
			expect(transportLabel(transport), transport).toBe(label);
		}
	});

	it('offers "pause" only while playing or loading, as is_active does', () => {
		const rust: [Transport, boolean][] = [
			['playing', true],
			['loading', true],
			['paused', false],
			['stopped', false],
			['idle', false],
			['unknown', false]
		];
		for (const [transport, active] of rust) {
			expect(isActive(transport), transport).toBe(active);
		}
	});

	it('calls nothing loaded when stopped, idle or unknown, as is_idle does', () => {
		const rust: [Transport, boolean][] = [
			['stopped', true],
			['idle', true],
			['unknown', true],
			['playing', false],
			['paused', false],
			['loading', false]
		];
		for (const [transport, idle] of rust) {
			expect(isIdle(transport), transport).toBe(idle);
		}
	});

	it('pluralises every class as class_plural does', () => {
		const rust: [UpnpClass, string][] = [
			['album', 'albums'],
			['artist', 'artists'],
			['genre', 'genres'],
			['playlist', 'playlists'],
			['folder', 'folders'],
			['track', 'tracks'],
			['audio', 'tracks'],
			['video', 'videos'],
			['image', 'photos']
		];
		for (const [cls, plural] of rust) {
			expect(classPlural(cls, 'items'), cls).toBe(plural);
		}
	});

	it('leaves an unknown class to the caller, where Rust returns None', () => {
		expect(classPlural('object.container.storageFolder', 'items')).toBe(
			'items'
		);
	});

	it('drops the facts a quality does not have, as quality_parts does', () => {
		expect(
			qualityParts({ sample_rate_hz: 0, bit_depth: null, bitrate_kbps: 128 })
		).toEqual(['128 kbps']);
		expect(
			qualityParts({ sample_rate_hz: 0, bit_depth: null, bitrate_kbps: null })
		).toEqual([]);
		expect(qualityParts(null)).toEqual([]);
	});

	it('trims a whole rate to no decimals, as rate does', () => {
		const rate = (hz: number) =>
			qualityParts({ sample_rate_hz: hz, bit_depth: null, bitrate_kbps: null });
		expect(rate(48_000)).toEqual(['48 kHz']);
		expect(rate(96_000)).toEqual(['96 kHz']);
		expect(rate(88_200)).toEqual(['88.2 kHz']);
		expect(rate(1_000_000)).toEqual(['1 MHz']);
	});

	it('writes durations like duration does at the unit boundaries', () => {
		expect(formatDuration(59_999)).toBe('00:59');
		expect(formatDuration(3_600_000)).toBe('1:00:00');
		expect(formatDuration(100 * 3_600_000)).toBe('100:00:00');
	});
});
