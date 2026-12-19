// Dev-only mock of the nems HTTP API so the web UI can be exercised without
// the Rust backend. Only node: builtins on purpose: it must run offline.
//   node dev/mock.ts   (node 22.18+ strips TypeScript types natively, so
//   only erasable syntax: no enums, namespaces or parameter properties)
//   NEMS_MOCK_PORT=7374 node dev/mock.ts   (default 7373)
//
// Knobs, for the cases a real backend only shows on a bad day:
//   /mock/disconnect, /mock/connect, /mock/lost   the device's connection
//   /mock/library?mode=ok|none|readonly           no library (404s), or one
//                                                 nems can't write to (503)
//   /mock/library?free=2G&limit=500M              free space (507), max upload
//   /mock/library?early=drain|close               an early refusal (403, 413,
//       415, 503, 507) after reading the whole body, or with a hang-up
//       mid-send, which browsers report as a network error
//   /mock/playlists?reset=1&delay=1500            playlists back to the seed;
//       every playlist call answered this many ms late (default 120)
//   /mock/playlists?drop=<entry>                  that row's file "leaves the
//       library" (it stays listed, `available: false`)
//   /mock/sleevenote?mode=on|off                  sleevenote routes on (default)
//       or off (404, like NEMS_SLEEVENOTE unset/false)
// Upload filenames that misbehave: "empty" (422 with `skipped`), "badzip"
// (422), "entries" / "bomb" (413 after the body), "dupe" (409; a loose
// "Artist - Album - 01 Title.flac" conflicts on the track), "multi" (a zip
// of two albums), "skips" (a long `skipped` list). A zip that went in is
// remembered by its fingerprint, as the real thing does: pick the same file
// again and the page is told so before it sends it.
import { createHash } from 'node:crypto';
import { createServer } from 'node:http';
import type { IncomingMessage, ServerResponse } from 'node:http';
import { Readable } from 'node:stream';
// Type-only, so stripped with the rest: nothing but node: builtins at runtime.
import type {
	AddedAlbum,
	BrowseEntry,
	Command,
	Connection,
	DeviceInfo,
	ErrorBody,
	ImportStatus,
	ImportedZip,
	MediaServer,
	PlayerState,
	Preset,
	Quality,
	QueueInfo,
	ServerInfo,
	Skipped,
	SleevenoteDiscovered,
	SleevenotePaired,
	SleevenoteProgress,
	SleevenoteStatus,
	SleevenoteSummary,
	SleevenoteSyncState,
	Snapshot,
	UploadResult,
	UpnpClass,
	VersionInfo
} from '../src/lib/api.gen.ts';

// Not imported from src: the mock stays self-contained. Keep in step with
// `APP_NAME` in src/lib/app.ts.
const APP_NAME = 'nems';

type ContainerEntry = Extract<BrowseEntry, { kind: 'container' }>;
type ItemEntry = Extract<BrowseEntry, { kind: 'item' }>;

class HttpError extends Error {
	status: number;
	constructor(status: number, message: string) {
		super(message);
		this.status = status;
	}
}

function readPort(): number {
	const n = Number(process.env.NEMS_MOCK_PORT);
	return Number.isInteger(n) && n > 0 && n < 65536 ? n : 7373;
}

const PORT = readPort();
const BASE = `http://127.0.0.1:${PORT}`;
const HOME_NAS = 'uuid:4d696e69-444c-164e-9d41-001132abcdef';
const MINI = 'uuid:0000-mini';
const LOCAL = `uuid:${APP_NAME}-local-mock`;
const C_ALBUM = 'album';
const C_ARTIST = 'artist';
const C_GENRE = 'genre';
const C_FOLDER = 'folder';
const C_PLAYLIST = 'playlist';
const C_TRACK = 'track';
const C_IMAGE = 'image';
const C_VIDEO = 'video';

// ---------------------------------------------------------------- helpers

function hash(n: number): number {
	let x = Math.imul(n ^ 0x9e3779b9, 0x85ebca6b);
	x ^= x >>> 13;
	x = Math.imul(x, 0xc2b2ae35);
	x ^= x >>> 16;
	return x >>> 0;
}

function hashStr(s: string): number {
	let h = 7;
	for (let i = 0; i < s.length; i++) h = Math.imul(h, 31) + s.charCodeAt(i);
	return hash(h);
}

function sleep(ms: number): Promise<void> {
	return new Promise((r) => setTimeout(r, ms));
}

const JSON_HEADERS = {
	'content-type': 'application/json',
	'access-control-allow-origin': '*'
};

function json(body: unknown, status = 200): Response {
	return new Response(JSON.stringify(body), { status, headers: JSON_HEADERS });
}

function noContent(): Response {
	return new Response(null, {
		status: 204,
		headers: { 'access-control-allow-origin': '*' }
	});
}

// ---------------------------------------------------------------- library

const ADJ = [
	'Silent',
	'Golden',
	'Hollow',
	'Electric',
	'Paper',
	'Velvet',
	'Distant',
	'Burning',
	'Frozen',
	'Gentle',
	'Broken',
	'Neon',
	'Slow',
	'Hidden',
	'Pale'
];
const NOUN = [
	'Harbour',
	'Machine',
	'Garden',
	'Signal',
	'Weather',
	'Mirror',
	'Engine',
	'Orchard',
	'Letter',
	'Satellite',
	'River',
	'Lantern',
	'Window',
	'Static',
	'Horizon',
	'Carousel',
	'Monsoon',
	'Compass'
];
const ARTISTS = ['Björk', '坂本龍一', 'Sigur Rós', 'Boards of Canada'];
const EXTRA_ARTISTS = [
	'Aphex Twin',
	'Nils Frahm',
	'Mr. Scruff',
	'Ólafur Arnalds'
];

interface Album {
	title: string;
	artist: string;
}

// Album i belongs to artist i % 4.
const ALBUMS: Album[] = [
	['Homogenic', 0],
	['async', 1],
	['Ágætis byrjun', 2],
	['Music Has the Right to Children', 3],
	['Vespertine', 0],
	['Thousand Knives', 1],
	['( )', 2],
	['Geogaddi', 3],
	['Debut', 0],
	['B-2 Unit', 1],
	['Takk...', 2],
	['The Campfire Headphase', 3]
].map(([title, a]) => ({
	title: title as string,
	artist: ARTISTS[a as number]
}));

const LONG_TITLE =
	'An Unreasonably Long Track Title Intended to Exercise Wrapping and ' +
	'Truncation in the Browse List and the Now Playing Header (Part II)';

function trackTitle(seed: number): string {
	const h = hash(seed);
	return `${ADJ[h % ADJ.length]} ${NOUN[(h >>> 8) % NOUN.length]}`;
}

function albumTrackCount(i: number): number {
	return 6 + ((i * 5) % 9);
}

function albumArt(i: number): string | null {
	if (i === 3 || i === 8) return null;
	if (i === 5) return `${BASE}/mock/art/missing.png`;
	return `${BASE}/mock/art/${i}.svg`;
}

interface EntryOpts {
	artist?: string | null;
	album?: string | null;
	art_url?: string | null;
	duration_ms?: number | null;
	child_count?: number | null;
	playable?: boolean;
}

function entry(
	id: string,
	parent: string,
	kind: 'container',
	title: string,
	cls: UpnpClass,
	o?: EntryOpts
): ContainerEntry;
function entry(
	id: string,
	parent: string,
	kind: 'item',
	title: string,
	cls: UpnpClass,
	o?: EntryOpts
): ItemEntry;
function entry(
	id: string,
	parent: string,
	kind: BrowseEntry['kind'],
	title: string,
	cls: UpnpClass,
	o: EntryOpts = {}
): BrowseEntry {
	if (kind === 'container') {
		return {
			kind,
			id,
			parent_id: parent,
			title,
			artist: o.artist ?? null,
			art_url: o.art_url ?? null,
			child_count: o.child_count ?? null,
			class: cls
		};
	}
	return {
		kind,
		id,
		parent_id: parent,
		title,
		artist: o.artist ?? null,
		album: o.album ?? null,
		art_url: o.art_url ?? null,
		duration_ms: o.duration_ms ?? null,
		class: cls,
		playable: o.playable ?? true
	};
}

function albumEntry(i: number, id: string, parent: string): BrowseEntry {
	const a = ALBUMS[i];
	return entry(id, parent, 'container', a.title, C_ALBUM, {
		artist: a.artist,
		art_url: albumArt(i),
		child_count: albumTrackCount(i)
	});
}

function albumTracks(i: number, id: string): ItemEntry[] {
	const a = ALBUMS[i];
	const out: ItemEntry[] = [];
	for (let t = 1; t <= albumTrackCount(i); t++) {
		out.push(
			entry(`${id}$${t}`, id, 'item', trackTitle(i * 100 + t), C_TRACK, {
				artist: a.artist,
				album: a.title,
				art_url: albumArt(i),
				duration_ms: 120000 + (hash(i * 100 + t) % 300001)
			})
		);
	}
	return out;
}

let allTracksCache: BrowseEntry[] | null = null;
function allTracks(): BrowseEntry[] {
	if (allTracksCache) return allTracksCache;
	const out: BrowseEntry[] = [];
	const artists = [...ARTISTS, ...EXTRA_ARTISTS];
	for (let n = 1; n <= 2000; n++) {
		const h = hash(n + 5000);
		out.push(
			entry(
				`64$3$${n}`,
				'64$3',
				'item',
				n === 42 ? LONG_TITLE : trackTitle(n),
				C_TRACK,
				{
					artist: artists[h % artists.length],
					album: `${NOUN[(h >>> 4) % NOUN.length]} Sessions`,
					duration_ms: 120000 + (hash(n) % 300001)
				}
			)
		);
	}
	return (allTracksCache = out);
}

// Folders: depth 0 has 2 subfolders + 3 files, depth 1 has 1 + 4, depth 2
// has only files. Ids are `64$4$<n>...`; numbers beyond the container count
// are files.
const FOLDER_SHAPE = [
	{ dirs: ['Compilations', 'Live Sets'], files: 3 },
	{ dirs: ['Disc 1'], files: 4 },
	{ dirs: [] as string[], files: 5 }
];

function folderChildren(id: string): BrowseEntry[] | null {
	const segs =
		id === '64$4' ? [] : id.slice('64$4$'.length).split('$').map(Number);
	if (segs.length >= FOLDER_SHAPE.length) return null;
	for (let d = 0; d < segs.length; d++) {
		if (!Number.isInteger(segs[d]) || segs[d] < 1) return null;
		if (segs[d] > FOLDER_SHAPE[d].dirs.length) return null;
	}
	const shape = FOLDER_SHAPE[segs.length];
	const next = FOLDER_SHAPE[segs.length + 1];
	const out: BrowseEntry[] = [];
	shape.dirs.forEach((name, k) => {
		out.push(
			entry(`${id}$${k + 1}`, id, 'container', name, C_FOLDER, {
				child_count: next ? next.dirs.length + next.files : 0
			})
		);
	});
	for (let f = 1; f <= shape.files; f++) {
		const n = shape.dirs.length + f;
		const seed = hashStr(id) + n;
		out.push(
			entry(`${id}$${n}`, id, 'item', trackTitle(seed), C_TRACK, {
				artist: ARTISTS[seed % ARTISTS.length],
				album: 'Loose Files',
				duration_ms: 120000 + (hash(seed) % 300001)
			})
		);
	}
	return out;
}

function intIn(s: string, lo: number, hi: number): number | null {
	if (!/^\d+$/.test(s)) return null;
	const n = Number(s);
	return n >= lo && n <= hi ? n : null;
}

function nasChildren(id: string): BrowseEntry[] | null {
	const s = id.split('$');
	if (id === '0') {
		return [
			entry('64', '0', 'container', 'Music', C_FOLDER, { child_count: 4 }),
			entry('65', '0', 'container', 'Video', C_FOLDER, { child_count: 0 }),
			entry('66', '0', 'container', 'Photos', C_FOLDER, { child_count: 0 })
		];
	}
	if (id === '65' || id === '66') return [];
	if (s[0] !== '64') return null;
	if (s.length === 1) {
		return [
			entry('64$1', '64', 'container', 'Albums', C_FOLDER, {
				child_count: ALBUMS.length
			}),
			entry('64$2', '64', 'container', 'Artists', C_FOLDER, {
				child_count: ARTISTS.length
			}),
			entry('64$3', '64', 'container', 'All Tracks', C_FOLDER, {
				child_count: 2000
			}),
			entry('64$4', '64', 'container', 'Folders', C_FOLDER, {
				child_count: FOLDER_SHAPE[0].dirs.length + FOLDER_SHAPE[0].files
			})
		];
	}
	switch (s[1]) {
		case '1': {
			if (s.length === 2) {
				return ALBUMS.map((_, i) => albumEntry(i, `64$1$${i}`, '64$1'));
			}
			const i = intIn(s[2], 0, ALBUMS.length - 1);
			return s.length === 3 && i !== null ? albumTracks(i, id) : null;
		}
		case '2': {
			if (s.length === 2) {
				return ARTISTS.map((name, k) =>
					entry(`64$2$${k}`, '64$2', 'container', name, C_ARTIST, {
						child_count: ALBUMS.length / ARTISTS.length
					})
				);
			}
			const k = intIn(s[2], 0, ARTISTS.length - 1);
			if (k === null) return null;
			if (s.length === 3) {
				const out: BrowseEntry[] = [];
				ALBUMS.forEach((_, i) => {
					if (i % ARTISTS.length === k) {
						out.push(albumEntry(i, `${id}$${i}`, id));
					}
				});
				return out;
			}
			const i = intIn(s[3], 0, ALBUMS.length - 1);
			if (s.length !== 4 || i === null || i % ARTISTS.length !== k) return null;
			return albumTracks(i, id);
		}
		case '3':
			return s.length === 2 ? allTracks() : null;
		case '4':
			return folderChildren(id);
		default:
			return null;
	}
}

function miniChildren(id: string): BrowseEntry[] | null {
	if (id === '0') {
		return [
			entry('m1', '0', 'container', 'Sampler', C_FOLDER, { child_count: 5 })
		];
	}
	if (id !== 'm1') return null;
	return [1, 2, 3, 4, 5].map((n) =>
		entry(`m1$${n}`, 'm1', 'item', trackTitle(900 + n), C_TRACK, {
			artist: 'Various',
			album: 'Sampler',
			duration_ms: 150000 + n * 20000
		})
	);
}

// Each WiiM exposes its USB disk as a DLNA server with LinkPlay-style ids.
// Only one tree is generated; every WiiM serves it.
const USB_HOST = '192.168.1.88';
const USB_QUALITY: Quality = {
	sample_rate_hz: 44100,
	bit_depth: 16,
	bitrate_kbps: 320
};
const USB_ALBUMS = 92;
const USB_TRACKS = 1298;
const USB_FIXED_ARTISTS = [
	'KALI MALONE',
	'Sunn O)))',
	'Éliane Radigue',
	'Stars of the Lid',
	'Grouper',
	'Björk',
	'坂本龍一',
	'Sigur Rós'
];
const USB_FIXED_TITLES = [
	'Burning Song',
	'Living Torch',
	'Monoliths & Dimensions',
	'Black One',
	'Occam Delta',
	'Adnan Songbook',
	'The Tired Sounds',
	'Ruins',
	'Dragging a Dead Deer'
];
const FIRST = ['Maren', 'Teodor', 'Ilse', 'Kofi', 'Nadia', 'Oskar', 'Yuki'];
const LAST = ['Halvorsen', 'Okafor', 'Lindqvist', 'Moreau', 'Tanaka', 'Petrov'];
const BURNING_SONG = [
	'Passage Through Flame',
	'Ember Canon',
	'Ash Hymn',
	'The Long Descent',
	'Cinders',
	'Burning Song',
	'My Eve My Dawn'
];

function hex8(n: number): string {
	return hash(n).toString(16).padStart(8, '0');
}

function usbArtist(i: number): string {
	return (
		USB_FIXED_ARTISTS[i] ??
		`${FIRST[hash(i + 11) % FIRST.length]} ${LAST[hash(i + 12) % LAST.length]}`
	);
}

function usbTitle(i: number): string {
	return USB_FIXED_TITLES[i] ?? trackTitle(i + 400);
}

// Per-album track counts, nudged so they sum to the All Music total.
const USB_COUNTS: number[] = (() => {
	const c = Array.from({ length: USB_ALBUMS }, (_, i) =>
		i === 0 ? 7 : 12 + (hash(i + 500) % 5)
	);
	let diff = USB_TRACKS - c.reduce((a, b) => a + b, 0);
	for (let k = 1; diff !== 0; k = (k % (USB_ALBUMS - 1)) + 1) {
		c[k] += Math.sign(diff);
		diff -= Math.sign(diff);
	}
	return c;
})();

function usbCode(i: number): string {
	return (0x1b + i).toString(16).toUpperCase();
}

function usbIdx(code: string): number {
	const i = parseInt(code, 16) - 0x1b;
	return /^[0-9A-F]{2}$/.test(code) && i >= 0 && i < USB_ALBUMS ? i : -1;
}

function usbArt(i: number): string | null {
	if (i % 17 === 5) return null;
	return `https://${USB_HOST}/data/lmp_cover_700x700_${hex8(i + 77)}${hex8(i + 78)}.jpeg`;
}

function usbTrack(i: number, t: number, id: string, parent: string): ItemEntry {
	const title = i === 0 ? BURNING_SONG[t] : trackTitle(i * 1000 + t + 7000);
	const long = i === 0 && t === 6;
	return entry(id, parent, 'item', title, C_TRACK, {
		artist: usbArtist(i),
		album: usbTitle(i),
		art_url: usbArt(i),
		duration_ms: long ? 668000 : 240000 + (hash(i * 1000 + t) % 180001)
	});
}

function usbTracks(i: number, id: string): ItemEntry[] {
	return Array.from({ length: USB_COUNTS[i] }, (_, t) =>
		usbTrack(i, t, `${id}$${t}`, id)
	);
}

function usbAlbums(parent: string, idxs: number[]): ContainerEntry[] {
	return idxs.map((i) =>
		entry(
			`${parent}$${usbCode(i)}`,
			parent,
			'container',
			usbTitle(i),
			C_ALBUM,
			{
				artist: usbArtist(i),
				art_url: usbArt(i),
				child_count: USB_COUNTS[i]
			}
		)
	);
}

function range(n: number, from = 0): number[] {
	return Array.from({ length: n }, (_, k) => from + k);
}

let usbAllCache: BrowseEntry[] | null = null;
function usbAll(): BrowseEntry[] {
	if (usbAllCache) return usbAllCache;
	const out: BrowseEntry[] = [];
	for (let i = 0; i < USB_ALBUMS; i++) {
		for (let t = 0; t < USB_COUNTS[i]; t++) {
			out.push(usbTrack(i, t, `1$4$${out.length + 1}`, '1$4'));
		}
	}
	return (usbAllCache = out);
}

const USB_RECENT = 30;
const GENRE_ALBUMS = range(USB_ALBUMS).filter((i) => i % 8 === 0);

function folderName(n: number): string {
	if (n === 1) return 'Burning Song (FLAC)';
	if (n === 2) return 'Unsorted';
	return `${usbArtist(n)} - ${usbTitle(n)}`;
}

// Folders 1 and 2 are nested and mix in .jpg files; the rest are flat.
function usbFolders(s: string[], id: string): BrowseEntry[] | null {
	if (s.length === 2) {
		return range(43, 1).map((n) =>
			entry(`${id}$${n}`, id, 'container', folderName(n), C_FOLDER, {
				child_count: n <= 2 ? 6 : 5
			})
		);
	}
	const n = intIn(s[2], 1, 43);
	if (n === null) return null;
	const track = (t: number) => usbTrack(n, t, `${id}$${t}`, id);
	if (s.length === 3) {
		if (n > 2) return range(5, 1).map(track);
		return [
			entry(`${id}$1`, id, 'container', 'Disc 2', C_FOLDER, { child_count: 4 }),
			track(2),
			track(3),
			track(4),
			entry(`${id}$5`, id, 'item', 'cover.jpg', C_IMAGE, { playable: false }),
			entry(`${id}$6`, id, 'item', 'back.jpg', C_IMAGE, { playable: false })
		];
	}
	if (s.length === 4 && n <= 2 && s[3] === '1') {
		return range(4, 1).map((t) => usbTrack(n, t, `${id}$${t}`, id));
	}
	return null;
}

function usbMusic(s: string[], id: string): BrowseEntry[] | null {
	if (s.length === 1) {
		const dir = (sid: string, title: string, n: number) =>
			entry(sid, '1', 'container', title, C_FOLDER, { child_count: n });
		return [
			dir('1$7', 'Album', USB_ALBUMS),
			dir('1$4', 'All Music', USB_TRACKS),
			dir('1$6', 'Artist', USB_ALBUMS),
			dir('1$14', 'Folders', 43),
			dir('1$5', 'Genre', 1),
			dir('1$F', 'Playlists', 0),
			dir('1$13', 'Recently Added', USB_RECENT)
		];
	}
	const album = (i: number) => (i >= 0 ? usbTracks(i, id) : null);
	switch (s[1]) {
		case '7':
			if (s.length === 2) return usbAlbums(id, range(USB_ALBUMS));
			return s.length === 3 ? album(usbIdx(s[2])) : null;
		case '4':
			return s.length === 2 ? usbAll() : null;
		case '6': {
			if (s.length === 2) {
				return range(USB_ALBUMS).map((k) =>
					entry(`${id}$${k}`, id, 'container', usbArtist(k), C_ARTIST, {
						child_count: 1
					})
				);
			}
			const k = intIn(s[2], 0, USB_ALBUMS - 1);
			if (k === null) return null;
			if (s.length === 3) return usbAlbums(id, [k]);
			return s.length === 4 && usbIdx(s[3]) === k ? album(k) : null;
		}
		case '13': {
			if (s.length === 2) return usbAlbums(id, range(USB_RECENT));
			const i = usbIdx(s[2]);
			return s.length === 3 && i < USB_RECENT ? album(i) : null;
		}
		case '5': {
			if (s.length === 2) {
				return [
					entry(`${id}$0`, id, 'container', 'Drone', C_GENRE, {
						child_count: GENRE_ALBUMS.length
					})
				];
			}
			if (s[2] !== '0') return null;
			if (s.length === 3) return usbAlbums(id, GENRE_ALBUMS);
			const i = usbIdx(s[3]);
			return s.length === 4 && GENRE_ALBUMS.includes(i) ? album(i) : null;
		}
		case 'F':
			return s.length === 2 ? [] : null;
		case '14':
			return usbFolders(s, id);
		default:
			return null;
	}
}

function usbChildren(id: string): BrowseEntry[] | null {
	if (id === '0') {
		const dir = (sid: string, title: string, n: number) =>
			entry(sid, '0', 'container', title, C_FOLDER, { child_count: n });
		return [
			dir('1', 'Music', 7),
			dir('2', 'Pictures', 4),
			dir('3', 'Video', 2),
			dir('4', 'Browse Folders', 2)
		];
	}
	const s = id.split('$');
	switch (s[0]) {
		case '1':
			return usbMusic(s, id);
		case '2':
			return id === '2'
				? ['IMG_0412.jpg', 'IMG_0413.jpg', 'IMG_0418.jpg', 'IMG_0420.jpg'].map(
						(name, k) =>
							entry(`2$${k + 1}`, '2', 'item', name, C_IMAGE, {
								playable: false
							})
					)
				: null;
		case '3':
			return id === '3'
				? [
						entry('3$1', '3', 'item', 'Holiday 2023.mp4', C_VIDEO, {
							duration_ms: 95000,
							playable: false
						}),
						entry('3$2', '3', 'item', 'clip_001.mp4', C_VIDEO, {
							duration_ms: 12000,
							playable: false
						})
					]
				: null;
		case '4':
			if (id === '4') {
				return [
					entry('4$1', '4', 'container', 'Music', C_FOLDER, { child_count: 3 }),
					entry('4$2', '4', 'container', 'DCIM', C_FOLDER, { child_count: 2 })
				];
			}
			if (id === '4$1')
				return range(3, 1).map((t) => usbTrack(0, t, `4$1$${t}`, id));
			if (id === '4$2') {
				return range(2, 1).map((t) =>
					entry(`4$2$${t}`, id, 'item', `IMG_050${t}.jpg`, C_IMAGE, {
						playable: false
					})
				);
			}
			return null;
		default:
			return null;
	}
}

const DEVICES: DeviceInfo[] = [
	['study', 88, 'WiiM Pro Plus', '4.8.618xxx'],
	['bedroom', 89, 'WiiM Amp', '4.8.564xxx'],
	['tv', 90, 'WiiM Mini', '4.8.564xxx'],
	["someone's room", 91, 'WiiM Mini', '4.8.549xxx'],
	['library', 92, 'WiiM Pro Plus', '4.8.618xxx']
].map(([name, n, model, firmware]) => ({
	name: name as string,
	host: `192.168.1.${n}`,
	model: model as string,
	firmware: firmware as string,
	uuid: `FF30A1B2-C3D4-E5F6-0718-${hex8(n as number).toUpperCase()}${n}`
}));

// ------------------------------------------------- local library (uploads)
//
// Shaped like the real one (src/library.rs): the root lists Albums, Artists,
// All Tracks and Recently Added; ids are `albums$<album>$<track>` and the
// like, with 16-hex keys; art is a relative `/media/art/<album>?v=…`, which
// only /api/art (or /media/art itself) turns into a picture.

interface LocalTrack {
	key: string;
	title: string;
	duration_ms: number;
}

interface LocalAlbum {
	key: string;
	artist: string;
	title: string;
	tracks: LocalTrack[];
	bytes: number;
	/** The cover's version, for `?v=`; null without one. */
	art: string | null;
	/** Upload order; higher is newer. */
	added: number;
}

/** What the real `/mock/library` knobs set. */
interface LibrarySim {
	/** `none`: this nems serves no library; `readonly`: can't write it. */
	mode: 'ok' | 'none' | 'readonly';
	free: number;
	limit: number;
	/** How an early refusal goes: after the whole body, or mid-send. */
	early: 'drain' | 'close';
}

const lib: LibrarySim = {
	mode: 'ok',
	free: 120e9,
	limit: 4 * 1024 ** 3,
	early: 'drain'
};
const LIB_DIR = `/home/mock/.local/share/${APP_NAME}/library`;
const RECENT = 50;
const LOCAL_FOLDERS = [
	['albums', 'Albums'],
	['artists', 'Artists'],
	['tracks', 'All Tracks'],
	['recent', 'Recently Added'],
	['playlists', 'Playlists']
] as const;

function key16(s: string): string {
	return hex8(hashStr(s)) + hex8(hashStr(`${s}\u0000`));
}

let addedSeq = 0;

function localTrack(album: string, title: string): LocalTrack {
	const key = key16(`${album}/${title}`);
	return { key, title, duration_ms: 120000 + (hashStr(key) % 300001) };
}

function localAlbum(
	artist: string,
	title: string,
	tracks: number,
	bytes: number,
	cover = true
): LocalAlbum {
	const key = key16(`${artist}/${title}`);
	return {
		key,
		artist,
		title,
		tracks: Array.from({ length: tracks }, (_, t) =>
			localTrack(
				key,
				`${String(t + 1).padStart(2, '0')} ${trackTitle(hashStr(key) + t)}`
			)
		),
		bytes,
		art: cover ? hex8(hashStr(key) + 1) : null,
		added: ++addedSeq
	};
}

const local: LocalAlbum[] = ALBUMS.slice(0, 5).map((a, i) =>
	localAlbum(a.artist, a.title, albumTrackCount(i), 300_000_000, i !== 3)
);

function localArtUrl(a: LocalAlbum): string | null {
	return a.art ? `/media/art/${a.key}?v=${a.art}` : null;
}

function byName(): LocalAlbum[] {
	return [...local].sort(
		(x, y) => x.artist.localeCompare(y.artist) || x.title.localeCompare(y.title)
	);
}

function recentAlbums(): LocalAlbum[] {
	return [...local].sort((x, y) => y.added - x.added).slice(0, RECENT);
}

function localArtists(): { key: string; name: string }[] {
	return [...new Set(local.map((a) => a.artist))]
		.sort((x, y) => x.localeCompare(y))
		.map((name) => ({ key: key16(`artist/${name}`), name }));
}

function localAlbumEntry(a: LocalAlbum, id: string, parent: string) {
	return entry(id, parent, 'container', a.title, C_ALBUM, {
		artist: a.artist,
		art_url: localArtUrl(a),
		child_count: a.tracks.length
	});
}

function localTrackEntry(
	a: LocalAlbum,
	t: LocalTrack,
	id: string,
	parent: string
) {
	return entry(id, parent, 'item', t.title, C_TRACK, {
		artist: a.artist,
		album: a.title,
		art_url: localArtUrl(a),
		duration_ms: t.duration_ms
	});
}

function localTracks(a: LocalAlbum, id: string): ItemEntry[] {
	return a.tracks.map((t) => localTrackEntry(a, t, `${id}$${t.key}`, id));
}

function localChildren(id: string): BrowseEntry[] | null {
	if (lib.mode === 'none')
		throw new HttpError(404, `unknown media server \`${LOCAL}\``);
	if (id === '0') {
		const counts: Record<(typeof LOCAL_FOLDERS)[number][0], number> = {
			albums: local.length,
			artists: localArtists().length,
			tracks: local.reduce((n, a) => n + a.tracks.length, 0),
			recent: Math.min(local.length, RECENT),
			playlists: shelf().length
		};
		return LOCAL_FOLDERS.map(([tag, title]) =>
			entry(tag, '0', 'container', title, C_FOLDER, {
				child_count: counts[tag]
			})
		);
	}
	const s = id.split('$');
	const album = (list: LocalAlbum[], key: string | undefined) =>
		list.find((a) => a.key === key);
	switch (s[0]) {
		case 'albums':
		case 'recent': {
			const list = s[0] === 'albums' ? byName() : recentAlbums();
			if (s.length === 1) {
				return list.map((a) => localAlbumEntry(a, `${id}$${a.key}`, id));
			}
			const a = s.length === 2 ? album(list, s[1]) : undefined;
			return a ? localTracks(a, id) : null;
		}
		case 'artists': {
			const artists = localArtists();
			if (s.length === 1) {
				return artists.map((r) =>
					entry(`${id}$${r.key}`, id, 'container', r.name, C_ARTIST, {
						child_count: local.filter((a) => a.artist === r.name).length
					})
				);
			}
			const r = artists.find((x) => x.key === s[1]);
			if (!r) return null;
			const theirs = byName().filter((a) => a.artist === r.name);
			if (s.length === 2) {
				return theirs.map((a) => localAlbumEntry(a, `${id}$${a.key}`, id));
			}
			const a = s.length === 3 ? album(theirs, s[2]) : undefined;
			return a ? localTracks(a, id) : null;
		}
		case 'tracks':
			return s.length === 1
				? byName().flatMap((a) =>
						a.tracks.map((t) => localTrackEntry(a, t, `tracks$${t.key}`, id))
					)
				: null;
		case 'playlists': {
			if (s.length === 1) {
				return shelf().map((p) =>
					entry(`playlists$${p.id}`, id, 'container', p.name, C_PLAYLIST, {
						child_count: p.rows.filter((r) => trackByKey(r.track)).length
					})
				);
			}
			const p = s.length === 2 ? findPlaylist(s[1]) : undefined;
			if (!p) return null;
			// Rows whose file is gone are left out, as the real server does.
			const out: ItemEntry[] = [];
			for (const r of p.rows) {
				const hit = trackByKey(r.track);
				if (hit) {
					out.push(localTrackEntry(hit.a, hit.t, `${id}$${r.entry}`, id));
				}
			}
			return out;
		}
		default:
			return null;
	}
}

// ---------------------------------------------------------------- playlists
//
// As the real one (SQLite next to the library): rows of tracks of our own
// library, each row remembering what it was, so a row whose file is gone
// still reads true. Ids are numbers; `entry` names a row, not a track.

interface PlaylistRow {
	entry: number;
	/** The track's key (the last `$` segment of its ids). */
	track: string;
	title: string;
	artist: string | null;
	album: string | null;
	duration_ms: number | null;
}

interface StoredPlaylist {
	id: number;
	name: string;
	updated_at: number;
	rows: PlaylistRow[];
}

const pls = {
	list: [] as StoredPlaylist[],
	nextId: 1,
	nextEntry: 1,
	delay: 120,
	/** Track keys whose files have "left the library". */
	gone: new Set<string>()
};

function trackByKey(key: string): { a: LocalAlbum; t: LocalTrack } | null {
	if (pls.gone.has(key)) return null;
	for (const a of local) {
		const t = a.tracks.find((x) => x.key === key);
		if (t) return { a, t };
	}
	return null;
}

/** None on a read-only library: it has no playlists. */
function shelf(): StoredPlaylist[] {
	if (lib.mode !== 'ok') return [];
	return [...pls.list].sort(
		(x, y) => x.name.localeCompare(y.name) || x.id - y.id
	);
}

function findPlaylist(raw: string): StoredPlaylist | undefined {
	return /^\d+$/.test(raw)
		? shelf().find((p) => p.id === Number(raw))
		: undefined;
}

function rowFor(a: LocalAlbum, t: LocalTrack): PlaylistRow {
	return {
		entry: pls.nextEntry++,
		track: t.key,
		title: t.title,
		artist: a.artist,
		album: a.title,
		duration_ms: t.duration_ms
	};
}

/**
 * Every track an id stands for, in browse order: a track itself, a
 * container everything beneath it. Null when the id isn't ours.
 */
function tracksUnder(id: string): { a: LocalAlbum; t: LocalTrack }[] | null {
	const row = /^playlists\$(\d+)\$(\d+)$/.exec(id);
	if (row) {
		const p = findPlaylist(row[1]);
		const r = p?.rows.find((x) => x.entry === Number(row[2]));
		const hit = r ? trackByKey(r.track) : null;
		return hit ? [hit] : null;
	}
	const e = lookup(LOCAL, id);
	if (!e) return null;
	if (e.kind === 'item') {
		const hit = trackByKey(id.slice(id.lastIndexOf('$') + 1));
		return hit ? [hit] : null;
	}
	const out: { a: LocalAlbum; t: LocalTrack }[] = [];
	for (const c of localChildren(id) ?? []) {
		out.push(...(tracksUnder(c.id) ?? []));
	}
	return out;
}

function playlistJson(p: StoredPlaylist, full: boolean) {
	const rows = p.rows.map((r) => {
		const hit = trackByKey(r.track);
		return {
			entry: r.entry,
			object_id: `playlists$${p.id}$${r.entry}`,
			title: r.title,
			artist: r.artist,
			album: r.album,
			duration_ms: r.duration_ms,
			art_url: hit ? localArtUrl(hit.a) : null,
			available: hit !== null
		};
	});
	const summary = {
		id: p.id,
		name: p.name,
		tracks: rows.length,
		duration_ms: rows.reduce(
			(n, r) => n + (r.available ? (r.duration_ms ?? 0) : 0),
			0
		),
		updated_at: p.updated_at,
		server: LOCAL,
		object_id: `playlists$${p.id}`
	};
	return full ? { ...summary, entries: rows } : summary;
}

function playlistName(v: unknown): string {
	if (typeof v !== 'string')
		throw new HttpError(422, 'name: expected a string');
	// As `PlaylistName::new`: control characters and U+FFFE/U+FFFF dropped,
	// then trimmed by White_Space (not `trim()`, which also takes U+FEFF).
	const name = v
		.replace(/[\p{Cc}\u{FFFE}\u{FFFF}]/gu, '')
		.replace(/^\p{White_Space}+|\p{White_Space}+$/gu, '');
	if (!name) throw new HttpError(422, 'a playlist needs a name');
	if (Array.from(name).length > 200) {
		throw new HttpError(422, 'a playlist name is at most 200 characters');
	}
	return name;
}

/** Each id resolved, or a 404 and nothing added. */
function resolveIds(v: unknown): PlaylistRow[] {
	if (!Array.isArray(v) || v.some((x) => typeof x !== 'string')) {
		throw new HttpError(422, 'ids: expected an array of strings');
	}
	const rows: PlaylistRow[] = [];
	for (const id of v as string[]) {
		const hits = tracksUnder(id);
		if (!hits) throw new HttpError(404, `no such object ${id}`);
		for (const { a, t } of hits) rows.push(rowFor(a, t));
	}
	return rows;
}

function touch(p: StoredPlaylist): void {
	p.updated_at = Math.floor(Date.now() / 1000);
}

function seedPlaylists(): void {
	pls.list = [];
	pls.nextId = 1;
	pls.nextEntry = 1;
	pls.gone = new Set();
	const make = (name: string, ids: string[]) => {
		const rows = ids.flatMap((id) =>
			(tracksUnder(id) ?? []).map(({ a, t }) => rowFor(a, t))
		);
		const p: StoredPlaylist = { id: pls.nextId++, name, updated_at: 0, rows };
		touch(p);
		pls.list.push(p);
		return p;
	};
	const [homogenic, async_, agaetis, , vespertine] = local;
	const evening = make('evening', [
		`albums$${homogenic.key}$${homogenic.tracks[1].key}`,
		`albums$${async_.key}$${async_.tracks[0].key}`,
		`albums$${agaetis.key}$${agaetis.tracks[3].key}`,
		`albums$${vespertine.key}$${vespertine.tracks[2].key}`,
		`albums$${homogenic.key}$${homogenic.tracks[4].key}`,
		`albums$${async_.key}$${async_.tracks[5].key}`,
		`albums$${agaetis.key}$${agaetis.tracks[0].key}`
	]);
	// One row whose file has since left the library.
	pls.gone.add(evening.rows[3].track);
	make('Björk, all of it', [
		`albums$${homogenic.key}`,
		`albums$${vespertine.key}`
	]);
	make('road trip (empty for now)', []);
}

/** Mutations get the same Origin check as uploads and rescans. */
function checkOrigin(req: Request): void {
	const origin = req.headers.get('origin');
	if (origin !== null && !sameOrigin(origin, req.headers.get('host') ?? '')) {
		throw new HttpError(
			403,
			`requests from ${JSON.stringify(origin)} aren't accepted: only from this ${APP_NAME}'s own page`
		);
	}
}

function writableLibrary(): void {
	if (lib.mode === 'none') {
		throw new HttpError(404, `this ${APP_NAME} serves no library`);
	}
	if (lib.mode === 'readonly') {
		throw new HttpError(
			503,
			`library ${LIB_DIR} is not writable by uid 1000 (Permission denied (os error 13)) — ` +
				'chown -R 1000:1000 the host directory, or run with --user; browsing and streaming still work'
		);
	}
}

async function playlistRoute(
	req: Request,
	path: string
): Promise<Response | null> {
	const m = /^\/api\/playlists(?:\/(\d+)(\/entries)?)?$/.exec(path);
	if (!m) return null;
	const method = req.method;
	const [, rawId, entries] = m;
	await sleep(pls.delay);

	if (rawId === undefined) {
		if (method === 'GET') {
			if (lib.mode === 'none') {
				throw new HttpError(404, `this ${APP_NAME} serves no library`);
			}
			return json({
				writable: lib.mode === 'ok',
				playlists: shelf().map((p) => playlistJson(p, false))
			});
		}
		if (method === 'POST') {
			checkOrigin(req);
			writableLibrary();
			const o = (await body(req)) as Record<string, unknown> | null;
			const name = playlistName(o?.name);
			const rows = o?.ids === undefined ? [] : resolveIds(o.ids);
			const p: StoredPlaylist = { id: pls.nextId++, name, updated_at: 0, rows };
			touch(p);
			pls.list.push(p);
			return json(playlistJson(p, true), 201);
		}
		throw new HttpError(405, 'method not allowed');
	}

	if (method !== 'GET') {
		checkOrigin(req);
		writableLibrary();
	}
	const p = findPlaylist(rawId);
	if (!p) throw new HttpError(404, `no playlist ${rawId}`);

	if (entries === undefined) {
		switch (method) {
			case 'GET':
				return json(playlistJson(p, true));
			case 'PATCH': {
				const o = (await body(req)) as Record<string, unknown> | null;
				p.name = playlistName(o?.name);
				touch(p);
				return json(playlistJson(p, true));
			}
			case 'DELETE':
				pls.list = pls.list.filter((x) => x.id !== p.id);
				return noContent();
			default:
				throw new HttpError(405, 'method not allowed');
		}
	}

	const o = (await body(req)) as Record<string, unknown> | null;
	switch (method) {
		case 'POST': {
			p.rows.push(...resolveIds(o?.ids));
			touch(p);
			return json(playlistJson(p, true));
		}
		case 'PUT': {
			const order = o?.entries;
			if (!Array.isArray(order) || order.some((x) => !Number.isInteger(x))) {
				throw new HttpError(422, 'entries: expected an array of numbers');
			}
			const seen = new Set<number>();
			const next: PlaylistRow[] = [];
			for (const n of order as number[]) {
				const r = p.rows.find((x) => x.entry === n);
				if (!r) throw new HttpError(422, `entry ${n} isn't in “${p.name}”`);
				if (seen.has(n)) throw new HttpError(422, `entry ${n} is listed twice`);
				seen.add(n);
				next.push(r);
			}
			p.rows = next;
			touch(p);
			return json(playlistJson(p, true));
		}
		default:
			throw new HttpError(405, 'method not allowed');
	}
}

/** A cover of ours, by `/media/art/<album>[.ext][?v=…]`; null if no such. */
function localArt(path: string): Response | null {
	const m = /^\/media\/art\/([0-9a-f]{16})(?:\.[a-z0-9]+)?(?:\?.*)?$/.exec(
		path
	);
	const a = m ? local.find((x) => x.key === m[1] && x.art) : undefined;
	if (!a) return null;
	const h = hashStr(a.key);
	const letter = Array.from(a.title)[0] ?? '?';
	const svg =
		`<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 300 300">` +
		`<rect width="300" height="300" fill="hsl(${h % 360} 35% 32%)"/>` +
		`<text x="150" y="150" font-family="monospace" font-size="140" ` +
		`fill="#fcc21b" text-anchor="middle" dominant-baseline="central">` +
		`${letter.replace('&', '&amp;').replace('<', '&lt;')}</text></svg>`;
	return new Response(svg, {
		headers: {
			'content-type': 'image/svg+xml',
			'cache-control': 'max-age=86400'
		}
	});
}

function libraryInfo() {
	if (lib.mode === 'none')
		throw new HttpError(404, `this ${APP_NAME} serves no library`);
	return {
		server: LOCAL,
		root: '0',
		dir: LIB_DIR,
		albums: local.length,
		tracks: local.reduce((n, a) => n + a.tracks.length, 0),
		bytes: local.reduce((n, a) => n + a.bytes, 0),
		upload_limit_bytes: lib.limit,
		writable: lib.mode !== 'readonly',
		free_bytes: lib.free
	};
}

/** The mock "process" started this long before the mock did. */
const MOCK_AGE_S = Number(
	process.env.NEMS_MOCK_AGE_S ?? 2 * 86400 + 3 * 3600 + 14 * 60
);
const MOCK_BORN = Date.now();

/** `GET /api/info`: uptime and CPU tick, memory wobbles a little. */
function serverInfo(): ServerInfo {
	const ran = (Date.now() - MOCK_BORN) / 1000;
	const rows = lib.mode === 'none' ? null : local;
	const cycle = Math.floor(ran) % 63;
	return {
		version: '0.1.0-mock',
		uptime_s: Math.floor(MOCK_AGE_S + ran),
		started_at: Math.floor(MOCK_BORN / 1000) - MOCK_AGE_S,
		memory_rss_bytes: 84_000_000 + Math.floor(Math.sin(ran / 7) * 3_000_000),
		cpu_s: Math.round((190 + ran * 0.12) * 100) / 100,
		listeners: listeners.size,
		devices: DEVICES.length,
		discovery_in_s: cycle < 3 ? 0 : 63 - cycle,
		library: rows && {
			artists: new Set(rows.map((a) => a.artist)).size,
			albums: rows.length,
			tracks: rows.reduce((n, a) => n + a.tracks.length, 0),
			duration_ms: rows.reduce(
				(n, a) => n + a.tracks.reduce((m, t) => m + t.duration_ms, 0),
				0
			),
			playlists: pls.list.length
		}
	};
}

function allowedUploadType(ct: string): boolean {
	const t = ct.split(';')[0].trim().toLowerCase();
	return (
		t === 'application/zip' ||
		t === 'application/x-zip-compressed' ||
		t === 'application/octet-stream' ||
		(t.startsWith('audio/') && t.length > 'audio/'.length)
	);
}

/**
 * Whether `origin` (`http://10.0.0.150:7373`) is the page at `host`
 * (`10.0.0.150:7373`), as the real `same_origin`: `null`, `file://` and
 * other schemes never are, and a `Host` without a port matches 80 or 443.
 */
function sameOrigin(origin: string, host: string): boolean {
	let o: URL;
	try {
		o = new URL(origin);
	} catch {
		return false;
	}
	if (o.protocol !== 'http:' && o.protocol !== 'https:') return false;
	const oPort = o.port || (o.protocol === 'https:' ? '443' : '80');
	const m = /^(\[[^\]]*\]|[^:]+)(?::(\d+))?$/.exec(host.trim());
	if (!m) return false;
	const bare = (h: string) => h.replace(/^\[|\]$/g, '').replace(/\.$/, '');
	const names = bare(o.hostname).toLowerCase() === bare(m[1]).toLowerCase();
	return names && (m[2] ? m[2] === oPort : oPort === '80' || oPort === '443');
}

async function drain(req: Request): Promise<number> {
	let bytes = 0;
	const reader = req.body?.getReader();
	while (reader) {
		const { done, value } = await reader.read();
		if (done) break;
		bytes += value.length;
	}
	return bytes;
}

/**
 * A refusal decided before the body: `Connection: close`, like the real
 * handler. `drain` reads the body first (what the backend does now, so the
 * browser hears the answer); `close` answers mid-send and hangs up.
 */
async function early(
	req: Request,
	status: number,
	error: string
): Promise<Response> {
	if (lib.early === 'drain') await drain(req);
	const res = json({ error } satisfies ErrorBody, status);
	res.headers.set('connection', 'close');
	return res;
}

/** `500M`, `4G`, `4GiB`, `1500000000`: binary units, like `ByteSize`. */
function parseSize(v: string): number {
	const m = /^(\d+)\s*([kmgt]?)(?:i?b)?$/i.exec(v.trim());
	if (!m) throw new HttpError(400, `bad size ${JSON.stringify(v)}`);
	const pow = ' kmgt'.indexOf(m[2].toLowerCase() || ' ');
	return Number(m[1]) * 1024 ** pow;
}

function conflict(artist: string, title: string, track: string | null) {
	return json(
		{
			error: track
				? `“${track}” is already in ${artist} — ${title}`
				: `${artist} — ${title} is already in the library`,
			conflict: { artist, title, track }
		} satisfies ErrorBody,
		409
	);
}

/** As `imports::TAIL` and `fingerprint.ts`: how much of a zip's end counts. */
const TAIL = 1 << 20;

/** The zips that went in, by fingerprint, and the albums each one made. */
const imports = new Map<string, ImportedZip>();

/** SHA-256 of the length (8 bytes, little-endian) and the last `TAIL` bytes. */
function fingerprintOf(length: number, tail: Uint8Array): string {
	const len = Buffer.alloc(8);
	len.writeBigUInt64LE(BigInt(length));
	return createHash('sha256').update(len).update(tail).digest('hex');
}

/** The import with this fingerprint, while every album it made is there. */
function importOf(fingerprint: string) {
	const found = imports.get(fingerprint);
	const here = found?.albums.every((a) =>
		local.some((l) => l.artist === a.artist && l.title === a.title)
	);
	return found && here ? found : null;
}

/** `GET /api/library/imports/{fingerprint}`. */
function imported(fingerprint: string): Response {
	if (lib.mode === 'none') {
		throw new HttpError(404, `this ${APP_NAME} serves no library`);
	}
	if (!/^[0-9a-f]{64}$/.test(fingerprint)) {
		throw new HttpError(
			400,
			`not a zip's fingerprint: ${JSON.stringify(fingerprint)} (64 lowercase hex digits)`
		);
	}
	return json({ imported: importOf(fingerprint) } satisfies ImportStatus);
}

async function upload(req: Request, url: URL): Promise<Response> {
	// Every check that needs no body first, in the real handler's order.
	if (lib.mode === 'none') {
		return early(req, 404, `this ${APP_NAME} serves no library`);
	}
	const filename = url.searchParams.get('filename');
	if (!filename) {
		return early(
			req,
			400,
			'Failed to deserialize query string: missing field `filename`'
		);
	}
	const origin = req.headers.get('origin');
	if (origin !== null && !sameOrigin(origin, req.headers.get('host') ?? '')) {
		console.error(`  refused an upload from origin ${JSON.stringify(origin)}`);
		return early(
			req,
			403,
			`uploads from ${JSON.stringify(origin)} aren't accepted: only from this ${APP_NAME}'s own page`
		);
	}
	const ct = req.headers.get('content-type') ?? '';
	if (!allowedUploadType(ct)) {
		return early(
			req,
			415,
			`Content-Type ${JSON.stringify(ct)} isn't accepted: send application/zip, ` +
				'application/x-zip-compressed, application/octet-stream or audio/*'
		);
	}
	const declared = Number(req.headers.get('content-length') ?? NaN);
	if (declared > lib.limit) {
		return early(
			req,
			413,
			`the upload is larger than the ${lib.limit}-byte limit`
		);
	}
	if (lib.mode === 'readonly') {
		return early(
			req,
			503,
			`library ${LIB_DIR} is not writable by uid 1000 (Permission denied (os error 13)) — ` +
				'chown -R 1000:1000 the host directory, or run with --user; browsing and streaming still work'
		);
	}
	if (declared > lib.free) {
		return early(
			req,
			507,
			`not enough disk space: ${declared} bytes needed, ${lib.free} free`
		);
	}
	const replace = url.searchParams.get('replace') === 'true';

	// Stream, never buffer, like the real thing; over the limit mid-stream is
	// refused there and then.
	let bytes = 0;
	// The last chunks, at least `TAIL` bytes of them: the fingerprint's part.
	let tail: Uint8Array[] = [];
	let tailBytes = 0;
	const reader = req.body?.getReader();
	while (reader) {
		const { done, value } = await reader.read();
		if (done) break;
		bytes += value.length;
		tail.push(value);
		tailBytes += value.length;
		while (tailBytes - tail[0].length >= TAIL) {
			tailBytes -= tail[0].length;
			tail = tail.slice(1);
		}
		if (bytes > lib.limit) {
			void reader.cancel();
			const res = json(
				{
					error: `the upload is larger than the ${lib.limit}-byte limit`
				} satisfies ErrorBody,
				413
			);
			res.headers.set('connection', 'close');
			return res;
		}
	}
	console.error(`  upload ${filename}: ${bytes} bytes, replace=${replace}`);

	await sleep(1000); // "unpacking"
	const isZip = /\.zip$/i.test(filename);
	if (/badzip/i.test(filename)) {
		return json(
			{
				error: 'unreadable zip: invalid Zip archive: Could not find EOCD'
			} satisfies ErrorBody,
			422
		);
	}
	if (/entries/i.test(filename)) {
		return json(
			{
				error: 'the zip has 2417 entries; at most 2000 are accepted'
			} satisfies ErrorBody,
			413
		);
	}
	if (/bomb/i.test(filename)) {
		return json(
			{
				error: `unpacked, the zip would be larger than ${Math.floor((lib.limit * 5) / 2)} bytes`
			} satisfies ErrorBody,
			413
		);
	}
	if (/empty/i.test(filename)) {
		return json(
			{
				error: 'no playable audio in the upload',
				skipped: [
					{ name: 'booklet.pdf', reason: 'unsupported_type' },
					{ name: 'cover.tiff', reason: 'unsupported_type' },
					{ name: '../../etc/passwd', reason: 'unsafe_path' }
				]
			} satisfies ErrorBody,
			422
		);
	}

	const stem = filename.replace(/\.[^.]+$/, '');
	const parts = stem.split(' - ').map((p) => p.trim());
	const forced = /dupe/i.test(filename);
	const added: AddedAlbum[] = [];

	const fingerprint = fingerprintOf(bytes, Buffer.concat(tail).subarray(-TAIL));
	if (isZip && !replace) {
		const before = importOf(fingerprint);
		if (before) {
			console.error(`  imported before, as ${before.filename}`);
			return conflict(before.albums[0].artist, before.albums[0].title, null);
		}
	}
	if (isZip) {
		const artist = parts.length > 1 ? parts[0] : 'Unknown Artist';
		const title = parts.length > 1 ? parts.slice(1).join(' - ') : stem;
		const titles = /multi/i.test(filename) ? [title, `${title} II`] : [title];
		const clash = titles.find(
			(t) => forced || local.some((a) => a.artist === artist && a.title === t)
		);
		if (clash !== undefined && !replace) return conflict(artist, clash, null);
		for (const t of titles) {
			const fresh = localAlbum(artist, t, 9, Math.floor(bytes / titles.length));
			const at = local.findIndex((a) => a.key === fresh.key);
			if (at >= 0) local[at] = fresh;
			else local.push(fresh);
			added.push({
				artist,
				title: t,
				tracks: fresh.tracks.length,
				server: LOCAL,
				id: `albums$${fresh.key}`,
				replaced: at >= 0
			});
		}
	} else {
		// `Artist - Album - 01 Title.flac`; anything else, by its own name.
		const [artist, title, track] =
			parts.length >= 3
				? [parts[0], parts[1], parts.slice(2).join(' - ')]
				: ['Unknown Artist', 'Unknown Album', stem];
		let album = local.find((a) => a.artist === artist && a.title === title);
		const had = album?.tracks.findIndex((t) => t.title === track) ?? -1;
		if ((had >= 0 || forced) && !replace) return conflict(artist, title, track);
		if (!album) {
			album = { ...localAlbum(artist, title, 0, 0, false), tracks: [] };
			local.push(album);
		}
		const t = localTrack(album.key, track);
		if (had >= 0) album.tracks[had] = t;
		else album.tracks.push(t);
		album.bytes += bytes;
		album.added = ++addedSeq;
		added.push({
			artist,
			title,
			tracks: 1,
			server: LOCAL,
			id: `albums$${album.key}`,
			replaced: had >= 0
		});
	}
	lib.free = Math.max(0, lib.free - bytes);
	if (isZip) {
		// Whatever zip made these albums before no longer describes them.
		for (const [fp, old] of imports) {
			const replaced = old.albums.some((o) =>
				added.some((a) => a.artist === o.artist && a.title === o.title)
			);
			if (replaced) imports.delete(fp);
		}
		imports.set(fingerprint, {
			filename,
			imported_at: Math.floor(Date.now() / 1000),
			albums: added.map((a) => ({ artist: a.artist, title: a.title }))
		});
	}

	const skipped: Skipped[] = !isZip
		? []
		: /skips/i.test(filename)
			? Array.from({ length: 14 }, (_, k) => ({
					name: `scans/page-${String(k + 1).padStart(2, '0')}.tiff`,
					reason: 'unsupported_type'
				}))
			: [
					{ name: 'booklet.pdf', reason: 'unsupported_type' },
					{ name: '../evil.txt', reason: 'unsafe_path' }
				];
	return json({ albums: added, skipped } satisfies UploadResult, 201);
}

const SERVERS: MediaServer[] = [
	{
		id: HOME_NAS,
		name: 'home-nas',
		host: '192.168.1.250',
		music_root: '64',
		origin: 'lan'
	},
	{
		id: MINI,
		name: 'Mini DLNA',
		host: '192.168.1.251',
		music_root: null,
		origin: 'lan'
	},
	...DEVICES.map((d) => ({
		id: `uuid:linkplay-${d.host.split('.')[3]}`,
		name: `${d.name}:USB Disk`,
		host: d.host,
		music_root: '1',
		origin: 'lan' as const
	})),
	{
		id: LOCAL,
		name: `${APP_NAME} on mock`,
		host: '127.0.0.1',
		music_root: '0',
		origin: 'local'
	}
];

function children(server: string, id: string): BrowseEntry[] | null {
	if (server === HOME_NAS) return nasChildren(id);
	if (server === MINI) return miniChildren(id);
	if (server === LOCAL) return localChildren(id);
	if (SERVERS.some((x) => x.id === server)) return usbChildren(id);
	throw new HttpError(404, `unknown server ${server}`);
}

// Same-host server first, like the real backend; otherwise stable order.
function serversFor(host: string | undefined): MediaServer[] {
	const listed = SERVERS.filter((x) => x.id !== LOCAL || lib.mode !== 'none');
	return [
		...listed.filter((x) => x.host === host),
		...listed.filter((x) => x.host !== host)
	];
}

// UPnP-style ids nest with `$`; the top level hangs off "0".
function parentOf(id: string): string {
	const i = id.lastIndexOf('$');
	return i < 0 ? '0' : id.slice(0, i);
}

function lookup(server: string, id: string): BrowseEntry | null {
	if (id === '0') {
		const name = SERVERS.find((s) => s.id === server)?.name ?? 'root';
		return entry('0', '-1', 'container', name, C_FOLDER);
	}
	return children(server, parentOf(id))?.find((e) => e.id === id) ?? null;
}

// ------------------------------------------------------------ player state

const PRESETS: Preset[] = [
	{
		number: 1,
		name: 'BBC Radio 6 Music',
		source: 'network',
		art_url: `${BASE}/mock/art/101.svg`
	},
	{
		number: 2,
		name: 'KEXP',
		source: 'network',
		art_url: `${BASE}/mock/art/102.svg`
	},
	{
		number: 3,
		name: 'Spotify: Discover Weekly',
		source: 'spotify',
		art_url: `${BASE}/mock/art/103.svg`
	},
	{ number: 4, name: 'NTS Radio 1', source: 'network', art_url: null },
	{ number: 5, name: 'Radio Paradise', source: null, art_url: null },
	{ number: 6, name: 'Preset 6', source: null, art_url: null }
];

interface Queue {
	tracks: ItemEntry[];
	index: number;
	title: string;
}

function blankPlayer(): PlayerState {
	return {
		transport: 'idle',
		title: null,
		artist: null,
		album: null,
		art_url: null,
		position_ms: 0,
		duration_ms: 0,
		volume: 35,
		muted: false,
		source: 'idle',
		quality: null,
		track_id: null
	};
}

const snap: Snapshot = {
	connection: { state: 'connected', device: { ...DEVICES[0] } },
	player: blankPlayer(),
	queue: null,
	web_url: BASE,
	discovery: 1
};

let queue: Queue | null = null;
let selected: DeviceInfo = DEVICES[0];
// Position is derived from (base, since) rather than the tick, so reads are
// accurate at any moment.
let base = 0;
let since = Date.now();

function setPos(ms: number): void {
	base = ms;
	since = Date.now();
	snap.player.position_ms = Math.floor(ms);
}

function isUsb(id: string): boolean {
	return id.startsWith('1$');
}

function queueInfo(): QueueInfo | null {
	return queue
		? { index: queue.index, len: queue.tracks.length, title: queue.title }
		: null;
}

function qualityFor(e: ItemEntry): Quality {
	if (isUsb(e.id)) return USB_QUALITY;
	return hashStr(e.id) % 4 === 0
		? { sample_rate_hz: 96000, bit_depth: 24, bitrate_kbps: null }
		: { sample_rate_hz: 44100, bit_depth: 16, bitrate_kbps: null };
}

function loadTrack(index: number): void {
	if (!queue) return;
	const e = queue.tracks[index];
	queue.index = index;
	const p = snap.player;
	p.title = e.title;
	p.artist = e.artist;
	p.album = e.album;
	// Ours, the WiiM reports the cover back absolute, on our own port.
	p.art_url = e.art_url?.startsWith('/') ? `${BASE}${e.art_url}` : e.art_url;
	p.duration_ms = e.duration_ms ?? 0;
	p.source = isUsb(e.id) ? 'usb' : 'dlna';
	p.quality = qualityFor(e);
	p.track_id = e.id;
	p.transport = 'playing';
	snap.queue = queueInfo();
	setPos(0);
}

function startQueue(tracks: ItemEntry[], index: number, title: string): void {
	queue = { tracks, index, title };
	loadTrack(index);
}

function sync(): void {
	const p = snap.player;
	// Frozen while the device is searching or lost.
	if (snap.connection.state !== 'connected') return;
	if (p.transport !== 'playing') return;
	// An optical input has no timeline at all.
	if (p.source === 'optical') return;
	let pos = base + (Date.now() - since);
	while (p.duration_ms > 0 && pos >= p.duration_ms) {
		const over = pos - p.duration_ms;
		if (queue && queue.index + 1 < queue.tracks.length) {
			loadTrack(queue.index + 1);
			pos = over;
			setPos(over);
		} else {
			p.transport = 'stopped';
			setPos(0);
			return;
		}
	}
	p.position_ms = Math.floor(pos);
}

function playPreset(n: number): void {
	const pr = PRESETS[n - 1];
	queue = null;
	snap.queue = null;
	Object.assign(snap.player, {
		transport: 'playing',
		title: pr.name,
		artist: null,
		album: null,
		art_url: pr.art_url,
		duration_ms: 0,
		source: pr.source ?? 'network',
		quality: null,
		track_id: null
	});
	setPos(0);
}

// ---------------------------------------------------------- per-device state

// Each WiiM keeps its own player and queue. The live `snap`/`queue`/clock
// globals belong to the selected device and are stashed here when switching;
// positions keep advancing because they derive from (base, since).
interface DevState {
	player: PlayerState;
	queue: Queue | null;
	base: number;
	since: number;
}
const states = new Map<string, DevState>();

function stash(host: string): void {
	states.set(host, { player: snap.player, queue, base, since });
}

function activate(host: string): void {
	const st = states.get(host);
	if (!st) return;
	snap.player = st.player;
	queue = st.queue;
	base = st.base;
	since = st.since;
	snap.queue = queueInfo();
	sync();
}

function fresh(volume: number): void {
	snap.player = blankPlayer();
	snap.player.volume = volume;
	queue = null;
	snap.queue = null;
	setPos(0);
}

function initDevices(): void {
	const [study, bedroom, tv, someone, library] = DEVICES.map((d) => d.host);
	fresh(28);
	startQueue(usbTracks(0, '1$7$1B'), 6, usbTitle(0));
	setPos(120000);
	stash(study);

	fresh(20);
	startQueue(albumTracks(2, '64$1$2'), 1, ALBUMS[2].title);
	snap.player.transport = 'paused';
	setPos(Math.floor(snap.player.duration_ms / 3));
	stash(bedroom);

	fresh(50);
	Object.assign(snap.player, {
		transport: 'playing',
		source: 'optical',
		quality: { sample_rate_hz: 48000, bit_depth: null, bitrate_kbps: null }
	});
	stash(tv);

	fresh(40);
	playPreset(1);
	stash(someone);

	fresh(15);
	stash(library);

	activate(study);
}

// ------------------------------------------------------------- broadcasting

interface Listener {
	send: (chunk: string) => void;
	/** Stops this listener's own timer; it is dropped from the set apart. */
	close: () => void;
}
const listeners = new Set<Listener>();

function fanOut(chunk: string): void {
	for (const l of [...listeners]) {
		try {
			l.send(chunk);
		} catch {
			l.close();
			listeners.delete(l);
		}
	}
}

function broadcast(): void {
	sync();
	fanOut(`data: ${JSON.stringify(snap)}\n\n`);
}

setInterval(() => {
	if (snap.player.transport === 'playing' && listeners.size > 0) broadcast();
}, 1000);
setInterval(() => fanOut(': keepalive\n\n'), 15000);

// ---------------------------------------------------------------- commands

function num(v: unknown, what: string): number {
	if (typeof v !== 'number' || !Number.isFinite(v)) {
		throw new HttpError(400, `${what} needs a numeric value`);
	}
	return v;
}

function parseCommand(v: unknown): Command {
	if (typeof v !== 'object' || v === null) {
		throw new HttpError(400, 'command must be a JSON object');
	}
	const o = v as Record<string, unknown>;
	switch (o.cmd) {
		case 'toggle':
		case 'play':
		case 'pause':
		case 'stop':
		case 'next':
		case 'prev':
		case 'toggle_mute':
			return { cmd: o.cmd };
		case 'volume':
		case 'volume_delta':
		case 'seek':
		case 'seek_delta':
		case 'preset':
			return { cmd: o.cmd, value: num(o.value, String(o.cmd)) };
		case 'mute':
			if (typeof o.value !== 'boolean') {
				throw new HttpError(400, 'mute needs a boolean value');
			}
			return { cmd: 'mute', value: o.value };
		default:
			throw new HttpError(400, `unknown cmd ${JSON.stringify(o.cmd)}`);
	}
}

/**
 * `device` names the WiiM the UI was showing. A request for any other is
 * refused (409) rather than sent to whichever is current by now: someone
 * else's speaker may be.
 */
function forDevice(body: unknown): void {
	const d = (body as Record<string, unknown> | null)?.device;
	if (d === undefined) return;
	if (typeof d !== 'string') {
		throw new HttpError(422, 'device: invalid type: expected a string');
	}
	const c = snap.connection;
	const cur = c.state === 'searching' ? null : c.device;
	if (cur && cur.host !== d) {
		throw new HttpError(
			409,
			`the device is ${cur.name} (${cur.host}) now, not ${d}`
		);
	}
}

function requireDevice(): void {
	if (snap.connection.state !== 'connected') {
		throw new HttpError(503, 'no device connected');
	}
}

function clamp(n: number, lo: number, hi: number): number {
	return Math.min(hi, Math.max(lo, n));
}

function apply(c: Command): void {
	sync();
	const p = snap.player;
	const restart = () => {
		p.transport = 'playing';
		setPos(0);
	};
	switch (c.cmd) {
		case 'toggle':
			if (p.transport === 'playing') {
				p.transport = 'paused';
				setPos(p.position_ms);
			} else if (p.transport === 'stopped') {
				restart();
			} else {
				p.transport = 'playing';
				setPos(p.position_ms);
			}
			break;
		case 'play':
			if (p.transport === 'stopped') restart();
			else {
				p.transport = 'playing';
				setPos(p.position_ms);
			}
			break;
		case 'pause':
			if (p.transport === 'playing') {
				p.transport = 'paused';
				setPos(p.position_ms);
			}
			break;
		case 'stop':
			p.transport = 'stopped';
			setPos(0);
			break;
		case 'next':
			if (queue) {
				if (queue.index + 1 < queue.tracks.length) loadTrack(queue.index + 1);
				else {
					p.transport = 'stopped';
					setPos(0);
				}
			}
			break;
		case 'prev':
			if (queue && p.position_ms <= 3000 && queue.index > 0) {
				loadTrack(queue.index - 1);
			} else if (queue || p.duration_ms > 0) restart();
			break;
		case 'volume':
			p.volume = clamp(Math.round(c.value), 0, 100);
			break;
		case 'volume_delta':
			p.volume = clamp(p.volume + Math.round(c.value), 0, 100);
			break;
		case 'mute':
			p.muted = c.value;
			break;
		case 'toggle_mute':
			p.muted = !p.muted;
			break;
		case 'seek':
			if (p.duration_ms > 0) setPos(clamp(c.value * 1000, 0, p.duration_ms));
			break;
		case 'seek_delta':
			if (p.duration_ms > 0) {
				setPos(clamp(p.position_ms + c.value * 1000, 0, p.duration_ms));
			}
			break;
		case 'preset': {
			const n = Math.round(c.value);
			if (n < 1 || n > PRESETS.length || n === 6) {
				throw new HttpError(502, `preset ${n} is empty`);
			}
			playPreset(n);
			break;
		}
	}
}

// -------------------------------------------------------------------- play

function isPlayable(e: BrowseEntry): e is ItemEntry {
	return e.kind === 'item' && e.playable;
}

function playFrom(server: string, id: string): void {
	const target = lookup(server, id);
	if (!target) throw new HttpError(404, `no such id ${id}`);
	let items: ItemEntry[];
	let start = 0;
	let title: string;
	if (target.kind === 'container') {
		items = (children(server, id) ?? []).filter(isPlayable);
		title = target.title;
		if (items.length === 0) {
			throw new HttpError(400, `nothing playable in ${target.title}`);
		}
	} else {
		const parent = parentOf(id);
		items = (children(server, parent) ?? []).filter(isPlayable);
		start = Math.max(
			0,
			items.findIndex((e) => e.id === id)
		);
		title = lookup(server, parent)?.title ?? 'Queue';
	}
	startQueue(items, start, title);
}

// ---------------------------------------------------------------- art / sse

function artSvg(n: number): string {
	const name = n < 100 ? ALBUMS[n]?.title : PRESETS[n - 101]?.name;
	const letter = Array.from(name ?? '?')[0];
	const hue = (n * 47) % 360;
	return (
		`<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 300 300">` +
		`<rect width="300" height="300" fill="hsl(${hue} 45% 38%)"/>` +
		`<text x="150" y="150" font-family="sans-serif" font-size="140" ` +
		`fill="#fff" fill-opacity=".85" text-anchor="middle" ` +
		`dominant-baseline="central">${letter.replace('&', '&amp;').replace('<', '&lt;')}</text>` +
		`</svg>`
	);
}

// As `SSE_IDLE_RESEND` in src/server.rs: with nothing new for this long, a
// stream repeats the snapshot. The page treats a longer silence as a dead
// stream, so without this it would reconnect over and over here.
const IDLE_RESEND_MS = 15_000;

// A client too slow to keep up (a stalled phone) gets the newest frame when
// it next reads, not a queue of every one it missed: the real stream is a
// watch channel, and every frame is the whole state anyway.
function events(): Response {
	const enc = new TextEncoder();
	let listener: Listener | null = null;
	let behind: string | null = null;
	let idle: ReturnType<typeof setTimeout> | undefined;
	const stream = new ReadableStream<Uint8Array>({
		start(controller) {
			const l: Listener = {
				close: () => clearTimeout(idle),
				send: (chunk) => {
					const room = controller.desiredSize;
					if (room === null) {
						// Closed or errored (a frame can arrive in the same tick as
						// the cancel): null is not "backed up", nothing will ever
						// read this stream again, so it must not re-arm its timer.
						l.close();
						listeners.delete(l);
						return;
					}
					if (room > 0) {
						controller.enqueue(enc.encode(chunk));
					} else if (chunk.startsWith('data:')) {
						behind = chunk;
					}
					// Counted per stream from its last frame, as the server
					// does; comments don't count, since the page never sees them.
					if (chunk.startsWith('data:')) {
						clearTimeout(idle);
						idle = setTimeout(resend, IDLE_RESEND_MS);
					}
				}
			};
			function resend(): void {
				sync();
				try {
					l.send(`data: ${JSON.stringify(snap)}\n\n`);
				} catch {
					// Gone without a cancel; `send` threw before re-arming.
					l.close();
					listeners.delete(l);
				}
			}
			listener = l;
			listeners.add(l);
			sync();
			l.send(`data: ${JSON.stringify(snap)}\n\n`);
		},
		pull(controller) {
			if (behind !== null) {
				controller.enqueue(enc.encode(behind));
				behind = null;
			}
		},
		cancel() {
			clearTimeout(idle);
			if (listener) listeners.delete(listener);
		}
	});
	return new Response(stream, {
		headers: {
			'content-type': 'text/event-stream',
			'cache-control': 'no-cache',
			'access-control-allow-origin': '*'
		}
	});
}

// ---------------------------------------------------------- sleevenote sync

interface SleevenoteMock {
	enabled: boolean;
	paired: SleevenotePaired | null;
	discovered: SleevenoteDiscovered | null;
	state: SleevenoteSyncState;
	progress: SleevenoteProgress | null;
	last_sync: SleevenoteSummary | null;
	error: string | null;
	syncRuns: number;
}

const sn: SleevenoteMock = {
	enabled: true,
	paired: null,
	discovered: {
		ip: '192.168.1.120',
		http_port: 8080,
		ftp_port: 2121,
		use_https: false,
		name: 'Sleevenote',
		device_id: 'sn-mock-001',
		version: '1.4.2',
		build_number: 412
	},
	state: 'idle',
	progress: null,
	last_sync: null,
	error: null,
	syncRuns: 0
};

function sleevenoteStatus(): SleevenoteStatus {
	const available = lib.mode === 'ok';
	if (!available) {
		return {
			available: false,
			paired: null,
			discovered: null,
			state: 'idle',
			progress: null,
			last_sync: null,
			error: null
		};
	}
	return {
		available: true,
		paired: sn.paired ? { ...sn.paired } : null,
		discovered: sn.discovered ? { ...sn.discovered } : null,
		state: sn.state,
		progress: sn.progress ? { ...sn.progress } : null,
		last_sync: sn.last_sync
			? { ...sn.last_sync, errors: [...sn.last_sync.errors] }
			: null,
		error: sn.error
	};
}

function requireSleevenoteAvailable(): void {
	if (lib.mode !== 'ok') {
		throw new HttpError(
			503,
			lib.mode === 'none'
				? `this ${APP_NAME} serves no library`
				: 'the library is read-only'
		);
	}
}

async function optionalJsonBody(
	req: Request
): Promise<Record<string, unknown>> {
	const text = (await req.text()).trim();
	if (!text) return {};
	let parsed: unknown;
	try {
		parsed = JSON.parse(text);
	} catch {
		throw new HttpError(400, 'malformed JSON');
	}
	if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) {
		throw new HttpError(400, 'body must be a JSON object');
	}
	return parsed as Record<string, unknown>;
}

function parseHostPort(
	raw: string,
	defaultPort: number
): { ip: string; port: number } {
	const trimmed = raw.trim();
	const idx = trimmed.lastIndexOf(':');
	if (idx > 0 && !trimmed.includes(']')) {
		const maybePort = Number(trimmed.slice(idx + 1));
		if (Number.isInteger(maybePort) && maybePort > 0 && maybePort < 65536) {
			return { ip: trimmed.slice(0, idx), port: maybePort };
		}
	}
	return { ip: trimmed, port: defaultPort };
}

function startMockSync(): void {
	sn.state = 'syncing';
	sn.error = null;
	sn.syncRuns++;
	const firstRun = sn.syncRuns === 1;
	const pullTotal = firstRun ? 2 : 0;
	const pushTotal = firstRun ? 3 : 0;
	sn.progress = {
		phase: 'connecting',
		current_item: sn.paired ? sn.paired.last_ip : null,
		pulled: 0,
		pushed: 0,
		verified: 0,
		skipped: 0,
		total_to_pull: pullTotal,
		total_to_push: pushTotal,
		phase_done: 0,
		phase_total: 0
	};

	const steps: Array<{ ms: number; run: () => void }> = [
		{
			ms: 500,
			run: () => {
				if (sn.state !== 'syncing' || !sn.progress) return;
				sn.progress.phase = 'scanning';
				sn.progress.current_item = 'comparing libraries';
			}
		},
		{
			ms: 1100,
			run: () => {
				if (sn.state !== 'syncing' || !sn.progress) return;
				if (pullTotal > 0) {
					sn.progress.phase = 'pulling';
					sn.progress.current_item =
						'Broadcast — Tender Buttons/01 I Found the F.flac';
					sn.progress.phase_done = 0;
					sn.progress.phase_total = pullTotal;
				}
			}
		},
		{
			ms: 1800,
			run: () => {
				if (sn.state !== 'syncing' || !sn.progress) return;
				if (pullTotal > 1) {
					sn.progress.phase = 'pulling';
					sn.progress.current_item =
						'Broadcast — Tender Buttons/02 Black Cat.flac';
					sn.progress.pulled = 1;
					sn.progress.phase_done = 1;
				}
			}
		},
		{
			ms: 2500,
			run: () => {
				if (sn.state !== 'syncing' || !sn.progress) return;
				if (pushTotal > 0) {
					sn.progress.phase = 'pushing';
					sn.progress.current_item = 'Björk — Homogenic/02 Jóga.flac';
					sn.progress.pulled = pullTotal;
					// As nems does: an upload that has ended moves the bar, but
					// nothing counts as pushed until it has been verified.
					sn.progress.phase_done = 1;
					sn.progress.phase_total = pushTotal;
				}
			}
		},
		{
			ms: 3200,
			run: () => {
				if (sn.state !== 'syncing' || !sn.progress) return;
				sn.progress.phase = 'verifying';
				sn.progress.current_item = null;
				sn.progress.verified = pullTotal + pushTotal;
				sn.progress.pulled = pullTotal;
				sn.progress.pushed = Math.max(0, pushTotal - 1);
				sn.progress.phase_done = sn.progress.pushed;
				sn.progress.phase_total = pushTotal;
			}
		},
		{
			ms: 3800,
			run: () => {
				if (sn.state !== 'syncing') return;
				const now = Math.floor(Date.now() / 1000);
				if (sn.paired) {
					sn.paired.last_synced_at = now;
					sn.paired.synced_tracks += pullTotal + pushTotal;
				}
				sn.state = 'idle';
				sn.progress = null;
				sn.last_sync = {
					finished_at: now,
					pulled: pullTotal,
					pushed: pushTotal,
					verified: pullTotal + pushTotal,
					deduplicated: firstRun ? 1 : 0,
					skipped: 0,
					failed: 0,
					errors: []
				};
			}
		}
	];

	for (const step of steps) {
		setTimeout(step.run, step.ms);
	}
}

async function sleevenoteRoute(
	req: Request,
	path: string
): Promise<Response | null> {
	if (path !== '/api/sleevenote' && !path.startsWith('/api/sleevenote/')) {
		return null;
	}
	if (!sn.enabled) {
		throw new HttpError(404, 'not found');
	}
	const m = req.method;
	if (m === 'GET' && path === '/api/sleevenote') {
		return json(sleevenoteStatus());
	}
	if (m === 'POST' && path === '/api/sleevenote/discover') {
		requireSleevenoteAvailable();
		if (sn.state === 'syncing') {
			throw new HttpError(409, 'sync already in progress');
		}
		const o = await optionalJsonBody(req);
		const rawHost = typeof o.host === 'string' && o.host.trim() ? o.host : null;
		const ftpPort = typeof o.ftp_port === 'number' ? o.ftp_port : 2121;
		sn.state = 'discovering';
		sn.error = null;
		await sleep(300);
		const target = rawHost
			? parseHostPort(rawHost, 8080)
			: { ip: '192.168.1.120', port: 8080 };
		sn.discovered = {
			ip: target.ip,
			http_port: target.port,
			ftp_port: ftpPort,
			use_https: false,
			name: 'Sleevenote',
			device_id: 'sn-mock-001',
			version: '1.4.2',
			build_number: 412
		};
		sn.state = 'idle';
		return json(sleevenoteStatus());
	}
	if (m === 'POST' && path === '/api/sleevenote/code') {
		requireSleevenoteAvailable();
		const o = await optionalJsonBody(req);
		const rawHost = typeof o.host === 'string' && o.host.trim() ? o.host : null;
		const ftpPort = typeof o.ftp_port === 'number' ? o.ftp_port : 2121;
		if (rawHost || !sn.discovered) {
			const target = rawHost
				? parseHostPort(rawHost, 8080)
				: { ip: '192.168.1.120', port: 8080 };
			sn.discovered = {
				ip: target.ip,
				http_port: target.port,
				ftp_port: ftpPort,
				use_https: false,
				name: 'Sleevenote',
				device_id: 'sn-mock-001',
				version: '1.4.2',
				build_number: 412
			};
		}
		sn.error = null;
		return json(sleevenoteStatus());
	}
	if (m === 'POST' && path === '/api/sleevenote/pair') {
		requireSleevenoteAvailable();
		if (sn.state === 'syncing') {
			throw new HttpError(409, 'sync already in progress');
		}
		const o = await optionalJsonBody(req);
		const code = str(o.code, 'code').trim();
		if (code === '000000') {
			sn.error = 'transfer code rejected by sleevenote';
			throw new HttpError(401, sn.error);
		}
		const rawHost = typeof o.host === 'string' && o.host.trim() ? o.host : null;
		const fallback = sn.discovered;
		if (!rawHost && !fallback) {
			throw new HttpError(
				400,
				'no sleevenote discovered — specify host or run discover first'
			);
		}
		const target = rawHost
			? parseHostPort(rawHost, fallback?.http_port ?? 8080)
			: { ip: fallback!.ip, port: fallback!.http_port };
		const ftpPort =
			typeof o.ftp_port === 'number'
				? o.ftp_port
				: (fallback?.ftp_port ?? 2121);
		await sleep(250);
		sn.paired = {
			device_id: fallback?.device_id ?? `sn-${hex8(hashStr(target.ip))}`,
			name: fallback?.name ?? 'Sleevenote',
			last_ip: target.ip,
			http_port: target.port,
			ftp_port: ftpPort,
			use_https: fallback?.use_https ?? false,
			paired_at: Math.floor(Date.now() / 1000),
			last_synced_at: null,
			synced_tracks: 0
		};
		sn.error = null;
		sn.syncRuns = 0;
		return json(sleevenoteStatus());
	}
	if (m === 'DELETE' && path === '/api/sleevenote/pair') {
		requireSleevenoteAvailable();
		if (sn.state === 'syncing') {
			throw new HttpError(409, 'cannot unpair while syncing');
		}
		sn.paired = null;
		sn.last_sync = null;
		sn.error = null;
		sn.syncRuns = 0;
		return json(sleevenoteStatus());
	}
	if (m === 'POST' && path === '/api/sleevenote/sync') {
		requireSleevenoteAvailable();
		if (!sn.paired) {
			throw new HttpError(400, 'no sleevenote paired');
		}
		if (sn.state === 'syncing') {
			throw new HttpError(409, 'sync already in progress');
		}
		const o = await optionalJsonBody(req);
		if (typeof o.host === 'string' && o.host.trim()) {
			const target = parseHostPort(o.host, sn.paired.http_port);
			sn.paired.last_ip = target.ip;
			sn.paired.http_port = target.port;
		}
		if (typeof o.ftp_port === 'number') {
			sn.paired.ftp_port = o.ftp_port;
		}
		startMockSync();
		return json(sleevenoteStatus(), 202);
	}
	return null;
}

// ----------------------------------------------------------------- routing

// The real backend proxies art; here we only fake the outcomes.
function artProxy(raw: string | null): Response {
	if (!raw) {
		throw new HttpError(
			400,
			'Failed to deserialize query string: missing field `url`'
		);
	}
	// Our own library's covers: relative, as browse hands them out, or
	// absolute on our own port, as the WiiM reports them back.
	const own = raw.startsWith('/')
		? raw
		: raw.startsWith(`${BASE}/media/art/`)
			? raw.slice(BASE.length)
			: null;
	if (own !== null) {
		const art = own.startsWith('/media/art/') ? localArt(own) : null;
		if (!art)
			throw new HttpError(404, `art: not an art URL ${APP_NAME} has shown`);
		return art;
	}
	let u: URL;
	try {
		u = new URL(raw);
	} catch {
		throw new HttpError(400, 'bad url');
	}
	if (u.protocol !== 'http:' && u.protocol !== 'https:') {
		throw new HttpError(400, 'bad url');
	}
	const svgHeaders = {
		'content-type': 'image/svg+xml',
		'access-control-allow-origin': '*'
	};
	if (u.hostname === '127.0.0.1') {
		const m = u.pathname.match(/^\/mock\/art\/(\d+)\.svg$/);
		if (m) return new Response(artSvg(Number(m[1])), { headers: svgHeaders });
		if (u.pathname.startsWith('/mock/art/')) {
			throw new HttpError(502, 'art fetch failed: 404');
		}
	}
	if (u.hostname.startsWith('192.168.')) {
		const h = hashStr(raw);
		const svg =
			`<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 300 300">` +
			`<rect width="300" height="300" fill="hsl(${h % 360} 40% 30%)"/>` +
			`<circle cx="150" cy="150" r="${60 + ((h >>> 9) % 50)}" ` +
			`fill="hsl(${(h >>> 3) % 360} 50% 50%)" fill-opacity=".6"/>` +
			`<text x="150" y="150" font-family="sans-serif" font-size="90" ` +
			`fill="#fff" fill-opacity=".8" text-anchor="middle" ` +
			`dominant-baseline="central">♪</text></svg>`;
		return new Response(svg, { headers: svgHeaders });
	}
	return new Response(null, {
		status: 302,
		headers: { location: raw, 'access-control-allow-origin': '*' }
	});
}

async function body(req: Request): Promise<unknown> {
	try {
		return await req.json();
	} catch {
		throw new HttpError(400, 'malformed JSON');
	}
}

function str(v: unknown, what: string): string {
	if (typeof v !== 'string' || v === '') {
		throw new HttpError(400, `missing ${what}`);
	}
	return v;
}

function setConn(mode: Connection['state']): void {
	if (mode === snap.connection.state) {
		broadcast();
		return;
	}
	sync();
	if (mode === 'searching') {
		stash(selected.host);
		snap.player = blankPlayer();
		queue = null;
		snap.queue = null;
		setPos(0);
		snap.connection = { state: 'searching' };
	} else {
		// Coming back from searching restores the stashed player.
		if (snap.connection.state === 'searching') activate(selected.host);
		const device = { ...selected };
		snap.connection =
			mode === 'lost'
				? {
						state: 'lost',
						device,
						error: `no response from ${device.host}: timed out after 3s`
					}
				: { state: 'connected', device };
		setPos(snap.player.position_ms);
	}
	broadcast();
}

async function route(req: Request, url: URL): Promise<Response> {
	const { pathname: path } = url;
	const m = req.method;
	if (m === 'OPTIONS') {
		return new Response(null, {
			status: 204,
			headers: {
				'access-control-allow-origin': '*',
				'access-control-allow-methods':
					'GET, POST, PUT, PATCH, DELETE, OPTIONS',
				'access-control-allow-headers': 'content-type'
			}
		});
	}
	const get = m === 'GET';
	const post = m === 'POST';

	if (get && path === '/api/state') {
		sync();
		return json(snap);
	}
	if (get && path === '/api/events') return events();
	if (post && path === '/api/cmd') {
		const o = await body(req);
		const c = parseCommand(o);
		forDevice(o);
		requireDevice();
		apply(c);
		broadcast();
		return noContent();
	}
	if (get && path === '/api/servers') {
		return json(serversFor(selected.host));
	}
	if (get && path === '/api/browse') {
		const server = url.searchParams.get('server');
		if (!server) throw new HttpError(400, 'missing server');
		const id = url.searchParams.get('id') || '0';
		const list = children(server, id);
		await sleep(id === '64$3' || id === '1$4' ? 700 : 150);
		if (!list) throw new HttpError(404, `no such container ${id}`);
		return json(list);
	}
	if (post && path === '/api/play') {
		const o = (await body(req)) as Record<string, unknown> | null;
		const server = str(o?.server, 'server');
		const id = str(o?.id, 'id');
		forDevice(o);
		requireDevice();
		playFrom(server, id);
		broadcast();
		return noContent();
	}
	if (get && path === '/api/library') return json(libraryInfo());
	if (post && path === '/api/library/rescan') {
		libraryInfo();
		await sleep(400);
		return json(libraryInfo());
	}
	if (post && path === '/api/library/upload') return upload(req, url);
	if (get && path.startsWith('/api/library/imports/')) {
		return imported(path.slice('/api/library/imports/'.length));
	}
	const playlists = await playlistRoute(req, path);
	if (playlists) return playlists;
	const sleevenote = await sleevenoteRoute(req, path);
	if (sleevenote) return sleevenote;
	if ((get || post) && path === '/mock/playlists') {
		const q = url.searchParams;
		if (q.get('reset') !== null) seedPlaylists();
		const delay = q.get('delay');
		if (delay !== null) pls.delay = intIn(delay, 0, 60_000) ?? pls.delay;
		const drop = q.get('drop');
		if (drop !== null) {
			const n = Number(drop);
			const r = pls.list.flatMap((p) => p.rows).find((x) => x.entry === n);
			if (!r) throw new HttpError(404, `no row ${drop}`);
			pls.gone.add(r.track);
		}
		return json({
			delay: pls.delay,
			playlists: pls.list.map((p) => ({
				id: p.id,
				name: p.name,
				rows: p.rows.map((r) => r.entry)
			}))
		});
	}
	if (get && path === '/api/presets') return json(PRESETS);
	if (get && path === '/api/devices') return json(DEVICES);
	if (post && path === '/api/device') {
		const o = (await body(req)) as Record<string, unknown> | null;
		const host = str(o?.host, 'host');
		const dev = DEVICES.find((d) => d.host === host);
		if (!dev) throw new HttpError(404, `unknown device ${host}`);
		const cur = snap.connection;
		if (cur.state === 'searching') selected = dev;
		else {
			sync();
			stash(selected.host);
			selected = dev;
			snap.connection =
				cur.state === 'lost'
					? { ...cur, device: { ...dev } }
					: { state: 'connected', device: { ...dev } };
			activate(dev.host);
		}
		broadcast();
		return noContent();
	}
	if (get && path === '/api/info') return json(serverInfo());
	if (get && path === '/api/version')
		return json({ version: '0.1.0-mock' } satisfies VersionInfo);
	if ((get || post) && path === '/mock/disconnect') {
		setConn('searching');
		return noContent();
	}
	if ((get || post) && path === '/mock/connect') {
		setConn('connected');
		return noContent();
	}
	if ((get || post) && path === '/mock/lost') {
		setConn('lost');
		return noContent();
	}
	if ((get || post) && path === '/mock/sleevenote') {
		const mode = url.searchParams.get('mode');
		if (mode !== null) {
			if (mode !== 'on' && mode !== 'off') {
				throw new HttpError(400, 'mode is on or off');
			}
			sn.enabled = mode === 'on';
		}
		return json({ enabled: sn.enabled });
	}
	if ((get || post) && path === '/mock/library') {
		const q = url.searchParams;
		const mode = q.get('mode');
		if (mode !== null) {
			if (mode !== 'ok' && mode !== 'none' && mode !== 'readonly') {
				throw new HttpError(400, 'mode is ok, none or readonly');
			}
			lib.mode = mode;
		}
		const early = q.get('early');
		if (early !== null) {
			if (early !== 'drain' && early !== 'close') {
				throw new HttpError(400, 'early is drain or close');
			}
			lib.early = early;
		}
		const free = q.get('free');
		if (free !== null) lib.free = parseSize(free);
		const limit = q.get('limit');
		if (limit !== null) lib.limit = parseSize(limit);
		return json(lib);
	}
	if (get && path.startsWith('/media/art/')) {
		const art = localArt(path);
		if (!art) throw new HttpError(404, 'not found');
		return art;
	}
	if (get && path === '/api/art') return artProxy(url.searchParams.get('url'));
	const art = get && path.match(/^\/mock\/art\/(\d+)\.svg$/);
	if (art) {
		return new Response(artSvg(Number(art[1])), {
			headers: {
				'content-type': 'image/svg+xml',
				'access-control-allow-origin': '*'
			}
		});
	}
	throw new HttpError(404, 'not found');
}

async function handle(req: Request): Promise<Response> {
	const url = new URL(req.url);
	let res: Response;
	try {
		res = await route(req, url);
	} catch (e) {
		res =
			e instanceof HttpError
				? json({ error: e.message } satisfies ErrorBody, e.status)
				: json({ error: String(e) } satisfies ErrorBody, 500);
	}
	console.error(`${req.method} ${url.pathname} ${res.status}`);
	return res;
}

// node:http adapter: IncomingMessage -> web Request, web Response ->
// ServerResponse (streamed, which SSE needs).
function toRequest(req: IncomingMessage, signal: AbortSignal): Request {
	const headers = new Headers();
	for (const [k, v] of Object.entries(req.headers)) {
		if (v === undefined) continue;
		for (const one of Array.isArray(v) ? v : [v]) headers.append(k, one);
	}
	const method = req.method ?? 'GET';
	const hasBody = method !== 'GET' && method !== 'HEAD';
	return new Request(
		`http://${req.headers.host ?? `127.0.0.1:${PORT}`}${req.url ?? '/'}`,
		{
			method,
			headers,
			signal,
			...(hasBody
				? {
						body: Readable.toWeb(req) as ReadableStream<Uint8Array>,
						duplex: 'half'
					}
				: {})
		}
	);
}

async function send(res: Response, out: ServerResponse): Promise<void> {
	const headers: Record<string, string | string[]> = {};
	for (const [k, v] of res.headers) {
		if (k !== 'set-cookie') headers[k] = v;
	}
	const cookies = res.headers.getSetCookie();
	if (cookies.length > 0) headers['set-cookie'] = cookies;
	out.writeHead(res.status, headers);
	if (!res.body) {
		out.end();
		return;
	}
	const reader = res.body.getReader();
	// A client that goes away cancels the stream, which stops SSE timers.
	out.on('close', () => void reader.cancel().catch(() => {}));
	try {
		for (;;) {
			const { done, value } = await reader.read();
			if (done) break;
			if (!out.write(value)) {
				await new Promise<void>((resolve) => {
					const done = () => {
						out.off('drain', done);
						out.off('close', done);
						resolve();
					};
					out.on('drain', done);
					out.on('close', done);
				});
			}
		}
	} catch {
		// Cancelled or aborted mid-stream: nothing left to send.
	}
	out.end();
}

initDevices();
seedPlaylists();

createServer((req, out) => {
	const ac = new AbortController();
	out.on('close', () => ac.abort());
	handle(toRequest(req, ac.signal))
		.then((res) => send(res, out))
		.catch((e) => {
			console.error(e);
			if (!out.headersSent) out.writeHead(500);
			out.end();
		});
}).listen(PORT, '127.0.0.1', () =>
	console.log(`mock ${APP_NAME} api on ${BASE}`)
);
