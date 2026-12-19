<script module lang="ts">
	/** What "add" was pressed on: one track, or every track in a container. */
	export type AddTarget =
		| { kind: 'track'; id: string; title: string }
		| { kind: 'container'; id: string; title: string };
</script>

<script lang="ts">
	/**
	 * "Add to playlist" from the library browser: pick a playlist, or name
	 * a new one, and the track (or the album, the artist…) goes on its end.
	 * Only for this nems's own library; the caller checks.
	 */
	import { untrack } from 'svelte';
	import { assertNever, PlaylistError, type PlaylistSummary } from './api';
	import { countOf } from './format';
	import { flash, report } from './notice.svelte';
	import PickList from './PickList.svelte';
	import { checkName, nameProblem, playlists } from './playlists.svelte';
	import Sheet from './Sheet.svelte';

	/** Where the chosen thing is going. */
	type Destination =
		| { kind: 'existing'; playlist: PlaylistSummary }
		| { kind: 'new'; name: string };

	type Step =
		| { kind: 'closed' }
		| { kind: 'choosing'; target: AddTarget }
		| { kind: 'sending'; target: AddTarget; to: Destination };

	/** PickList's `busy` for a new playlist: no row is it, all wait. */
	const NEW_KEY = '\u0000new';

	let step = $state.raw<Step>({ kind: 'closed' });
	let open = $state(false);
	let draft = $state('');

	const shelf = $derived(playlists.shelf);
	const draftCheck = $derived(checkName(draft));
	const draftProblem = $derived(nameProblem(draftCheck));
	const target = $derived(step.kind === 'closed' ? null : step.target);
	const busy = $derived.by((): string | null => {
		if (step.kind !== 'sending') return null;
		switch (step.to.kind) {
			case 'existing':
				return String(step.to.playlist.id);
			case 'new':
				return NEW_KEY;
			default:
				return assertNever(step.to);
		}
	});
	const items = $derived(
		playlists.list.map((p) => ({
			key: String(p.id),
			label: p.name,
			meta: p.tracks === 0 ? 'empty' : countOf(p.tracks, 'tracks'),
			current: false
		}))
	);

	// Shut (Escape, the backdrop, "close"): nothing more to choose. A send
	// already out still lands, and says so in the footer.
	$effect(() => {
		if (!open && untrack(() => step.kind === 'choosing')) {
			step = { kind: 'closed' };
		}
	});

	/** Open the chooser for this. The list is asked for again: it's shared. */
	export function choose(t: AddTarget) {
		step = { kind: 'choosing', target: t };
		draft = '';
		open = true;
		void playlists.refresh();
	}

	function pick(key: string) {
		const p = playlists.list.find((x) => String(x.id) === key);
		if (p && step.kind === 'choosing') {
			void send(step.target, { kind: 'existing', playlist: p });
		}
	}

	function createNew(e: SubmitEvent) {
		e.preventDefault();
		if (draftCheck.kind === 'ok' && step.kind === 'choosing') {
			void send(step.target, { kind: 'new', name: draftCheck.name });
		}
	}

	async function send(t: AddTarget, to: Destination) {
		step = { kind: 'sending', target: t, to };
		try {
			flash(await sent(t, to), 'info');
			open = false;
			step = { kind: 'closed' };
		} catch (e) {
			report(e);
			step = open ? { kind: 'choosing', target: t } : { kind: 'closed' };
			if (!(e instanceof PlaylistError)) return;
			switch (e.problem) {
				// The playlist was deleted elsewhere, the track rescanned
				// away, or the library turned read-only: the list is stale.
				case 'gone':
				case 'read_only':
					void playlists.refresh();
					return;
				case 'rejected':
				case 'unreachable':
				case 'failed':
					return;
				default:
					assertNever(e.problem);
			}
		}
	}

	/** Does it, and says what was done. */
	async function sent(t: AddTarget, to: Destination): Promise<string> {
		switch (to.kind) {
			case 'existing': {
				const before = to.playlist.tracks;
				const fresh = await playlists.append(to.playlist.id, [t.id]);
				return addedText(t, fresh.tracks - before, fresh.name);
			}
			case 'new': {
				const fresh = await playlists.create(to.name, [t.id]);
				return madeText(t, fresh.tracks, fresh.name);
			}
			default:
				return assertNever(to);
		}
	}

	function addedText(t: AddTarget, n: number, name: string): string {
		switch (t.kind) {
			case 'track':
				return `added “${t.title}” to “${name}”`;
			case 'container':
				return n > 0
					? `added ${countOf(n, 'tracks')} from “${t.title}” to “${name}”`
					: `nothing to add from “${t.title}”`;
			default:
				return assertNever(t);
		}
	}

	function madeText(t: AddTarget, n: number, name: string): string {
		switch (t.kind) {
			case 'track':
				return `made “${name}” with “${t.title}”`;
			case 'container':
				return `made “${name}” with ${countOf(n, 'tracks')} from “${t.title}”`;
			default:
				return assertNever(t);
		}
	}

	function whatText(t: AddTarget): string {
		switch (t.kind) {
			case 'track':
				return 'this track';
			case 'container':
				return 'every track in it';
			default:
				return assertNever(t);
		}
	}
</script>

<Sheet id="add-to-playlist" title="add to playlist" variant="compact" bind:open>
	{#if target}
		<p class="what">
			<mark>{target.title}</mark>
			<span class="muted">· {whatText(target)}</span>
		</p>
		{#if shelf.kind === 'loading'}
			<p class="muted note">loading playlists…</p>
		{:else if shelf.kind === 'failed'}
			<p class="note">
				<span class="error-text">playlists unavailable: {shelf.error}</span>
				<button
					class="btn-secondary btn-small"
					onclick={() => playlists.refresh()}>retry</button
				>
			</p>
		{:else if shelf.kind === 'none' || !shelf.writable}
			<p class="muted note">
				playlists can't be made: the library is read-only on the server.
			</p>
		{:else}
			{#if items.length}
				<PickList
					label="playlists"
					{items}
					{busy}
					busyLabel="adding…"
					onpick={pick}
				/>
			{/if}
			<form class="create" onsubmit={createNew}>
				<label for="add-to-playlist-new"
					>{items.length ? 'or a new one' : 'a new playlist'}</label
				>
				<div class="field">
					<input
						id="add-to-playlist-new"
						type="text"
						placeholder="name it"
						autocomplete="off"
						aria-invalid={draftProblem !== null}
						aria-describedby={draftProblem !== null
							? 'add-to-playlist-new-problem'
							: undefined}
						bind:value={draft}
						disabled={busy !== null}
					/>
					<button
						type="submit"
						disabled={busy !== null || draftCheck.kind !== 'ok'}
						>{busy === NEW_KEY ? 'creating…' : 'create'}</button
					>
				</div>
				{#if draftProblem !== null}
					<p class="error-text" id="add-to-playlist-new-problem">
						{draftProblem}
					</p>
				{/if}
			</form>
		{/if}
	{/if}
</Sheet>

<style>
	.what {
		margin: 0 0 0.75rem;
		font-size: 0.875rem;
		overflow-wrap: anywhere;
	}

	.note {
		font-size: 0.875rem;
		margin: 0;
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

	.create {
		margin-top: 1rem;
	}

	.create label {
		font-weight: 400;
		color: var(--muted);
	}

	.field {
		display: flex;
		gap: 0.5rem;
	}

	.field input {
		flex: 1;
		min-width: 0;
		height: var(--touch);
	}

	.field button {
		flex: none;
		min-height: var(--touch);
		padding: 0 1rem;
	}
</style>
