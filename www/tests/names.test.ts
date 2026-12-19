// Playlist names are cleaned and checked three times: by PlaylistName::new
// in src/model.rs (the rule), by validName in src/lib/playlists.svelte.ts
// (so the page disables the button instead of drawing a 422), and by
// playlistName in dev/mock.ts (so the mock answers like the server). The
// cases below are one table run against the two TypeScript copies; the first
// block is copied from the Rust test playlist_names_are_cleaned_and_bounded,
// the rest are the places where JavaScript and Rust differ by default.

import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import {
	checkName,
	NAME_MAX,
	nameProblem,
	validName
} from '#lib/playlists.svelte.ts';
import { startMock, type MockServer } from './mock-server';

/** What a name comes to: its cleaned text, or null when it is refused. */
type Outcome = string | null;

interface Case {
	why: string;
	raw: string;
	want: Outcome;
}

const cases: Case[] = [
	// From playlist_names_are_cleaned_and_bounded in src/model.rs.
	{ why: 'trims', raw: '  Road trip  ', want: 'Road trip' },
	{
		why: 'drops controls and U+FFFF in the middle',
		raw: 'a\u{0}b\tc\u{1b}[31m\u{FFFF}',
		want: 'abc[31m'
	},
	{ why: 'trims line breaks', raw: '\n Late \r\n', want: 'Late' },
	{ why: 'refuses the empty string', raw: '', want: null },
	{
		why: 'refuses controls and spaces only',
		raw: ' \t\u{7}\u{7f} ',
		want: null
	},
	{ why: 'takes 200 characters', raw: 'é'.repeat(200), want: 'é'.repeat(200) },
	{ why: 'refuses 201 characters', raw: 'é'.repeat(201), want: null },
	{
		why: 'counts after trimming',
		raw: ' ' + 'x'.repeat(200) + ' ',
		want: 'x'.repeat(200)
	},

	// The drift this file was written for: noncharacters XML forbids.
	{ why: 'refuses U+FFFF alone', raw: '\u{FFFF}', want: null },
	{ why: 'refuses U+FFFE alone', raw: '\u{FFFE}', want: null },
	{ why: 'drops U+FFFE between letters', raw: 'a\u{FFFE}b', want: 'ab' },
	{ why: 'refuses spaces around only U+FFFF', raw: ' \u{FFFF} ', want: null },

	// Cc is U+0000-001F and U+007F-009F, and nothing else.
	{
		why: 'drops C1 controls',
		raw: 'a\u{80}b\u{85}c\u{9f}d',
		want: 'abcd'
	},
	{
		why: 'keeps a no-break space inside and trims it outside',
		raw: '\u{a0}a\u{a0}b\u{a0}',
		want: 'a\u{a0}b'
	},
	{
		why: 'keeps format characters, which are not controls',
		raw: 'a\u{200b}b\u{ad}c',
		want: 'a\u{200b}b\u{ad}c'
	},

	// Rust's trim is White_Space; JavaScript's also trims the byte order mark
	// (U+FEFF), which is not White_Space, so Rust keeps it.
	{
		why: 'keeps a byte order mark at the ends',
		raw: '\u{feff}name\u{feff}',
		want: '\u{feff}name\u{feff}'
	},
	{
		why: 'refuses nothing but wide spaces',
		raw: '\u{3000} \u{2003}',
		want: null
	},
	{
		why: 'trims every White_Space character',
		raw: '\u{1680}\u{2000}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}x\u{3000}\u{205f}\u{202f}\u{2029}\u{2028}\u{200a}\u{2000}\u{1680}',
		want: 'x'
	},
	{
		why: 'does not trim the Mongolian vowel separator',
		raw: '\u{180e}x\u{180e}',
		want: '\u{180e}x\u{180e}'
	},

	// Characters, not UTF-16 units.
	{
		why: 'takes 200 emoji',
		raw: '\u{1f3b5}'.repeat(200),
		want: '\u{1f3b5}'.repeat(200)
	},
	{ why: 'refuses 201 emoji', raw: '\u{1f3b5}'.repeat(201), want: null }
];

describe('the page checks a playlist name as the server does', () => {
	it('allows as many characters as the server does', () => {
		expect(NAME_MAX).toBe(200);
	});

	it('says an empty name is empty, with no message', () => {
		const check = checkName(' \t ');
		expect(check).toEqual({ kind: 'empty' });
		expect(nameProblem(check)).toBeNull();
	});

	it('takes 200 emoji, which are 400 UTF-16 units', () => {
		const raw = '\u{1f3b5}'.repeat(200);
		expect(raw.length).toBe(400);
		expect(checkName(raw)).toEqual({ kind: 'ok', name: raw });
	});

	it('says 201 emoji are too long, with the count and the limit', () => {
		const check = checkName('\u{1f3b5}'.repeat(201));
		expect(check).toEqual({ kind: 'too_long', length: 201, max: 200 });
		expect(nameProblem(check)).toBe('too long: 201 characters, at most 200');
	});

	it('counts what is left after cleaning, not what was typed', () => {
		const check = checkName('  ' + 'x'.repeat(201) + '\u{7}  ');
		expect(check).toEqual({ kind: 'too_long', length: 201, max: 200 });
	});

	for (const c of cases) {
		it(c.why, () => {
			expect(validName(c.raw)).toBe(c.want);
		});
	}
});

// The mock's playlistName is not exported and importing dev/mock.ts starts
// its server, so it is asked the way the page asks it: over HTTP.
describe('the mock server answers a playlist name as the real one does', () => {
	let mock: MockServer;
	let base = '';

	beforeAll(async () => {
		mock = await startMock();
		base = mock.base;
		// Every playlist call is answered 120 ms late by default, which over
		// a table of forty cases is the whole run; the delay is not the point.
		const quick = await fetch(base + '/mock/playlists?delay=0');
		expect(quick.status).toBe(200);
		await quick.arrayBuffer();
	}, 20_000);

	afterAll(async () => {
		await mock?.stop();
	});

	async function created(raw: string): Promise<Outcome> {
		const res = await fetch(base + '/api/playlists', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ name: raw })
		});
		if (res.status === 422) {
			// A 422 for any other reason (a body it could not read) would
			// look like a refused name, so say which refusal it was.
			const { error } = (await res.json()) as { error: string };
			expect(error).toMatch(
				/^(a playlist needs a name|a playlist name is at most 200 characters)$/
			);
			return null;
		}
		expect(res.status).toBe(201);
		return ((await res.json()) as { name: string }).name;
	}

	for (const c of cases) {
		it(c.why, async () => {
			expect(await created(c.raw)).toBe(c.want);
		});
	}
});
