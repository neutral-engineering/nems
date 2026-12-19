<script lang="ts">
	/**
	 * This nems's own playlists: listed, made, opened, played, renamed,
	 * reordered, emptied and deleted here; filled from the library's "add".
	 * They are tracks of the local library only, so every one plays from the
	 * local server like any album there.
	 */
	import { onMount, tick, untrack } from 'svelte';
	import { storageKey } from './app';
	import {
		api,
		assertNever,
		errorMessage,
		PlaylistError,
		type Playlist,
		type PlaylistEntry,
		type PlaylistSummary
	} from './api';
	import Disclosure from './Disclosure.svelte';
	import { countOf, formatDuration } from './format';
	import { libraryNav } from './libraryNav.svelte';
	import { live } from './live.svelte';
	import { flash, report } from './notice.svelte';
	import { checkName, nameProblem, playlists } from './playlists.svelte';
	import { refreshOnReturn } from './util';

	/** The open playlist, as far as it has loaded. */
	type Load =
		| { kind: 'loading' }
		| { kind: 'ready'; playlist: Playlist }
		| { kind: 'failed'; error: string };

	/**
	 * What the open playlist's controls are doing:
	 * - `browse`: a row plays from there.
	 * - `edit`: rows move up and down and go, and don't play.
	 * - `rename` / `delete`: asking for a name / for sure.
	 */
	type Mode =
		| { kind: 'browse' }
		| { kind: 'edit' }
		| { kind: 'rename'; saving: boolean }
		| { kind: 'delete'; deleting: boolean };

	type View =
		| { kind: 'list' }
		| {
				kind: 'playlist';
				id: number;
				/** Known before the rows are: the list had it. */
				name: string;
				load: Load;
				mode: Mode;
		  };

	type Move = 'up' | 'down';

	/** The least time between two refreshes on coming back. */
	const AGAIN_MIN_MS = 1000;

	let open = $state(false);
	let view = $state<View>({ kind: 'list' });
	let createDraft = $state('');
	let creating = $state(false);
	let renameDraft = $state('');
	/** The object id being started; its button says so. */
	let starting = $state<string | null>(null);
	/** For screen readers: what the last move or removal did. */
	let announcement = $state('');
	/** The playlist whose new order is on its way. */
	let savingId = $state<number | null>(null);
	let body: HTMLElement | undefined = $state();

	let pendingOrder: { id: number; entries: number[] } | null = null;
	/** Bumped by each edit made here: a reload begun before one is stale. */
	let edits = 0;
	let loadSeq = 0;

	const shelf = $derived(playlists.shelf);
	const createCheck = $derived(checkName(createDraft));
	const createProblem = $derived(nameProblem(createCheck));
	const renameCheck = $derived(checkName(renameDraft));
	const renameProblem = $derived(nameProblem(renameCheck));
	const nowTrackId = $derived(live.snapshot?.player.track_id ?? null);

	// Back in view, or opened: anything may have changed elsewhere.
	const whenBack = refreshOnReturn(
		() => {
			void playlists.refresh();
			if (view.kind === 'playlist') void reload(view.id);
		},
		AGAIN_MIN_MS,
		() => open
	);

	onMount(() => {
		void playlists.ensure();
		return whenBack.listen();
	});

	// Opened: what's there now, not what was there when the page loaded.
	$effect(() => {
		if (!open) return;
		untrack(() => {
			whenBack.reset();
			whenBack.ask();
		});
	});

	// The library changed (an upload, a rescan, a playlist edited from the
	// library's "add"): rows may have come or gone, or come back.
	let seenChange = libraryNav.changed;
	$effect(() => {
		const n = libraryNav.changed;
		if (n === seenChange) return;
		seenChange = n;
		untrack(() => {
			// The store asks again after its own changes.
			if (n !== playlists.ownChange) void playlists.refresh();
			// Shut, it's asked for again on opening.
			if (open && view.kind === 'playlist') void reload(view.id);
		});
	});

	// Read-only now (or no library at all): there are no playlists to show.
	$effect(() => {
		const s = shelf;
		const gone = s.kind === 'none' || (s.kind === 'ready' && !s.writable);
		if (gone && untrack(() => view.kind) === 'playlist') {
			untrack(() => (view = { kind: 'list' }));
		}
	});

	function retryShelf() {
		void playlists.refresh();
	}

	function summaryLine(tracks: number, durationMs: number): string {
		return tracks === 0
			? 'empty'
			: `${countOf(tracks, 'tracks')} · ${formatDuration(durationMs)}`;
	}

	/** The playing track is in it (by the `parent$child` id convention). */
	function holdsNow(p: PlaylistSummary): boolean {
		return nowTrackId !== null && nowTrackId.startsWith(`${p.object_id}$`);
	}

	function isNow(e: PlaylistEntry): boolean {
		return nowTrackId !== null && e.object_id === nowTrackId;
	}

	function byline(e: PlaylistEntry): string {
		return [e.artist, e.album].filter(Boolean).join(' — ');
	}

	// ----------------------------------------------------------- navigation

	function openPlaylist(p: PlaylistSummary) {
		view = {
			kind: 'playlist',
			id: p.id,
			name: p.name,
			load: { kind: 'loading' },
			mode: { kind: 'browse' }
		};
		void reload(p.id);
		void focusSoon('.back');
	}

	function toList() {
		const from = view.kind === 'playlist' ? view.id : null;
		view = { kind: 'list' };
		if (from !== null) void focusSoon(`[data-playlist="${from}"]`);
	}

	/**
	 * The open playlist from the server. Quietly: a failure leaves what's
	 * on screen, unless nothing is. Never over an edit not yet saved.
	 */
	async function reload(id: number) {
		if (savingId === id) return;
		const seq = ++loadSeq;
		const editsAt = edits;
		try {
			const fresh = await api.playlist(id);
			if (seq !== loadSeq || edits !== editsAt || savingId === id) return;
			adopt(fresh);
		} catch (e) {
			if (seq !== loadSeq) return;
			if (e instanceof PlaylistError && e.problem === 'gone') {
				gone(id);
				return;
			}
			if (
				view.kind === 'playlist' &&
				view.id === id &&
				view.load.kind !== 'ready'
			) {
				view.load = { kind: 'failed', error: errorMessage(e) };
			}
		}
	}

	/** The server's copy, if it's the one on screen. */
	function adopt(fresh: Playlist) {
		if (view.kind !== 'playlist' || view.id !== fresh.id) return;
		view.load = { kind: 'ready', playlist: fresh };
		view.name = fresh.name;
	}

	/** Deleted elsewhere (another tab, the TUI): say so, and go back. */
	function gone(id: number) {
		if (view.kind === 'playlist' && view.id === id) {
			flash(`“${view.name}” isn't there any more`, 'info');
			view = { kind: 'list' };
		}
		void playlists.refresh();
	}

	/**
	 * A refusal, reported, and the views brought into line with its
	 * reason. `id`: the playlist it was about, if any.
	 */
	async function refused(e: unknown, id: number | null) {
		report(e);
		if (!(e instanceof PlaylistError)) return;
		switch (e.problem) {
			case 'gone':
				if (id !== null) gone(id);
				return;
			case 'read_only':
				await playlists.refresh();
				return;
			case 'rejected':
				// A stale order, most likely: show the server's.
				if (id !== null) await reload(id);
				return;
			case 'unreachable':
			case 'failed':
				return;
			default:
				assertNever(e.problem);
		}
	}

	async function focusSoon(selector: string) {
		await tick();
		body?.querySelector<HTMLElement>(selector)?.focus();
	}

	// --------------------------------------------------------------- play

	/** On the device on screen as it's tapped, and no other. */
	async function play(server: string, objectId: string) {
		const device = live.host;
		if (!device) {
			flash('no WiiM connected');
			return;
		}
		starting = objectId;
		try {
			await api.play(device, server, objectId);
		} catch (e) {
			report(e);
		} finally {
			if (starting === objectId) starting = null;
		}
	}

	// ------------------------------------------------------------ changes

	async function create(e: SubmitEvent) {
		e.preventDefault();
		if (createCheck.kind !== 'ok' || creating) return;
		const name = createCheck.name;
		creating = true;
		try {
			const p = await playlists.create(name);
			createDraft = '';
			view = {
				kind: 'playlist',
				id: p.id,
				name: p.name,
				load: { kind: 'ready', playlist: p },
				mode: { kind: 'browse' }
			};
			flash(`made “${p.name}” — add to it from the library`, 'info');
			void focusSoon('.back');
		} catch (err) {
			await refused(err, null);
		} finally {
			creating = false;
		}
	}

	function setMode(mode: Mode) {
		if (view.kind !== 'playlist') return;
		const from = view.mode.kind;
		view.mode = mode;
		switch (mode.kind) {
			case 'browse':
				// Back to the control that went in.
				if (from === 'edit') void focusSoon('[data-act="edit"]');
				if (from === 'rename') void focusSoon('[data-act="rename"]');
				if (from === 'delete') void focusSoon('[data-act="delete"]');
				return;
			case 'edit':
				void focusSoon('[data-act="done"]');
				return;
			case 'rename':
				renameDraft = view.name;
				void tick().then(() => {
					const input = body?.querySelector<HTMLInputElement>('.rename input');
					input?.focus();
					input?.select();
				});
				return;
			case 'delete':
				// The safe answer first.
				void focusSoon('[data-act="keep"]');
				return;
			default:
				assertNever(mode);
		}
	}

	async function saveRename(e: SubmitEvent) {
		e.preventDefault();
		if (view.kind !== 'playlist' || view.mode.kind !== 'rename') return;
		if (view.mode.saving) return;
		const id = view.id;
		if (renameCheck.kind !== 'ok') return;
		const name = renameCheck.name;
		if (name === view.name) {
			setMode({ kind: 'browse' });
			return;
		}
		view.mode = { kind: 'rename', saving: true };
		try {
			const fresh = await playlists.rename(id, name);
			adopt(fresh);
			if (view.kind === 'playlist' && view.id === id) {
				setMode({ kind: 'browse' });
			}
		} catch (err) {
			if (view.kind === 'playlist' && view.id === id) {
				view.mode = { kind: 'rename', saving: false };
			}
			await refused(err, id);
		}
	}

	function renameKey(e: KeyboardEvent) {
		if (e.key === 'Escape') {
			// Not the page's Escape: that closes pickers, this a field.
			e.stopPropagation();
			setMode({ kind: 'browse' });
		}
	}

	async function confirmDelete() {
		if (view.kind !== 'playlist') return;
		const { id, name } = view;
		view.mode = { kind: 'delete', deleting: true };
		try {
			await playlists.remove(id);
			done();
		} catch (err) {
			// Already gone is as good as deleted.
			if (err instanceof PlaylistError && err.problem === 'gone') {
				done();
				return;
			}
			if (view.kind === 'playlist' && view.id === id) {
				view.mode = { kind: 'delete', deleting: false };
			}
			await refused(err, id);
		}

		function done() {
			if (view.kind === 'playlist' && view.id === id) view = { kind: 'list' };
			flash(`deleted “${name}”`, 'info');
		}
	}

	/**
	 * Rows move and go here at once; the new order follows to nems, one
	 * request at a time and only the newest, so taps faster than the
	 * network still land in the order they were made.
	 */
	function sendOrder(pl: Playlist) {
		edits++;
		pendingOrder = { id: pl.id, entries: pl.entries.map((e) => e.entry) };
		if (savingId !== null) return;
		void flush();
	}

	async function flush() {
		while (pendingOrder) {
			const { id, entries } = pendingOrder;
			pendingOrder = null;
			savingId = id;
			try {
				const fresh = await playlists.reorder(id, entries);
				// Newer edits are on screen already; theirs is the next answer.
				if (!pendingOrder) adopt(fresh);
			} catch (err) {
				pendingOrder = null;
				savingId = null;
				await refused(err, id);
				// Whatever the reason, the screen should match the server.
				if (!(err instanceof PlaylistError && err.problem === 'gone')) {
					await reload(id);
				}
				return;
			}
		}
		savingId = null;
	}

	async function move(pl: Playlist, i: number, dir: Move) {
		const j = dir === 'up' ? i - 1 : i + 1;
		if (j < 0 || j >= pl.entries.length) return;
		const entries = [...pl.entries];
		const [row] = entries.splice(i, 1);
		entries.splice(j, 0, row);
		pl.entries = entries;
		announcement = `moved “${row.title}” to ${j + 1} of ${entries.length}`;
		sendOrder(pl);
		// The row was moved, so the button pressed left the page and took
		// the focus with it. At either end it's disabled: take its twin.
		await tick();
		const at = (d: Move) =>
			body?.querySelector<HTMLButtonElement>(
				`[data-entry="${row.entry}"][data-act="${d}"]`
			);
		const same = at(dir);
		(same && !same.disabled ? same : at(dir === 'up' ? 'down' : 'up'))?.focus();
	}

	async function removeEntry(pl: Playlist, i: number) {
		const [row] = pl.entries.splice(i, 1);
		pl.tracks = Math.max(0, pl.tracks - 1);
		if (row.available && row.duration_ms !== null) {
			pl.duration_ms = Math.max(0, pl.duration_ms - row.duration_ms);
		}
		announcement = `removed “${row.title}”`;
		sendOrder(pl);
		await tick();
		const next = pl.entries[Math.min(i, pl.entries.length - 1)];
		if (next) {
			body
				?.querySelector<HTMLElement>(
					`[data-entry="${next.entry}"][data-act="remove"]`
				)
				?.focus();
		} else {
			// The last one went: nothing left to edit.
			setMode({ kind: 'browse' });
		}
	}
</script>

{#if shelf.kind !== 'none'}
	<Disclosure
		id="playlists"
		title="playlists"
		storageKey={storageKey('playlists-open')}
		bind:open
	>
		<div class="body" bind:this={body}>
			{#if view.kind === 'list'}
				{#if shelf.kind === 'loading'}
					<p class="muted note">loading…</p>
				{:else if shelf.kind === 'failed'}
					<p class="note">
						<span class="muted">playlists unavailable: {shelf.error}</span>
						<button class="btn-secondary btn-small" onclick={retryShelf}
							>retry</button
						>
					</p>
				{:else if !shelf.writable}
					<p class="muted note">
						no playlists: the library is read-only on the server, so none can be
						made. browsing and playing still work.
					</p>
				{:else}
					{#if shelf.error}
						<p class="muted note">couldn't refresh: {shelf.error}</p>
					{/if}
					<form class="create" onsubmit={create}>
						<input
							type="text"
							placeholder="new playlist"
							aria-label="new playlist name"
							autocomplete="off"
							aria-invalid={createProblem !== null}
							aria-describedby={createProblem !== null
								? 'create-name-problem'
								: undefined}
							bind:value={createDraft}
							disabled={creating}
						/>
						<button
							type="submit"
							disabled={creating || createCheck.kind !== 'ok'}
							>{creating ? 'creating…' : 'create'}</button
						>
					</form>
					{#if createProblem !== null}
						<p class="error-text name-problem" id="create-name-problem">
							{createProblem}
						</p>
					{/if}
					{#if shelf.playlists.length === 0}
						<p class="muted note">
							none yet. name one above, then fill it from the library with
							“add”.
						</p>
					{:else}
						<ul class="entries" role="list">
							{#each shelf.playlists as p (p.id)}
								<li class="entry">
									<button
										class="row"
										data-playlist={p.id}
										onclick={() => openPlaylist(p)}
									>
										<span class="lead" aria-hidden="true">
											<span class="marker-box" class:holds-now={holdsNow(p)}
											></span>
										</span>
										<span class="text">
											<span class="title"
												>{p.name}<span class="slash muted">/</span></span
											>
											<span class="sub muted tnum"
												>{summaryLine(p.tracks, p.duration_ms)}</span
											>
										</span>
									</button>
									<button
										class="btn-secondary row-play"
										disabled={p.tracks === 0 || starting === p.object_id}
										aria-label="play {p.name}"
										onclick={() => play(p.server, p.object_id)}
										>{starting === p.object_id ? '…' : 'play'}</button
									>
								</li>
							{/each}
						</ul>
					{/if}
				{/if}
			{:else}
				{@const v = view}
				<div class="pl-head">
					{#if v.mode.kind === 'rename'}
						<!-- No "back" meanwhile: "cancel" is the way out, and on a
						     phone the name needs the room. -->
						{@const saving = v.mode.saving}
						<form class="rename" onsubmit={saveRename}>
							<input
								type="text"
								aria-label="playlist name"
								autocomplete="off"
								aria-invalid={renameProblem !== null}
								aria-describedby={renameProblem !== null
									? 'rename-name-problem'
									: undefined}
								bind:value={renameDraft}
								onkeydown={renameKey}
								disabled={saving}
							/>
							<button
								type="submit"
								disabled={saving || renameCheck.kind !== 'ok'}
								>{saving ? 'saving…' : 'save'}</button
							>
							<button
								type="button"
								class="btn-secondary"
								disabled={saving}
								onclick={() => setMode({ kind: 'browse' })}>cancel</button
							>
						</form>
					{:else}
						<button class="btn-secondary back" onclick={toList}>back</button>
						<h3 class="pl-name"><mark>{v.name}</mark></h3>
					{/if}
				</div>
				{#if v.mode.kind === 'rename' && renameProblem !== null}
					<p class="error-text name-problem" id="rename-name-problem">
						{renameProblem}
					</p>
				{/if}

				{#if v.load.kind === 'loading'}
					<p class="muted note">loading…</p>
				{:else if v.load.kind === 'failed'}
					<p class="note">
						<span class="error-text">{v.load.error}</span>
						<button class="btn-secondary btn-small" onclick={() => reload(v.id)}
							>retry</button
						>
					</p>
				{:else}
					{@const pl = v.load.playlist}
					{@const missing = pl.entries.filter((e) => !e.available).length}
					{@const playable = pl.entries.length - missing}
					<div class="pl-bar">
						<p class="muted tnum pl-meta">
							{summaryLine(pl.tracks, pl.duration_ms)}{missing
								? ` · ${missing} missing`
								: ''}
						</p>
						{#if v.mode.kind === 'browse'}
							<div class="actions">
								<button
									class="btn-secondary"
									disabled={playable === 0 || starting === pl.object_id}
									aria-label="play {pl.name}"
									onclick={() => play(pl.server, pl.object_id)}
									>{starting === pl.object_id ? 'starting…' : 'play'}</button
								>
								<button
									class="btn-secondary"
									data-act="edit"
									disabled={pl.entries.length === 0}
									onclick={() => setMode({ kind: 'edit' })}>edit</button
								>
								<button
									class="btn-secondary"
									data-act="rename"
									onclick={() => setMode({ kind: 'rename', saving: false })}
									>rename</button
								>
								<button
									class="btn-secondary"
									data-act="delete"
									onclick={() => setMode({ kind: 'delete', deleting: false })}
									>delete</button
								>
							</div>
						{:else if v.mode.kind === 'edit'}
							<div class="actions">
								{#if savingId === pl.id}
									<span class="muted saving">saving…</span>
								{/if}
								<button
									data-act="done"
									onclick={() => setMode({ kind: 'browse' })}>done</button
								>
							</div>
						{/if}
					</div>

					{#if v.mode.kind === 'delete'}
						{@const deleting = v.mode.deleting}
						<div class="confirm" role="group" aria-labelledby="pl-confirm">
							<p id="pl-confirm">
								delete “{pl.name}” for good? its tracks stay in the library.
							</p>
							<div class="actions">
								<button
									class="btn-secondary danger"
									disabled={deleting}
									onclick={confirmDelete}
									>{deleting ? 'deleting…' : 'delete'}</button
								>
								<button
									class="btn-secondary"
									data-act="keep"
									disabled={deleting}
									onclick={() => setMode({ kind: 'browse' })}>keep</button
								>
							</div>
						</div>
					{/if}

					{#if pl.entries.length === 0}
						<p class="muted note">
							empty. find an album or a track in the library below and tap
							“add”.
						</p>
					{:else}
						<ol class="entries" role="list">
							{#each pl.entries as e, i (e.entry)}
								{@const now = isNow(e)}
								<li class="entry" class:missing={!e.available}>
									{#if v.mode.kind === 'edit'}
										<div class="row still">
											<span class="num muted tnum">{i + 1}</span>
											<span class="text">
												<span class="title">{e.title}</span>
												<span class="sub muted"
													>{e.available
														? byline(e)
														: 'missing from the library'}</span
												>
											</span>
										</div>
										<div class="moves">
											<button
												class="btn-secondary"
												data-entry={e.entry}
												data-act="up"
												disabled={i === 0}
												aria-label="move {e.title} up"
												onclick={() => move(pl, i, 'up')}>up</button
											>
											<button
												class="btn-secondary"
												data-entry={e.entry}
												data-act="down"
												disabled={i === pl.entries.length - 1}
												aria-label="move {e.title} down"
												onclick={() => move(pl, i, 'down')}>down</button
											>
											<button
												class="btn-secondary"
												data-entry={e.entry}
												data-act="remove"
												aria-label="remove {e.title} from {pl.name}"
												onclick={() => removeEntry(pl, i)}>remove</button
											>
										</div>
									{:else if e.available}
										<button
											class="row"
											disabled={starting === e.object_id}
											aria-current={now ? 'true' : undefined}
											onclick={() => play(pl.server, e.object_id)}
										>
											<span class="num muted tnum">{i + 1}</span>
											<span class="text">
												<span class="title"
													>{#if now}<mark>{e.title}</mark
														>{:else}{e.title}{/if}</span
												>
												{#if byline(e)}<span class="sub muted">{byline(e)}</span
													>{/if}
											</span>
											<span class="meta muted tnum">
												{#if starting === e.object_id}starting…{:else if e.duration_ms !== null}{formatDuration(
														e.duration_ms
													)}{/if}
											</span>
										</button>
									{:else}
										<!-- Its file left the library: listed, so the playlist
										     reads true, but nothing to play. -->
										<div class="row still">
											<span class="num tnum">{i + 1}</span>
											<span class="text">
												<span class="title">{e.title}</span>
												{#if byline(e)}<span class="sub">{byline(e)}</span>{/if}
											</span>
											<span class="meta">missing</span>
										</div>
									{/if}
								</li>
							{/each}
						</ol>
					{/if}
				{/if}
			{/if}
		</div>
	</Disclosure>
	<!-- Outside the disclosure, so it's heard however the section stands. -->
	<p class="sr-only" aria-live="polite">{announcement}</p>
{/if}

<style>
	.note {
		font-size: 0.875rem;
		margin: 0.5rem 0 0;
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 0.75rem;
		overflow-wrap: anywhere;
	}

	.note .error-text {
		margin: 0;
	}

	.note button {
		min-height: var(--touch);
		min-width: var(--touch);
	}

	/* A field and its button, one line, a thumb tall. */
	.create,
	.rename {
		display: flex;
		gap: 0.5rem;
		min-width: 0;
	}

	.create {
		margin: 0.25rem 0 0.75rem;
	}

	/*
	 * Under the field it is about, as close to it in both forms: the create
	 * form carries a margin of its own below, which would otherwise hold the
	 * message three times as far from its field as the rename form's.
	 */
	.name-problem {
		margin: 0.25rem 0 0.75rem;
	}

	.create:has(+ .name-problem) {
		margin-bottom: 0;
	}

	.create input,
	.rename input {
		flex: 1;
		min-width: 0;
		height: var(--touch);
	}

	.create button,
	.rename button {
		flex: none;
		min-height: var(--touch);
		padding: 0 1rem;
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
	}

	.entry .row {
		flex: 1;
		min-width: 0;
		font-size: 0.875rem;
	}

	.still {
		cursor: default;
	}

	/* Gone from the library: there, but plainly not playable. */
	.missing .still {
		color: var(--muted);
	}

	.missing .title {
		text-decoration: line-through;
		text-decoration-color: var(--border);
	}

	.lead {
		flex: none;
		display: inline-flex;
		align-items: center;
		justify-content: center;
	}

	.marker-box.holds-now {
		background: var(--yellow);
		border-color: var(--fg);
	}

	.num {
		flex: none;
		min-width: 1.5rem;
		text-align: right;
		font-size: 0.75rem;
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

	.row-play::after {
		content: '';
		position: absolute;
		inset: -0.25rem 0;
	}

	.pl-head {
		display: flex;
		align-items: center;
		gap: 0.75rem;
		min-height: var(--touch);
		margin-top: 0.25rem;
	}

	.back {
		flex: none;
		min-height: var(--touch);
		padding: 0 0.75rem;
	}

	.pl-name {
		margin: 0;
		min-width: 0;
		font-size: 1rem;
		overflow-wrap: anywhere;
	}

	.rename {
		flex: 1;
	}

	.pl-bar {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		justify-content: space-between;
		gap: 0.5rem 1rem;
		margin: 0.5rem 0;
	}

	.pl-meta {
		margin: 0;
		font-size: 0.75rem;
	}

	.actions {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 0.5rem;
	}

	.actions button {
		min-height: var(--touch);
		padding: 0 0.75rem;
	}

	.saving {
		font-size: 0.75rem;
	}

	/* The one destructive control: the error colour, as text and edge. */
	.danger {
		color: #a00;
		border-color: #a00;
	}

	:global(:root.dark) .danger {
		color: #e05050;
		border-color: #e05050;
	}

	.confirm {
		margin: 0 0 0.75rem;
		padding: 0.75rem;
		border: 1px solid var(--fg);
	}

	.confirm p {
		margin: 0 0 0.5rem;
		font-size: 0.875rem;
		overflow-wrap: anywhere;
	}

	.moves {
		flex: none;
		display: flex;
		gap: 0.25rem;
		padding-left: 0.25rem;
	}

	.moves button {
		min-height: var(--touch);
		min-width: var(--touch);
		padding: 0 0.5rem;
		font-size: 0.75rem;
	}
</style>
