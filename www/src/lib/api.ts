/**
 * The nems HTTP API. The wire types are generated from `src/model.rs`
 * (`build.rs` writes `api.gen.ts` on every cargo build; it isn't in git)
 * and re-exported here, so the UI imports everything from `./api`. Switch
 * on a union's discriminant with `assertNever` in the default, so a variant
 * added on the Rust side fails `svelte-check` here instead of falling
 * through at runtime.
 *
 * Open sets (`Source`, `UpnpClass`) carry `(string & {})`: the known names
 * still autocomplete and narrow, and anything new arrives as its raw string.
 */

import type {
	AddEntries,
	AddedAlbum,
	ArtQuery,
	BrowseEntry,
	BrowseQuery,
	CmdRequest,
	Command,
	Conflict,
	Connection,
	DeviceInfo,
	DeviceRequest,
	EntryId,
	EntryOrder,
	ErrorBody,
	Host,
	ImportStatus,
	LibraryInfo,
	MediaServer,
	NewPlaylist,
	ObjectId,
	PlayRequest,
	PlayerState,
	Playlist,
	PlaylistId,
	PlaylistList,
	PlaylistName,
	Preset,
	RenamePlaylist,
	ServerId,
	ServerInfo,
	Skipped,
	SleevenotePairRequest,
	SleevenoteStatus,
	SleevenoteSyncRequest,
	Snapshot,
	Source,
	UploadQuery,
	UploadResult,
	UpnpClass,
	VersionInfo
} from './api.gen';
import { APP_NAME } from './app';
import { fingerprint } from './fingerprint';

export type {
	AddEntries,
	AddedAlbum,
	ArtQuery,
	BrowseEntry,
	BrowseQuery,
	CmdRequest,
	Command,
	Conflict,
	Connection,
	DeviceInfo,
	DeviceRequest,
	EntryId,
	EntryOrder,
	ErrorBody,
	Host,
	ImportStatus,
	ImportedAlbum,
	ImportedZip,
	LibraryInfo,
	LibraryStats,
	MediaServer,
	NewPlaylist,
	ObjectId,
	PlayRequest,
	PlayerState,
	Playlist,
	PlaylistEntry,
	PlaylistId,
	PlaylistList,
	PlaylistName,
	PlaylistSummary,
	Preset,
	Quality,
	QueueInfo,
	RenamePlaylist,
	ServerId,
	ServerInfo,
	ServerOrigin,
	SkipReason,
	Skipped,
	SleevenoteDiscovered,
	SleevenotePaired,
	SleevenotePairRequest,
	SleevenoteProgress,
	SleevenoteStatus,
	SleevenoteSummary,
	SleevenoteSyncRequest,
	SleevenoteSyncState,
	Snapshot,
	Source,
	Transport,
	UploadQuery,
	UploadResult,
	UpnpClass,
	VersionInfo,
	Volume
} from './api.gen';

export function assertNever(x: never): never {
	throw new Error(`unexpected variant: ${JSON.stringify(x)}`);
}

/** An open set's named members: the union without its `(string & {})`. */
type Known<T> = T extends string ? (string extends T ? never : T) : never;

/**
 * `members`, once it lists exactly the members of `T`: one missing (a
 * variant added on the Rust side) or one `T` lacks fails svelte-check.
 */
function exactly<T extends string>() {
	return <const A extends readonly T[]>(
		members: A &
			([T] extends [A[number]] ? unknown : { missing: Exclude<T, A[number]> })
	): A => members;
}

export type KnownSource = Known<Source>;
const KNOWN_SOURCES = exactly<KnownSource>()([
	'usb',
	'spotify',
	'airplay',
	'dlna',
	'network',
	'tidal',
	'qobuz',
	'line_in',
	'bluetooth',
	'optical',
	'coaxial',
	'hdmi',
	'usb_dac',
	'idle'
]);

export type KnownClass = Known<UpnpClass>;
const KNOWN_CLASSES = exactly<KnownClass>()([
	'album',
	'artist',
	'genre',
	'playlist',
	'folder',
	'track',
	'audio',
	'video',
	'image'
]);

export function isKnownSource(s: Source): s is KnownSource {
	return (KNOWN_SOURCES as readonly string[]).includes(s);
}

export function isKnownClass(c: UpnpClass): c is KnownClass {
	return (KNOWN_CLASSES as readonly string[]).includes(c);
}

/** `BrowseEntry`'s variants, for code that has already narrowed on `kind`. */
export type ContainerEntry = Extract<BrowseEntry, { kind: 'container' }>;
export type ItemEntry = Extract<BrowseEntry, { kind: 'item' }>;

/** What an upload collided with, as one value to branch on. */
export type Collision =
	| { kind: 'album'; artist: string; album: string }
	| { kind: 'track'; artist: string; album: string; track: string };

/** How one upload ended. */
export type UploadOutcome =
	| { kind: 'added'; result: UploadResult }
	/** 409: it's in the library already; send it again with `replace`. */
	| { kind: 'conflict'; collision: Collision }
	/** 422 with `skipped`: nothing in the upload was audio nems indexes. */
	| { kind: 'no_audio'; message: string; skipped: Skipped[] }
	/**
	 * The connection broke before any answer. nems is down, or it refused
	 * early and hung up while the browser was still sending: browsers
	 * report both the same way, so ask `/api/library` which.
	 */
	| { kind: 'unreachable' }
	| { kind: 'failed'; status: number; message: string }
	| { kind: 'cancelled' };

/** Why nems refused a playlist call, as one value to branch on. */
export type PlaylistProblem =
	/** 404: the playlist, or a track being added, isn't there any more. */
	| 'gone'
	/** 422: a bad name, or an order made from a stale copy of the playlist. */
	| 'rejected'
	/** 503: the library is read-only on the server. */
	| 'read_only'
	/** No answer at all. */
	| 'unreachable'
	| 'failed';

/** The device behind a connection, if there is one. */
export function connectedDevice(c: Connection): DeviceInfo | null {
	switch (c.state) {
		case 'searching':
			return null;
		case 'connected':
		case 'lost':
			return c.device;
		default:
			return assertNever(c);
	}
}

/** How a call failed, as one value to branch on beside `status`. */
export type ApiErrorKind =
	/** No answer at all (`status` 0). */
	| 'unreachable'
	/** nems, or something in front of it, answered with an error status. */
	| 'refused'
	/**
	 * A 2xx whose body was not JSON: a captive portal or proxy answering in
	 * nems's place. `status` is the 2xx it came with, never 0.
	 */
	| 'malformed';

export class ApiError extends Error {
	constructor(
		message: string,
		readonly status: number,
		readonly kind: ApiErrorKind = status === 0 ? 'unreachable' : 'refused'
	) {
		super(message);
		this.name = 'ApiError';
	}
}

/**
 * A 409 from `/api/cmd` or `/api/play`: the device switched (here, in the
 * TUI, anywhere) between the user acting on one and the request arriving,
 * and nems refused rather than act on the other. Nothing was sent.
 */
export class DeviceChanged extends ApiError {
	constructor(readonly sentFor: Host) {
		super('device changed — nothing sent', 409);
		this.name = 'DeviceChanged';
	}
}

/** A refused playlist call; `problem` says what to do about it. */
export class PlaylistError extends ApiError {
	readonly problem: PlaylistProblem;
	constructor(message: string, status: number, kind?: ApiErrorKind) {
		super(message, status, kind);
		this.name = 'PlaylistError';
		this.problem = playlistProblem(status);
	}
}

function playlistProblem(status: number): PlaylistProblem {
	switch (status) {
		case 0:
			return 'unreachable';
		case 404:
			return 'gone';
		case 422:
			return 'rejected';
		case 503:
			return 'read_only';
		default:
			return 'failed';
	}
}

type Method = 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE';

async function request<T>(
	method: Method,
	path: string,
	body?: unknown,
	signal?: AbortSignal
): Promise<T> {
	let res: Response;
	try {
		res = await fetch(path, {
			method,
			headers: body === undefined ? {} : { 'content-type': 'application/json' },
			body: body === undefined ? undefined : JSON.stringify(body),
			signal
		});
	} catch (e) {
		if (e instanceof DOMException && e.name === 'AbortError') throw e;
		throw new ApiError(`${APP_NAME} is unreachable`, 0);
	}

	if (!res.ok) {
		// The contract is `{"error": "..."}`, but a proxy, or a framework
		// rejection that never reached our handler, can answer in plain text.
		const text = await res.text().catch(() => '');
		let message = text.trim() || `${res.status} ${res.statusText}`;
		try {
			const parsed = JSON.parse(text) as Partial<ErrorBody>;
			if (typeof parsed.error === 'string') message = parsed.error;
		} catch {
			// not JSON; keep the text
		}
		throw new ApiError(message, res.status);
	}

	// An empty body (a 204 among them) is a call with nothing to say. The
	// connection can still drop while it is read, which is as unreachable
	// as it dropping before the answer.
	let text: string;
	try {
		text = await res.text();
	} catch (e) {
		if (e instanceof DOMException && e.name === 'AbortError') throw e;
		throw new ApiError(`${APP_NAME} is unreachable`, 0);
	}
	if (!text) return undefined as T;
	try {
		return JSON.parse(text) as T;
	} catch {
		throw new ApiError(
			`unexpected reply from ${APP_NAME}`,
			res.status,
			'malformed'
		);
	}
}

const q = encodeURIComponent;

function queryString<T extends object>(params: T): string {
	const out: string[] = [];
	for (const [k, v] of Object.entries(params)) {
		if (v === undefined || v === false) continue;
		out.push(`${q(k)}=${q(String(v))}`);
	}
	return out.join('&');
}

/** A playlist call; any refusal comes back as a `PlaylistError`. */
async function playlistCall<T>(
	method: Method,
	path: string,
	body?: unknown
): Promise<T> {
	try {
		return await request<T>(method, path, body);
	} catch (e) {
		if (e instanceof ApiError)
			throw new PlaylistError(e.message, e.status, e.kind);
		throw e;
	}
}

/**
 * A command or a play, for the device the user was looking at: `device` is
 * that device's `host`, and nems answers 409 rather than act on another.
 * Required, so nothing can be sent to "whichever is current by then".
 */
async function control(
	path: string,
	body: CmdRequest | PlayRequest,
	device: Host
) {
	try {
		await request<void>('POST', path, body);
	} catch (e) {
		if (e instanceof ApiError && e.status === 409)
			throw new DeviceChanged(device);
		throw e;
	}
}

export const api = {
	state: (signal?: AbortSignal) =>
		request<Snapshot>('GET', '/api/state', undefined, signal),
	/** `device`: the `host` of the WiiM the command is for. */
	cmd: (device: Host, command: Command) =>
		control('/api/cmd', { ...command, device } satisfies CmdRequest, device),
	servers: () => request<MediaServer[]>('GET', '/api/servers'),
	browse: (server: ServerId, id: ObjectId, signal?: AbortSignal) =>
		request<BrowseEntry[]>(
			'GET',
			`/api/browse?${queryString({ server, id } satisfies BrowseQuery)}`,
			undefined,
			signal
		),
	/** `device`: the `host` of the WiiM to play on. */
	play: (device: Host, server: ServerId, id: ObjectId) =>
		control('/api/play', { server, id, device } satisfies PlayRequest, device),
	library: () => request<LibraryInfo>('GET', '/api/library'),
	rescan: () => request<LibraryInfo>('POST', '/api/library/rescan'),
	/** `fingerprint`: of a zip, as `fingerprint.ts` works it out. */
	imported: (fingerprint: string) =>
		request<ImportStatus>('GET', `/api/library/imports/${fingerprint}`),
	presets: () => request<Preset[]>('GET', '/api/presets'),
	devices: () => request<DeviceInfo[]>('GET', '/api/devices'),
	selectDevice: (host: Host) =>
		request<void>('POST', '/api/device', { host } satisfies DeviceRequest),
	version: () => request<VersionInfo>('GET', '/api/version'),
	info: () => request<ServerInfo>('GET', '/api/info'),
	eventsUrl: '/api/events',

	/** A 404 here (a plain `ApiError`) means this nems serves no library. */
	playlists: () => request<PlaylistList>('GET', '/api/playlists'),
	playlist: (id: PlaylistId) =>
		playlistCall<Playlist>('GET', `/api/playlists/${id}`),
	/** `ids`: what to start it with, as `addToPlaylist` takes them. */
	createPlaylist: (name: PlaylistName, ids?: ObjectId[]) =>
		playlistCall<Playlist>(
			'POST',
			'/api/playlists',
			(ids === undefined ? { name } : { name, ids }) satisfies NewPlaylist
		),
	renamePlaylist: (id: PlaylistId, name: PlaylistName) =>
		playlistCall<Playlist>('PATCH', `/api/playlists/${id}`, {
			name
		} satisfies RenamePlaylist),
	deletePlaylist: (id: PlaylistId) =>
		playlistCall<void>('DELETE', `/api/playlists/${id}`),
	/**
	 * Local library object ids, as `browse` returns them: a track appends
	 * itself, a container every track beneath it. All or nothing.
	 */
	addToPlaylist: (id: PlaylistId, ids: ObjectId[]) =>
		playlistCall<Playlist>('POST', `/api/playlists/${id}/entries`, {
			ids
		} satisfies AddEntries),
	/** The new order of `entry` ids; rows left out are removed. */
	setPlaylistEntries: (id: PlaylistId, entries: EntryId[]) =>
		playlistCall<Playlist>('PUT', `/api/playlists/${id}/entries`, {
			entries
		} satisfies EntryOrder),

	sleevenote: () => request<SleevenoteStatus>('GET', '/api/sleevenote'),
	sleevenoteDiscover: (req?: SleevenoteSyncRequest) =>
		request<SleevenoteStatus>(
			'POST',
			'/api/sleevenote/discover',
			req ?? { host: null, ftp_port: null }
		),
	sleevenoteCode: (req?: SleevenoteSyncRequest) =>
		request<SleevenoteStatus>(
			'POST',
			'/api/sleevenote/code',
			req ?? { host: null, ftp_port: null }
		),
	sleevenotePair: (req: SleevenotePairRequest) =>
		request<SleevenoteStatus>('POST', '/api/sleevenote/pair', req),
	sleevenoteUnpair: () =>
		request<SleevenoteStatus>('DELETE', '/api/sleevenote/pair'),
	sleevenoteSync: (req?: SleevenoteSyncRequest) =>
		request<SleevenoteStatus>(
			'POST',
			'/api/sleevenote/sync',
			req ?? { host: null, ftp_port: null }
		)
};

/**
 * The Content-Type an upload is sent with. A zip is known by name or by the
 * type the browser guessed (Windows says `application/x-zip-compressed`,
 * and some browsers say nothing at all, hence the name first). It must
 * never be multipart or text/plain: the server refuses the CORS-"simple"
 * types on purpose, so a cross-site page can't post here.
 */
export function uploadContentType(file: File): string {
	if (isZip(file)) return 'application/zip';
	return file.type.startsWith('audio/')
		? file.type
		: 'application/octet-stream';
}

/**
 * A zip by name, or by the type the browser gave it (a download saved
 * without an extension is still one): the one reading `uploadable` and
 * `uploadContentType` share, so a file that is let through as a zip is
 * also checked against the imports and sent as one. A file named exactly
 * ".zip" has no extension, so by name it is no zip. The server sniffs the
 * signature in the end (`UploadKind` in src/ingest.rs); this only decides
 * what the page does before sending.
 */
export function isZip(file: File): boolean {
	return (
		extension(file.name) === 'zip' ||
		file.type === 'application/zip' ||
		file.type === 'application/x-zip-compressed'
	);
}

/** What nems indexes (`AudioFormat::from_ext`), by extension. */
const AUDIO_EXTENSIONS = [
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

/**
 * The file picker's filter. The extensions are spelled out because iOS
 * doesn't count FLAC as `audio/*`.
 */
export const UPLOAD_ACCEPT = [
	'.zip',
	'audio/*',
	...AUDIO_EXTENSIONS.map((e) => `.${e}`)
].join(',');

/**
 * A file name's extension in ASCII lower case, as `extension()` in
 * src/library.rs reads it: after the last dot, and only when something
 * comes before that dot and after it (".flac" and "song." have none).
 */
export function extension(name: string): string | undefined {
	const dot = name.lastIndexOf('.');
	if (dot <= 0 || dot === name.length - 1) return undefined;
	return name.slice(dot + 1).replace(/[A-Z]/g, (c) => c.toLowerCase());
}

/**
 * Worth sending at all: a zip, or audio by name or by type. Anything else
 * (a dropped cover.jpg, a folder's notes.txt) would only come back 415.
 */
export function uploadable(file: File): boolean {
	const ext = extension(file.name);
	return (
		isZip(file) ||
		(ext !== undefined && AUDIO_EXTENSIONS.includes(ext)) ||
		file.type.startsWith('audio/')
	);
}

/**
 * What this zip collides with when nems imported it before and still has
 * every album it made: asked by fingerprint, before a byte of it is sent.
 * `null` when it didn't, and whenever that can't be told (the file can't
 * be read, nems doesn't answer): the upload itself is then the question.
 */
export async function alreadyImported(file: File): Promise<Collision | null> {
	try {
		const { imported } = await api.imported(await fingerprint(file));
		const first = imported?.albums[0];
		return first
			? { kind: 'album', artist: first.artist, album: first.title }
			: null;
	} catch {
		return null;
	}
}

export interface UploadHandle {
	done: Promise<UploadOutcome>;
	abort: () => void;
}

export interface UploadHooks {
	replace: boolean;
	onProgress: (loaded: number, total: number) => void;
	/** Every byte is out; the server is unpacking and indexing. */
	onSent: () => void;
}

/**
 * How long an upload may go without a byte leaving before the page gives it
 * up as unreachable. On a home network bytes stop for this long only when
 * the connection is gone (the wifi dropped, nems stopped), which a browser
 * can take minutes to notice by itself. It is not `xhr.timeout`, which
 * limits the whole request: a 4 GB album takes as long as it takes, and so
 * does nems unpacking it once every byte is out. The server gives up on a
 * body gone quiet too (`body_idle` in src/ingest.rs, 60s).
 */
export const UPLOAD_STALL_MS = 30_000;

/**
 * Upload one file as the raw request body. XHR rather than fetch, which has
 * no upload progress. The promise never rejects.
 */
export function uploadFile(file: File, hooks: UploadHooks): UploadHandle {
	const xhr = new XMLHttpRequest();
	const url = `/api/library/upload?${queryString({
		filename: file.name,
		replace: hooks.replace
	} satisfies UploadQuery)}`;
	const done = new Promise<UploadOutcome>((resolve) => {
		// Only while bytes are still going out: see UPLOAD_STALL_MS.
		let sending = true;
		let stall: ReturnType<typeof setTimeout> | undefined;
		const settle = (outcome: UploadOutcome) => {
			sending = false;
			clearTimeout(stall);
			resolve(outcome);
		};
		const watch = () => {
			clearTimeout(stall);
			if (!sending) return;
			stall = setTimeout(() => {
				// Settled first, so the abort below isn't read as a cancel.
				settle({ kind: 'unreachable' });
				xhr.abort();
			}, UPLOAD_STALL_MS);
		};
		xhr.upload.onprogress = (e) => {
			watch();
			if (e.lengthComputable) hooks.onProgress(e.loaded, e.total);
		};
		xhr.upload.onload = () => {
			sending = false;
			clearTimeout(stall);
			hooks.onSent();
		};
		xhr.onabort = () => settle({ kind: 'cancelled' });
		xhr.onerror = () => settle({ kind: 'unreachable' });
		xhr.onload = () => settle(outcomeOf(xhr.status, xhr.responseText));
		xhr.open('POST', url);
		xhr.setRequestHeader('Content-Type', uploadContentType(file));
		xhr.send(file);
		watch();
	});
	return { done, abort: () => xhr.abort() };
}

export function outcomeOf(status: number, text: string): UploadOutcome {
	let parsed: unknown;
	try {
		parsed = JSON.parse(text);
	} catch {
		parsed = undefined;
	}
	if (status === 201) {
		const ok = (parsed ?? {}) as Partial<UploadResult>;
		if (Array.isArray(ok.albums)) {
			return {
				kind: 'added',
				result: {
					albums: ok.albums,
					skipped: Array.isArray(ok.skipped) ? ok.skipped : []
				}
			};
		}
		return {
			kind: 'failed',
			status,
			message: `unexpected reply from ${APP_NAME}`
		};
	}
	const err = (parsed ?? {}) as Partial<ErrorBody>;
	const message =
		typeof err.error === 'string'
			? err.error
			: text.trim() || `error ${status}`;
	if (status === 409) {
		const collision = collisionOf(err.conflict);
		if (collision) return { kind: 'conflict', collision };
	}
	if (status === 422 && Array.isArray(err.skipped)) {
		return { kind: 'no_audio', message, skipped: err.skipped };
	}
	return { kind: 'failed', status, message };
}

export function collisionOf(raw: unknown): Collision | null {
	const c = (raw ?? {}) as Partial<Record<keyof Conflict, unknown>>;
	if (typeof c.artist !== 'string') return null;
	const album = typeof c.title === 'string' ? c.title : '';
	return typeof c.track === 'string'
		? { kind: 'track', artist: c.artist, album, track: c.track }
		: { kind: 'album', artist: c.artist, album };
}

/**
 * Album art always goes through the server: a WiiM serves its USB library's
 * covers over self-signed https, which no browser will load directly. The
 * backend proxies LAN hosts and redirects anything external.
 */
export function artSrc(url: string): string {
	return `/api/art?${queryString({ url } satisfies ArtQuery)}`;
}

export function errorMessage(e: unknown): string {
	if (e instanceof Error) return e.message;
	return String(e);
}
