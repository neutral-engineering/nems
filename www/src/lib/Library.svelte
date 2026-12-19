<script lang="ts">
	import { onMount, tick, untrack } from 'svelte';
	import { APP_NAME, storageKey } from './app';
	import {
		api,
		ApiError,
		artSrc,
		assertNever,
		errorMessage,
		isKnownClass,
		type BrowseEntry,
		type ContainerEntry,
		type ItemEntry,
		type MediaServer
	} from './api';
	import AddToPlaylist, { type AddTarget } from './AddToPlaylist.svelte';
	import Disclosure from './Disclosure.svelte';
	import { classPlural, countOf, formatDuration } from './format';
	import { libraryNav } from './libraryNav.svelte';
	import { live } from './live.svelte';
	import { flash, report } from './notice.svelte';
	import PickList from './PickList.svelte';
	import { playlists } from './playlists.svelte';
	import { coalesced } from './util';

	interface Crumb {
		id: string;
		title: string;
		/** Where the listing was when we left it, to come back to. */
		scroll?: number;
		limit?: number;
		filter?: string;
	}

	/** Where the user was, as kept in localStorage. */
	interface Saved {
		picked: string | null;
		server: string;
		trail: Crumb[];
	}

	/**
	 * - `navigate`: a new listing; the old one goes at once (cached, it's
	 *   instant).
	 * - `refresh`: the same listing again; what's on screen, and where it is
	 *   scrolled to, stays until the new one replaces it.
	 */
	type ShowMode = 'navigate' | 'refresh';

	/** How a listing load ended. */
	type Shown =
		| { kind: 'ok' }
		/** A newer navigation replaced it; not a failure, nothing to undo. */
		| { kind: 'superseded' }
		/** `status` 0: nems unreachable, so the path may well still be good. */
		| { kind: 'failed'; status: number };

	const STORE_KEY = storageKey('library');
	/** Rows rendered per step. A 1300-track folder renders as you scroll. */
	const PAGE = 200;
	/** Below this many entries a filter box is clutter. */
	const FILTER_MIN = 12;
	/** Don't flash "loading…" for a fast server. */
	const LOADING_DELAY_MS = 250;
	const SERVERS_RETRY_MS = 5000;
	const SERVERS_REFRESH_MS = 30_000;
	/** How long to wait for last visit's server to be discovered again. */
	const AWAIT_SAVED_MS = 2 * 60_000;

	let servers = $state.raw<MediaServer[] | null>(null);
	let serversError = $state<string | null>(null);
	let serverId = $state<string | null>(null);
	/**
	 * A server the user chose over the default. Null means "follow the
	 * device": the backend lists the selected WiiM's own server first, and
	 * switching WiiM switches library with it.
	 */
	let picked = $state<string | null>(null);
	let serverPickerOpen = $state(false);
	let trail = $state<Crumb[]>([]);
	let entries = $state.raw<BrowseEntry[] | null>(null);
	let loading = $state(false);
	let browseError = $state<string | null>(null);
	let filter = $state('');
	let limit = $state(PAGE);
	let starting = $state<string | null>(null);
	/** Thumbnails that failed; they fall back to an empty square. */
	let brokenArt = $state.raw(new Set<string>());

	/** Scroll target: Disclosure owns the `<section>`, so this wraps it. */
	let section: HTMLElement | undefined = $state();
	let libraryOpen = $state(true);
	let sentinel: HTMLElement | undefined = $state();
	let chooser: ReturnType<typeof AddToPlaylist> | undefined = $state();

	const here = $derived(trail.at(-1) ?? null);
	const current = $derived(servers?.find((s) => s.id === serverId) ?? null);
	/** Playlists hold this nems's own tracks only, and need it writable. */
	const canAdd = $derived(current?.origin === 'local' && playlists.writable);
	const serverItems = $derived(
		(servers ?? []).map((s) => ({
			key: s.id,
			label: serverLabel(s),
			meta: serverMeta(s),
			current: s.id === serverId
		}))
	);
	const deviceHost = $derived(live.device?.host ?? null);

	const counts = $derived.by(() => {
		const c = { containers: [] as ContainerEntry[], items: [] as ItemEntry[] };
		for (const e of entries ?? []) {
			switch (e.kind) {
				case 'container':
					c.containers.push(e);
					break;
				case 'item':
					c.items.push(e);
					break;
				default:
					assertNever(e);
			}
		}
		return {
			containers: c.containers.length,
			items: c.items.length,
			playable: c.items.filter((e) => e.playable).length,
			// "92 albums" reads better than "92 folders" when they all are.
			containerWord: sameClass(c.containers, 'folders'),
			itemWord: sameClass(c.items, 'items')
		};
	});

	/** A listing with albums in it gets a thumbnail column throughout. */
	const thumbs = $derived(
		(entries ?? []).some((e) => e.kind === 'container' && e.class === 'album')
	);

	// A search key per entry, made once per listing rather than per keystroke.
	const keys = $derived((entries ?? []).map(searchKey));
	const matches = $derived.by(() => {
		const list = entries ?? [];
		const words = filter.toLowerCase().split(/\s+/).filter(Boolean);
		if (words.length === 0) return list;
		const k = keys;
		return list.filter((_, i) => words.every((w) => k[i].includes(w)));
	});
	const shown = $derived(matches.slice(0, limit));

	const nowTitle = $derived(live.snapshot?.player.title ?? null);
	const nowArtist = $derived(live.snapshot?.player.artist ?? null);
	const nowTrackId = $derived(live.snapshot?.player.track_id ?? null);

	/** Browse results, kept a while so going back is instant. */
	const cache = new Map<string, { at: number; entries: BrowseEntry[] }>();
	const CACHE_MS = 5 * 60_000;
	const CACHE_MAX = 40;

	let browseSeq = 0;
	let inflight: AbortController | null = null;
	let serversTimer: ReturnType<typeof setTimeout> | undefined;

	/**
	 * Last visit's place, while its server isn't listed yet: discovery finds
	 * LAN servers seconds after nems starts, and a page opened before then
	 * must not save the default over where the user was. `goal` is the
	 * server we're waiting for. Meanwhile nothing is persisted; it is shown
	 * the moment it appears, unless the user has gone somewhere themselves.
	 */
	let awaiting: { saved: Saved; goal: string; until: number } | null = null;

	onMount(() => {
		loadServers();
		void playlists.ensure();
		const onClick = (e: MouseEvent) => {
			if (!(e.target as HTMLElement).closest('.server-zone')) {
				serverPickerOpen = false;
			}
		};
		const onKey = (e: KeyboardEvent) => {
			if (e.key === 'Escape') serverPickerOpen = false;
		};
		window.addEventListener('click', onClick);
		window.addEventListener('keydown', onKey);
		return () => {
			clearTimeout(serversTimer);
			inflight?.abort();
			window.removeEventListener('click', onClick);
			window.removeEventListener('keydown', onKey);
		};
	});

	// Another WiiM selected (here, in the TUI, anywhere): the server order
	// changes with it. The first run is the mount, which loads on its own.
	// A device going missing is no new device: following that blip would jump
	// to some other server and back again, losing the path both times.
	let seenHost: string | null | undefined;
	$effect(() => {
		const host = deviceHost;
		if (seenHost === undefined) {
			seenHost = host;
			return;
		}
		if (host === null || host === seenHost) return;
		seenHost = host;
		loadServers(true);
	});

	// Discovery found, lost or finished reading a media server: list them
	// again now rather than at the next timer. The first value is the mount's,
	// which loads on its own.
	let seenDiscovery: number | null | undefined;
	$effect(() => {
		const n = live.discovery;
		if (seenDiscovery === undefined || n === null) {
			if (n !== null) seenDiscovery = n;
			return;
		}
		if (n === seenDiscovery) return;
		seenDiscovery = n;
		untrack(() => void loadServers());
	});

	// Re-arm the observer whenever more rows land: one that is already
	// intersecting fires once and then stays quiet, which would stall the list
	// with the sentinel in view.
	$effect(() => {
		void limit;
		void matches;
		const el = sentinel;
		if (!el) return;
		const io = new IntersectionObserver(
			(seen) => {
				if (seen.some((s) => s.isIntersecting)) limit += PAGE;
			},
			{ rootMargin: '800px 0px' }
		);
		io.observe(el);
		return () => io.disconnect();
	});

	// "Open" from add-music: land on the album. Waits for the server list.
	let handledTarget = 0;
	$effect(() => {
		const t = libraryNav.target;
		const list = servers;
		if (!t || !list || t.seq === handledTarget) return;
		const server = list.find((s) => s.id === t.server);
		if (!server) return;
		handledTarget = t.seq;
		untrack(() => {
			// Asked to show an album: a hidden library would show nothing.
			libraryOpen = true;
			moved();
			picked = server.id === list[0]?.id ? null : server.id;
			startAt(server);
			trail.push({ id: t.id, title: t.title });
			resetView();
			persist();
			section?.scrollIntoView({ block: 'start' });
			// Again once the album is in: from the add-music pop-up the page
			// may be too short, until then, to scroll the library up to.
			void show(t.id).then(async (shown) => {
				if (shown.kind !== 'ok' || here?.id !== t.id) return;
				await tick();
				section?.scrollIntoView({ block: 'start' });
			});
		});
	});

	// Something was uploaded or rescanned, or a playlist changed: what we
	// cached of our own library is stale. Others' servers are as they were.
	let handledChange = 0;
	$effect(() => {
		const n = libraryNav.changed;
		if (n === handledChange) return;
		handledChange = n;
		untrack(() => {
			for (const s of servers ?? []) {
				if (s.origin === 'local') forget(s.id);
			}
			loadServers();
			if (current?.origin === 'local' && here) void refreshHere(here.id);
		});
	});

	/**
	 * The listing on screen again. If it has gone (the playlist open here
	 * was deleted, the album replaced), back up to where it was.
	 */
	async function refreshHere(id: string) {
		const result = await show(id, 'refresh');
		switch (result.kind) {
			case 'ok':
			case 'superseded':
				return;
			case 'failed':
				if (result.status === 404 && here?.id === id && trail.length > 1) {
					back();
				}
				return;
			default:
				assertNever(result);
		}
	}

	function searchKey(e: BrowseEntry): string {
		switch (e.kind) {
			case 'container':
				return [e.title, e.artist ?? ''].join('\n').toLowerCase();
			case 'item':
				return [e.title, e.artist ?? '', e.album ?? '']
					.join('\n')
					.toLowerCase();
			default:
				return assertNever(e);
		}
	}

	function sameClass(list: BrowseEntry[], fallback: string): string {
		const first = list[0]?.class;
		if (first === undefined || list.some((e) => e.class !== first)) {
			return fallback;
		}
		return classPlural(first, fallback);
	}

	/**
	 * List the servers again. Fire at will (discovery news, a device switch,
	 * the timer, an upload): one listing runs at a time, and calls made
	 * meanwhile become a single listing after it. `follow` survives being
	 * folded into that later run.
	 */
	function loadServers(follow = false): Promise<void> {
		followNext ||= follow;
		return loadServersCoalesced();
	}
	let followNext = false;
	const loadServersCoalesced = coalesced(() => {
		const follow = followNext;
		followNext = false;
		return listServers(follow);
	});

	async function listServers(follow: boolean) {
		clearTimeout(serversTimer);
		let list: MediaServer[];
		try {
			list = await api.servers();
			serversError = null;
		} catch (e) {
			serversError = errorMessage(e);
			list = servers ?? [];
		}
		servers = list;

		let work: Promise<void> | undefined;
		if (!list.length) {
			// nothing to show yet
		} else if (!serverId || !trail.length) {
			work = begin(list);
		} else if (awaiting && list.some((s) => s.id === awaiting?.goal)) {
			const { saved } = awaiting;
			awaiting = null;
			work = resume(list, saved);
		} else if (follow && !picked && list[0].id !== serverId) {
			// Following the device: last visit's place was the device's too.
			if (awaiting?.saved.picked === null) awaiting = null;
			startAt(list[0]);
		}
		if (awaiting && Date.now() > awaiting.until) awaiting = null;

		// Discovery runs in the background on the server; until it has found
		// something (or the server we're waiting for), ask often.
		serversTimer = setTimeout(
			() => loadServers(),
			list.length && !awaiting ? SERVERS_REFRESH_MS : SERVERS_RETRY_MS
		);
		await work;
	}

	/** First listing: where the user left off, if that still applies. */
	async function begin(list: MediaServer[]) {
		const saved = restore();
		if (!saved) {
			startAt(list[0]);
			return;
		}
		// Whom we'd go back to: the user's own pick, or, with no WiiM to
		// follow yet, wherever they were.
		const goal = saved.picked ?? (live.device === null ? saved.server : null);
		if (goal !== null && !list.some((s) => s.id === goal)) {
			// Not discovered yet. Show the default meanwhile, unsaved.
			awaiting = { saved, goal, until: Date.now() + AWAIT_SAVED_MS };
			picked = null;
			startAt(list[0]);
			return;
		}
		await resume(list, saved);
	}

	/** Back to a saved place, now that its server is listed. */
	async function resume(list: MediaServer[], saved: Saved) {
		const has = (id: string | null | undefined) =>
			!!id && list.some((s) => s.id === id);
		picked = has(saved.picked) ? saved.picked : null;
		// While discovery is still searching, the server order means nothing
		// (no WiiM to sort by); trust where the user was instead.
		const fallback =
			live.device === null && saved && has(saved.server)
				? saved.server
				: list[0].id;
		const want = list.find((s) => s.id === (picked ?? fallback)) ?? list[0];
		if (saved.server !== want.id || !saved.trail.length) {
			startAt(want);
			return;
		}
		serverId = want.id;
		trail = saved.trail;
		resetView();
		const result = await show(saved.trail[saved.trail.length - 1].id);
		switch (result.kind) {
			case 'ok':
			case 'superseded':
				return;
			case 'failed':
				// Object ids only last until the server rescans its library: when
				// it answers that the path is bad, start over. When nems itself
				// is unreachable, keep the path; "retry" is on screen.
				if (result.status !== 0) startAt(want);
				return;
			default:
				assertNever(result);
		}
	}

	function pickServer(id: string) {
		const list = servers ?? [];
		const server = list.find((s) => s.id === id);
		serverPickerOpen = false;
		if (!server) return;
		moved();
		// Choosing the default means "follow the device" again.
		picked = id === list[0]?.id ? null : id;
		if (id === serverId && trail.length <= 2) {
			persist();
			return;
		}
		startAt(server);
	}

	/**
	 * Open a server where its music is. A WiiM's root is Pictures / Video /
	 * Music / Browse Folders; nobody wants to tap "Music" every time, but the
	 * root stays one crumb back.
	 */
	function startAt(server: MediaServer) {
		serverId = server.id;
		trail = [{ id: '0', title: server.name }];
		if (server.music_root && server.music_root !== '0') {
			trail.push({ id: server.music_root, title: 'music' });
			nameMusicRoot(server);
		}
		resetView();
		show(trail[trail.length - 1].id);
		persist();
	}

	/** The music root's real title is in the root listing (which we cache). */
	async function nameMusicRoot(server: MediaServer) {
		let root: BrowseEntry[];
		try {
			root = await listing(server.id, '0');
		} catch {
			return;
		}
		const entry = root.find((e) => e.id === server.music_root);
		if (entry && serverId === server.id && trail[1]?.id === entry.id) {
			trail[1].title = entry.title;
			persist();
		}
	}

	/** Every WiiM's server has a stock name; name it after its WiiM instead. */
	function serverLabel(s: MediaServer): string {
		if (s.origin === 'local') return `this ${APP_NAME}`;
		return live.devices.find((d) => d.host === s.host)?.name ?? s.name;
	}

	function serverMeta(s: MediaServer): string {
		if (s.origin === 'local') return s.name;
		const isWiim = live.devices.some((d) => d.host === s.host);
		return isWiim ? `${s.name} · ${s.host}` : s.host;
	}

	function resetView(from?: Crumb) {
		filter = from?.filter ?? '';
		limit = from?.limit ?? PAGE;
	}

	/** Drop everything cached from one server. */
	function forget(server: string) {
		const prefix = `${server}\u0000`;
		for (const key of [...cache.keys()]) {
			if (key.startsWith(prefix)) cache.delete(key);
		}
	}

	function cached(server: string, id: string): BrowseEntry[] | null {
		const hit = cache.get(`${server}\u0000${id}`);
		return hit && Date.now() - hit.at < CACHE_MS ? hit.entries : null;
	}

	async function listing(
		server: string,
		id: string,
		signal?: AbortSignal
	): Promise<BrowseEntry[]> {
		const hit = cached(server, id);
		if (hit) return hit;
		const list = await api.browse(server, id, signal);
		const key = `${server}\u0000${id}`;
		cache.delete(key);
		cache.set(key, { at: Date.now(), entries: list });
		if (cache.size > CACHE_MAX) {
			cache.delete(cache.keys().next().value as string);
		}
		return list;
	}

	/** Load a listing into view. */
	async function show(id: string, mode: ShowMode = 'navigate'): Promise<Shown> {
		const server = serverId;
		if (!server) return { kind: 'superseded' };
		const seq = ++browseSeq;
		inflight?.abort();
		inflight = null;

		let slow: ReturnType<typeof setTimeout> | undefined;
		switch (mode) {
			case 'navigate': {
				browseError = null;
				const hit = cached(server, id);
				if (hit) {
					entries = hit;
					loading = false;
					return { kind: 'ok' };
				}
				entries = null;
				slow = setTimeout(() => {
					if (seq === browseSeq) loading = true;
				}, LOADING_DELAY_MS);
				break;
			}
			case 'refresh':
				break;
			default:
				assertNever(mode);
		}

		const ctl = new AbortController();
		inflight = ctl;
		try {
			const list = await listing(server, id, ctl.signal);
			if (seq !== browseSeq) return { kind: 'superseded' };
			browseError = null;
			entries = list;
			return { kind: 'ok' };
		} catch (e) {
			if (seq !== browseSeq || ctl.signal.aborted) {
				return { kind: 'superseded' };
			}
			const status = e instanceof ApiError ? e.status : 0;
			// Refreshing, a blip in reaching nems leaves the old listing up
			// rather than swapping it for an error.
			if (mode === 'navigate' || status !== 0) browseError = errorMessage(e);
			return { kind: 'failed', status };
		} finally {
			clearTimeout(slow);
			if (seq === browseSeq) {
				loading = false;
				inflight = null;
			}
		}
	}

	function open(e: ContainerEntry) {
		moved();
		if (here) {
			here.scroll = window.scrollY;
			here.limit = limit;
			here.filter = filter;
		}
		trail.push({ id: e.id, title: e.title });
		resetView();
		show(e.id);
		persist();
		// Deep in a long list, the next listing starts far above the viewport.
		if (section && section.getBoundingClientRect().top < 0) {
			section.scrollIntoView({ block: 'start' });
		}
	}

	async function jump(index: number) {
		const target = trail[index];
		if (!target) return;
		moved();
		trail = trail.slice(0, index + 1);
		resetView(target);
		persist();
		const result = await show(target.id);
		if (result.kind === 'ok' && target.scroll !== undefined) {
			await tick();
			window.scrollTo({ top: target.scroll });
		}
	}

	function back() {
		if (trail.length > 1) jump(trail.length - 2);
	}

	function retry() {
		if (here) show(here.id);
	}

	/** On the device on screen as the row is tapped, and no other. */
	async function play(id: string) {
		if (!serverId) return;
		const device = live.host;
		if (!device) {
			flash('no WiiM connected');
			return;
		}
		starting = id;
		try {
			await api.play(device, serverId, id);
		} catch (e) {
			report(e);
		} finally {
			if (starting === id) starting = null;
		}
	}

	/**
	 * Whether a container row offers "play". A guess that errs towards yes:
	 * browsing can't tell whether a folder holds tracks directly, and the
	 * server answers "nothing playable" calmly if it doesn't.
	 */
	function offersPlay(e: ContainerEntry): boolean {
		if (e.child_count === 0) return false;
		if (!isKnownClass(e.class)) return true;
		switch (e.class) {
			case 'album':
			case 'playlist':
			case 'folder':
				return true;
			// These hold albums, not tracks.
			case 'artist':
			case 'genre':
				return false;
			// Item classes on a container are a server oddity; let it judge.
			case 'track':
			case 'audio':
			case 'video':
			case 'image':
				return true;
			default:
				return assertNever(e.class);
		}
	}

	/**
	 * Whether a container row offers "add" (to a playlist). Not the library's
	 * own category folders ("Albums", "All Tracks"): that's everything, and
	 * "add all" inside one does it if meant.
	 */
	function offersAdd(e: ContainerEntry): boolean {
		if (!canAdd || e.child_count === 0) return false;
		if (!isKnownClass(e.class)) return true;
		switch (e.class) {
			case 'album':
			case 'artist':
			case 'genre':
			case 'playlist':
				return true;
			case 'folder':
				return false;
			case 'track':
			case 'audio':
			case 'video':
			case 'image':
				return true;
			default:
				return assertNever(e.class);
		}
	}

	type Pressed = MouseEvent & { currentTarget: HTMLElement };

	/**
	 * The chooser hands focus back to whatever had it when it closes;
	 * Safari doesn't give it to a clicked button, so give it here.
	 */
	function choose(t: AddTarget, ev: Pressed) {
		ev.currentTarget.focus({ preventScroll: true });
		chooser?.choose(t);
	}

	function addTrack(e: ItemEntry, ev: Pressed) {
		choose({ kind: 'track', id: e.id, title: e.title }, ev);
	}

	function addContainer(id: string, title: string, ev: Pressed) {
		choose({ kind: 'container', id, title }, ev);
	}

	/** The row for the playing track: by object id when the server says. */
	function isNow(e: ItemEntry): boolean {
		if (nowTrackId !== null) return e.id === nowTrackId;
		return (
			nowTitle !== null &&
			e.title === nowTitle &&
			(!e.artist || !nowArtist || e.artist === nowArtist)
		);
	}

	/**
	 * A container on the way to the playing track. Object ids are opaque by
	 * the spec, but the servers here (LinkPlay, MiniDLNA, Synology) all nest
	 * them as `parent$child`; a wrong guess only lights a marker.
	 */
	function holdsNow(e: ContainerEntry): boolean {
		return nowTrackId !== null && nowTrackId.startsWith(`${e.id}$`);
	}

	function artFailed(url: string) {
		brokenArt = new Set(brokenArt).add(url);
	}

	/** The user went somewhere: that, not last visit's place, is theirs now. */
	function moved() {
		awaiting = null;
	}

	function persist() {
		// Showing a stand-in while last visit's server is being discovered.
		if (awaiting) return;
		try {
			localStorage.setItem(
				STORE_KEY,
				JSON.stringify({
					picked,
					server: serverId,
					trail: trail.map(({ id, title }) => ({ id, title }))
				})
			);
		} catch {}
	}

	function restore(): Saved | null {
		try {
			const raw = localStorage.getItem(STORE_KEY);
			if (!raw) return null;
			const v = JSON.parse(raw);
			if (typeof v?.server !== 'string' || !Array.isArray(v.trail)) return null;
			const crumbs = (v.trail as unknown[]).filter(
				(c): c is Crumb =>
					typeof (c as Crumb)?.id === 'string' &&
					typeof (c as Crumb)?.title === 'string'
			);
			const picked = typeof v.picked === 'string' ? v.picked : null;
			return { picked, server: v.server, trail: crumbs };
		} catch {
			return null;
		}
	}
</script>

<div class="library" bind:this={section}>
	<Disclosure
		id="library"
		title="library"
		storageKey={storageKey('library-open')}
		defaultOpen
		bind:open={libraryOpen}
	>
		{#if servers && servers.length > 1 && current}
			<div class="server-row">
				<button
					class="btn-secondary server-button server-zone"
					class:active={serverPickerOpen}
					aria-expanded={serverPickerOpen}
					aria-controls="server-picker"
					title="switch media server"
					onclick={() => (serverPickerOpen = !serverPickerOpen)}
					><span class="server-name">{serverLabel(current)}</span></button
				>
			</div>
		{/if}

		{#if serverPickerOpen && servers}
			<div class="server-zone server-picker">
				<PickList
					id="server-picker"
					label="media servers"
					items={serverItems}
					onpick={pickServer}
				/>
			</div>
		{/if}

		{#if servers === null}
			<p class="muted note">looking for media servers…</p>
		{:else if servers.length === 0}
			<p class="muted note">
				{serversError
					? `media servers unavailable: ${serversError}`
					: 'no media servers found yet — searching the LAN…'}
			</p>
		{:else}
			<nav class="crumbs" aria-label="library path">
				<button
					class="btn-secondary back"
					disabled={trail.length < 2}
					onclick={back}>back</button
				>
				<span class="path">
					{#each trail as c, i}
						{#if i > 0}<span class="sep muted">/</span>{/if}
						{@const title = i === 0 && current ? serverLabel(current) : c.title}
						{#if i < trail.length - 1}
							<button class="crumb" onclick={() => jump(i)}>{title}</button>
						{:else}
							<mark class="here" aria-current="location">{title}</mark>
						{/if}
					{/each}
				</span>
			</nav>

			{#if entries && entries.length > FILTER_MIN}
				<input
					class="filter"
					type="search"
					placeholder="filter"
					aria-label="filter this folder"
					autocomplete="off"
					spellcheck="false"
					bind:value={filter}
					oninput={() => (limit = PAGE)}
				/>
			{/if}

			{#if browseError}
				<p class="note">
					<span class="error-text">{browseError}</span>
					<button class="btn-secondary btn-small" onclick={retry}>retry</button>
				</p>
			{:else if entries === null}
				<p class="muted note">{loading ? 'loading…' : ''}</p>
			{:else if entries.length === 0}
				<p class="muted note">empty</p>
			{:else}
				<div class="listing-head">
					<p class="count muted tnum">
						{#if filter.trim()}
							{matches.length} of {entries.length}
						{:else}
							{[
								counts.containers
									? countOf(counts.containers, counts.containerWord)
									: '',
								counts.items ? countOf(counts.items, counts.itemWord) : ''
							]
								.filter(Boolean)
								.join(' · ')}
						{/if}
					</p>
					<!-- The whole folder, filtered or not: the labels say "all". -->
					{#if counts.playable > 0 && here}
						{@const h = here}
						<div class="head-actions">
							{#if canAdd}
								<button
									class="btn-secondary play-all"
									aria-label="add all of {h.title} to a playlist"
									onclick={(ev) => addContainer(h.id, h.title, ev)}
									>add all</button
								>
							{/if}
							<button
								class="btn-secondary play-all"
								disabled={starting === h.id}
								onclick={() => play(h.id)}
								>{starting === h.id ? 'starting…' : 'play all'}</button
							>
						</div>
					{/if}
				</div>

				<ul class="entries" class:thumbs role="list">
					{#each shown as e}
						<li class="entry">
							{#if e.kind === 'container'}
								<button class="row" onclick={() => open(e)}>
									<span class="lead" aria-hidden="true">
										{#if thumbs && e.class === 'album'}
											<span class="thumb" class:holds-now={holdsNow(e)}>
												{#if e.art_url && !brokenArt.has(e.art_url)}
													{@const url = e.art_url}
													<img
														src={artSrc(url)}
														alt=""
														width="40"
														height="40"
														loading="lazy"
														decoding="async"
														onerror={() => artFailed(url)}
													/>
												{/if}
											</span>
										{:else}
											<span class="marker-box" class:holds-now={holdsNow(e)}
											></span>
										{/if}
									</span>
									<span class="text">
										<span class="title"
											>{e.title}<span class="slash muted">/</span></span
										>
										{#if e.artist}<span class="sub muted">{e.artist}</span>{/if}
									</span>
									{#if e.child_count !== null}
										<span class="meta muted tnum">{e.child_count}</span>
									{/if}
								</button>
								{#if offersAdd(e)}
									<button
										class="btn-secondary row-play"
										aria-label="add {e.title} to a playlist"
										onclick={(ev) => addContainer(e.id, e.title, ev)}
										>add</button
									>
								{/if}
								{#if offersPlay(e)}
									<button
										class="btn-secondary row-play"
										disabled={starting === e.id}
										aria-label="play {e.title}"
										onclick={() => play(e.id)}
										>{starting === e.id ? '…' : 'play'}</button
									>
								{/if}
							{:else if e.playable}
								{@const now = isNow(e)}
								<button
									class="row"
									disabled={starting === e.id}
									aria-current={now ? 'true' : undefined}
									onclick={() => play(e.id)}
								>
									<span class="lead" aria-hidden="true">
										<span class="marker-dot"></span>
									</span>
									<span class="text">
										<span class="title"
											>{#if now}<mark>{e.title}</mark
												>{:else}{e.title}{/if}</span
										>
										{#if e.artist}<span class="sub muted">{e.artist}</span>{/if}
									</span>
									<span class="meta muted tnum">
										{#if starting === e.id}starting…{:else if e.duration_ms !== null}{formatDuration(
												e.duration_ms
											)}{/if}
									</span>
								</button>
								{#if canAdd}
									<button
										class="btn-secondary row-play"
										aria-label="add {e.title} to a playlist"
										onclick={(ev) => addTrack(e, ev)}>add</button
									>
								{/if}
							{:else}
								<!-- Photos and video: listed, so the folder reads true, but the
							     WiiM can't play them, so not a control. -->
								<div class="row inert">
									<span class="lead" aria-hidden="true">
										<span class="marker-dot off"></span>
									</span>
									<span class="text">
										<span class="title">{e.title}</span>
									</span>
									<span class="meta tnum"
										>{classPlural(e.class, 'items').replace(/s$/, '')}</span
									>
								</div>
							{/if}
						</li>
					{/each}
				</ul>

				{#if shown.length < matches.length}
					<div class="more" bind:this={sentinel}>
						<button class="btn-secondary" onclick={() => (limit += PAGE)}>
							show more ({matches.length - shown.length} left)
						</button>
					</div>
				{:else if filter.trim() && matches.length === 0}
					<p class="muted note">nothing matches “{filter.trim()}”</p>
				{/if}
			{/if}
		{/if}
	</Disclosure>
</div>

<AddToPlaylist bind:this={chooser} />

<style>
	/* Disclosure supplies the top margin; this only marks where to scroll to. */
	.library {
		/* Clear the sticky header, and the "+" hanging under it, when
		   scrolled to. */
		scroll-margin-top: 7rem;
	}

	.head-actions {
		flex: none;
		display: flex;
		gap: 0.5rem;
	}

	.note {
		font-size: 0.875rem;
		margin: 0.5rem 0 0;
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 0.75rem;
	}

	.note .error-text {
		margin: 0;
	}

	.note button {
		min-height: var(--touch);
		min-width: var(--touch);
	}

	.server-row {
		display: flex;
		justify-content: flex-end;
	}

	.server-button {
		min-height: var(--touch);
		max-width: 60%;
		padding: 0 0.75rem;
	}

	.server-button.active {
		background: var(--yellow);
		border-color: #111111;
		color: #111111;
	}

	.server-name {
		display: block;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		font-size: 0.875rem;
	}

	.server-picker {
		margin-bottom: 1rem;
	}

	.crumbs {
		display: flex;
		align-items: flex-start;
		gap: 0.75rem;
	}

	.back {
		flex: none;
		min-height: var(--touch);
		padding: 0 0.75rem;
	}

	.path {
		flex: 1;
		min-width: 0;
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		column-gap: 0.15rem;
		min-height: var(--touch);
		font-size: 0.875rem;
		line-height: 1.4;
	}

	.sep {
		padding: 0 0.15rem;
	}

	/* Looks like a link — it navigates — and is a thumb tall. */
	.crumb {
		min-height: var(--touch);
		padding: 0 0.2rem;
		border: 0;
		background: transparent;
		color: var(--fg);
		font-size: inherit;
		font-weight: 400;
		text-align: left;
		text-decoration: underline;
		text-decoration-color: var(--yellow);
		text-underline-offset: 3px;
		overflow-wrap: anywhere;
	}

	@media (hover: hover) {
		.crumb:hover:not(:disabled) {
			background: var(--yellow);
			color: #111111;
			text-decoration: none;
		}
	}

	.crumb:active:not(:disabled) {
		background: var(--yellow);
		color: #111111;
	}

	.here {
		overflow-wrap: anywhere;
	}

	.filter {
		display: block;
		width: 100%;
		height: var(--touch);
		margin-top: 0.75rem;
	}

	.listing-head {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 1rem;
		min-height: var(--touch);
		margin: 0.5rem 0 0.25rem;
	}

	.play-all {
		flex: none;
		min-height: var(--touch);
		padding: 0 0.75rem;
	}

	.count {
		font-size: 0.75rem;
		margin: 0;
	}

	.entries {
		list-style: none;
		margin: 0;
		padding: 0;
		border-top: 1px solid var(--border);
	}

	.entry {
		display: flex;
		align-items: center;
		border-bottom: 1px solid var(--border);
		/* No content-visibility here: "back" restores a scroll offset, which
		   only lands on the right row if every row above has its real height.
		   Rendering is already capped at PAGE rows per step. */
	}

	.entry .row {
		flex: 1;
		min-width: 0;
		font-size: 0.875rem;
	}

	.inert {
		color: var(--muted);
		cursor: default;
	}

	/* The marker column; as wide as a thumbnail when the listing has them,
	   so titles line up whether a row has art or a marker. */
	.lead {
		flex: none;
		display: inline-flex;
		align-items: center;
		justify-content: center;
	}

	.thumbs .lead {
		width: 2.5rem;
	}

	.thumb {
		display: block;
		width: 2.5rem;
		height: 2.5rem;
		border: 1px solid var(--border);
		overflow: hidden;
	}

	.thumb img {
		display: block;
		width: 100%;
		height: 100%;
		object-fit: cover;
	}

	/* The playing track is somewhere inside. */
	.marker-box.holds-now {
		background: var(--yellow);
		border-color: var(--fg);
	}

	.thumb.holds-now {
		border: 2px solid var(--yellow);
	}

	.marker-dot.off {
		background: transparent;
		border-color: var(--border);
	}

	.text {
		flex: 1;
		min-width: 0;
		display: flex;
		flex-direction: column;
		overflow-wrap: anywhere;
		line-height: 1.4;
	}

	.sub {
		font-size: 0.75rem;
	}

	.slash {
		margin-left: 0.1rem;
	}

	.meta {
		flex: none;
		font-size: 0.75rem;
	}

	.row-play {
		flex: none;
		min-height: 2.25rem;
		min-width: 3.5rem;
		padding: 0 0.6rem;
		margin-left: 0.25rem;
		font-size: 0.75rem;
		position: relative;
	}

	/* Box sized to sit inside the row; target sized to the thumb. */
	.row-play::after {
		content: '';
		position: absolute;
		inset: -0.25rem 0;
	}

	.more {
		display: flex;
		justify-content: center;
		padding: 1rem 0;
	}

	.more button {
		min-height: var(--touch);
	}
</style>
