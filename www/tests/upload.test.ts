// What the page offers to send: UPLOAD_ACCEPT and uploadable in
// src/lib/api.ts mirror AudioFormat::from_ext in src/library.rs, and a file
// the page lets through that the server would refuse only comes back 415.

import { describe, expect, it } from 'vitest';
import {
	UPLOAD_ACCEPT,
	extension,
	isZip,
	uploadContentType,
	uploadable
} from '#lib/api.ts';

/**
 * Every extension AudioFormat::from_ext in src/library.rs knows (it matches
 * in ASCII lower case): flac; mp3; m4a and alac; aac; ogg and oga; opus; wav;
 * aif, aiff and aifc. Change this list with that match, and with
 * AUDIO_EXTENSIONS in api.ts.
 */
const RUST_AUDIO_EXTENSIONS = [
	'flac',
	'mp3',
	'm4a',
	'alac',
	'aac',
	'ogg',
	'oga',
	'opus',
	'wav',
	'aif',
	'aiff',
	'aifc'
];

/** A file as the browser's picker or a drop hands it over. */
const file = (name: string, type = '') => new File([], name, { type });

describe('the extensions the page sends are the ones the server indexes', () => {
	it('offers exactly the extensions of AudioFormat::from_ext, and zips', () => {
		const offered = UPLOAD_ACCEPT.split(',')
			.filter((entry) => entry.startsWith('.'))
			.map((entry) => entry.slice(1));
		expect([...offered].sort()).toEqual(
			[...RUST_AUDIO_EXTENSIONS, 'zip'].sort()
		);
	});

	it('also offers any audio type, for the pickers that know one', () => {
		expect(UPLOAD_ACCEPT.split(',')).toContain('audio/*');
	});

	for (const ext of RUST_AUDIO_EXTENSIONS) {
		it('lets a .' + ext + ' file through', () => {
			expect(uploadable(file('song.' + ext))).toBe(true);
		});
	}

	it('refuses the formats the server does not index', () => {
		for (const ext of ['wma', 'ape', 'wv', 'dsf', 'dff', 'mp2', 'mid']) {
			expect(uploadable(file('song.' + ext)), ext).toBe(false);
		}
	});
});

describe('uploadable', () => {
	it('ignores the case of the extension, as the server does', () => {
		expect(uploadable(file('SONG.FLAC'))).toBe(true);
		expect(uploadable(file('Album.Zip'))).toBe(true);
	});

	it('takes a zip by name or by either type browsers give one', () => {
		expect(uploadable(file('album.zip'))).toBe(true);
		expect(uploadable(file('album', 'application/zip'))).toBe(true);
		expect(uploadable(file('album', 'application/x-zip-compressed'))).toBe(
			true
		);
	});

	it('goes by the last extension only', () => {
		expect(uploadable(file('mix.tar.zip'))).toBe(true);
		expect(uploadable(file('song.flac.txt'))).toBe(false);
		expect(uploadable(file('a.b.c.mp3'))).toBe(true);
	});

	it('refuses a name without an extension', () => {
		expect(uploadable(file('README'))).toBe(false);
		expect(uploadable(file('flac'))).toBe(false);
		expect(uploadable(file('song.'))).toBe(false);
	});

	it('refuses covers and notes, which would only come back 415', () => {
		expect(uploadable(file('cover.jpg', 'image/jpeg'))).toBe(false);
		expect(uploadable(file('notes.txt', 'text/plain'))).toBe(false);
	});

	it('takes any audio type, even under an extension it does not know', () => {
		// The server sniffs the content first, so a mislabelled file can still
		// be music: the page promises only that it is worth sending.
		expect(uploadable(file('track.xyz', 'audio/x-whatever'))).toBe(true);
		expect(uploadable(file('track', 'audio/mpeg'))).toBe(true);
	});

	it('lets a known extension through whatever type the browser guessed', () => {
		expect(uploadable(file('song.flac', 'application/octet-stream'))).toBe(
			true
		);
		expect(uploadable(file('song.flac', 'image/jpeg'))).toBe(true);
	});

	it('does not take a type that merely mentions audio', () => {
		expect(uploadable(file('x.xyz', 'application/audio'))).toBe(false);
		expect(uploadable(file('x.xyz', 'video/mp4'))).toBe(false);
	});

	it('refuses a dotfile named like an extension, as the server does', () => {
		expect(uploadable(file('.flac'))).toBe(false);
		expect(uploadable(file('.zip'))).toBe(false);
	});
});

// One reading of a name for all three: a file `uploadable` refuses as a zip
// must not be sent as one.
describe('isZip and uploadContentType', () => {
	it('know a zip by its extension, whatever the case', () => {
		expect(isZip(file('album.zip'))).toBe(true);
		expect(isZip(file('Album.ZIP'))).toBe(true);
		expect(isZip(file('mix.tar.zip'))).toBe(true);
		expect(uploadContentType(file('Album.ZIP'))).toBe('application/zip');
	});

	it('know a zip with no extension by the type the browser gave it', () => {
		for (const type of ['application/zip', 'application/x-zip-compressed']) {
			const f = file('album', type);
			expect(uploadable(f), type).toBe(true);
			expect(isZip(f), type).toBe(true);
			expect(uploadContentType(f), type).toBe('application/zip');
		}
	});

	it('agree with uploadable: whatever is a zip by type is let through', () => {
		for (const name of ['album', '.zip', 'x.bin']) {
			const f = file(name, 'application/zip');
			expect(isZip(f), name).toBe(uploadable(f));
		}
	});

	it('take a dotfile, a bare word or a longer name for no zip', () => {
		for (const name of ['.zip', 'zip', 'album.zip.part', 'album.zip.']) {
			expect(isZip(file(name)), name).toBe(false);
			expect(uploadContentType(file(name)), name).toBe(
				'application/octet-stream'
			);
		}
	});

	it('send audio with its own type, and anything else as bytes', () => {
		expect(uploadContentType(file('a.flac', 'audio/flac'))).toBe('audio/flac');
		expect(uploadContentType(file('a.flac'))).toBe('application/octet-stream');
		expect(uploadContentType(file('a.flac', 'text/plain'))).toBe(
			'application/octet-stream'
		);
	});
});

// The cases of the unit test in src/library.rs (`formats_by_extension`), plus
// the edges of its rule: split at the last dot, with a stem and an ext.
describe('extension', () => {
	it('is what follows the last dot', () => {
		expect(extension('a.b.flac')).toBe('flac');
		expect(extension('01 Song.FLAC')).toBe('flac');
		expect(extension('..flac')).toBe('flac');
	});

	it('is none for a dotfile, a trailing dot or no dot', () => {
		expect(extension('.hidden')).toBeUndefined();
		expect(extension('.flac')).toBeUndefined();
		expect(extension('song.')).toBeUndefined();
		expect(extension('README')).toBeUndefined();
		expect(extension('')).toBeUndefined();
	});

	it('lowers ASCII only, as AudioFormat::from_ext matches', () => {
		// The Kelvin sign lowercases to "k" in Unicode but not in ASCII.
		const kelvin = String.fromCodePoint(0x212a);
		expect(extension('x.' + kelvin)).toBe(kelvin);
	});
});
