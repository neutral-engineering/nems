/**
 * How add-music and playlists talk to the library browser (and to each
 * other): "show me this album" and "the local library changed". Counters,
 * not callbacks, so a view reacts whenever it is ready (the browser may
 * still be loading servers).
 */

export interface AlbumTarget {
	server: string;
	id: string;
	title: string;
	/** Distinguishes two requests for the same album. */
	seq: number;
}

export const libraryNav = $state<{
	target: AlbumTarget | null;
	changed: number;
}>({ target: null, changed: 0 });

let seq = 0;

export function openAlbum(server: string, id: string, title: string) {
	libraryNav.target = { server, id, title, seq: ++seq };
}

/**
 * The local library changed (albums uploaded or rescanned, a playlist made
 * or edited): drop what was cached of it, and show it again.
 */
export function libraryChanged() {
	libraryNav.changed++;
}
