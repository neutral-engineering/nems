/**
 * This nems's playlists, as one list for the playlists section and the
 * library's "add" alike, so a change made through either shows in both.
 * Every change also tells the library browser (`libraryChanged`): its
 * "Playlists" folder is the same data, served over ContentDirectory.
 *
 * Nothing pushes changes made elsewhere (another tab, the TUI); the views
 * ask again when they're opened or the page comes back into focus.
 */

import {
	api,
	ApiError,
	assertNever,
	errorMessage,
	type Playlist,
	type PlaylistSummary
} from './api';
import { libraryChanged, libraryNav } from './libraryNav.svelte';

export type Shelf =
	/** Asking for the first time. */
	| { kind: 'loading' }
	/** This nems serves no library, so it has no playlists either. */
	| { kind: 'none' }
	/** The first ask failed; nothing to show. */
	| { kind: 'failed'; error: string }
	/**
	 * `writable` false: the library is read-only, and has no playlists.
	 * `error`: the last refresh failed, and the list is from before it.
	 */
	| {
			kind: 'ready';
			writable: boolean;
			playlists: PlaylistSummary[];
			error: string | null;
	  };

/**
 * What the server keeps of a name: `PlaylistName::new` in `src/model.rs`.
 * Control characters (Cc) and the noncharacters U+FFFE and U+FFFF (XML
 * forbids them, and names end up in DIDL) are dropped, then the ends are
 * trimmed by Unicode White_Space. `String.prototype.trim` is not used: it
 * also trims U+FEFF, which Rust keeps.
 */
export function cleanName(raw: string): string {
	return raw
		.replace(/[\p{Cc}\u{FFFE}\u{FFFF}]/gu, '')
		.replace(/^\p{White_Space}+|\p{White_Space}+$/gu, '');
}

/**
 * The inputs have no `maxlength`: it counts UTF-16 units, so it would stop
 * a 150-emoji name the server takes, and what is typed is cleaned before it
 * is counted anyway. `checkName` says "too long" instead.
 */
export const NAME_MAX = 200;

/**
 * What a typed name comes to, as the server would judge it. A value rather
 * than a boolean so the page can say why a button is disabled.
 */
export type NameCheck =
	| { kind: 'ok'; name: string }
	| { kind: 'empty' }
	| { kind: 'too_long'; length: number; max: number };

/** Characters, not UTF-16 units, after cleaning: as `PlaylistName::new`. */
export function checkName(raw: string): NameCheck {
	const name = cleanName(raw);
	const length = Array.from(name).length;
	if (length === 0) return { kind: 'empty' };
	if (length > NAME_MAX) return { kind: 'too_long', length, max: NAME_MAX };
	return { kind: 'ok', name };
}

/** The name when it is acceptable, else null. */
export function validName(raw: string): string | null {
	const check = checkName(raw);
	return check.kind === 'ok' ? check.name : null;
}

/**
 * Why a name is refused, for beside its input. Nothing for an empty name:
 * an empty box needs no scolding, the button is just off.
 */
export function nameProblem(check: NameCheck): string | null {
	switch (check.kind) {
		case 'ok':
		case 'empty':
			return null;
		case 'too_long':
			return `too long: ${check.length} characters, at most ${check.max}`;
		default:
			return assertNever(check);
	}
}

class Playlists {
	shelf = $state.raw<Shelf>({ kind: 'loading' });
	/**
	 * The `libraryNav.changed` count this store's own last change made. A
	 * view reacting to that count needn't ask for the list: this did.
	 */
	ownChange = 0;

	private asking: Promise<void> | null = null;
	private again = false;
	private asked = false;

	/** Playlists can be made and changed here. */
	get writable(): boolean {
		return this.shelf.kind === 'ready' && this.shelf.writable;
	}

	get list(): PlaylistSummary[] {
		return this.shelf.kind === 'ready' ? this.shelf.playlists : [];
	}

	/** The list, once: for views that only need it to exist. */
	ensure(): Promise<void> {
		return this.asked ? (this.asking ?? Promise.resolve()) : this.refresh();
	}

	/**
	 * The list again. One request at a time; asked again while one is out,
	 * it asks once more after, so a change made meanwhile is never missed.
	 */
	refresh(): Promise<void> {
		this.asked = true;
		if (this.asking) {
			this.again = true;
			return this.asking;
		}
		this.asking = (async () => {
			try {
				do {
					this.again = false;
					await this.fetch();
				} while (this.again);
			} finally {
				this.asking = null;
			}
		})();
		return this.asking;
	}

	private async fetch() {
		try {
			const s = await api.playlists();
			this.shelf = {
				kind: 'ready',
				writable: s.writable,
				playlists: s.playlists,
				error: null
			};
		} catch (e) {
			if (e instanceof ApiError && e.status === 404) {
				this.shelf = { kind: 'none' };
				return;
			}
			const error = errorMessage(e);
			this.shelf =
				this.shelf.kind === 'ready'
					? { ...this.shelf, error }
					: { kind: 'failed', error };
		}
	}

	/** After any change made here: the list again, and the library's view. */
	private changed() {
		libraryChanged();
		this.ownChange = libraryNav.changed;
		void this.refresh();
	}

	private async change<T>(work: Promise<T>): Promise<T> {
		const result = await work;
		this.changed();
		return result;
	}

	// Each throws `PlaylistError` when refused; see its `problem`.

	create(name: string, ids?: string[]): Promise<Playlist> {
		return this.change(api.createPlaylist(name, ids));
	}

	rename(id: number, name: string): Promise<Playlist> {
		return this.change(api.renamePlaylist(id, name));
	}

	remove(id: number): Promise<void> {
		return this.change(api.deletePlaylist(id));
	}

	append(id: number, ids: string[]): Promise<Playlist> {
		return this.change(api.addToPlaylist(id, ids));
	}

	/** The rows in this order; rows left out are removed. */
	reorder(id: number, entries: number[]): Promise<Playlist> {
		return this.change(api.setPlaylistEntries(id, entries));
	}
}

export const playlists = new Playlists();
