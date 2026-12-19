<script lang="ts">
	/**
	 * The yellow "+" under the header, and the pop-up it opens. The queue
	 * lives here, not in the pop-up: closing it hides the list and nothing
	 * else, and the button says how the uploads are getting on meanwhile.
	 * Files dropped anywhere on the page land here too.
	 */
	import { onMount, untrack } from 'svelte';
	import { APP_NAME } from './app';
	import {
		alreadyImported,
		api,
		ApiError,
		assertNever,
		errorMessage,
		isZip,
		UPLOAD_ACCEPT,
		uploadable,
		uploadFile,
		type AddedAlbum,
		type Collision,
		type LibraryInfo,
		type Skipped,
		type UploadHandle,
		type UploadOutcome
	} from './api';
	import {
		countOf,
		formatBytes,
		formatRateBps,
		skipReasonLabel,
		tooLarge,
		uploadErrorMessage
	} from './format';
	import { libraryChanged, openAlbum } from './libraryNav.svelte';
	import { live } from './live.svelte';
	import { flash, report } from './notice.svelte';
	import Sheet from './Sheet.svelte';

	/** Where one file in the queue is. */
	type RowState =
		| { kind: 'waiting' }
		| { kind: 'uploading'; loaded: number; total: number; bps: number }
		/** Every byte is out; the server is unpacking and indexing. */
		| { kind: 'unpacking' }
		| { kind: 'added'; albums: AddedAlbum[]; skipped: Skipped[] }
		| { kind: 'conflict'; collision: Collision }
		| { kind: 'no_audio'; message: string; skipped: Skipped[] }
		| { kind: 'failed'; message: string }
		| { kind: 'cancelled' };

	interface Row {
		id: number;
		/** Kept so "replace" can send the same bytes again. */
		file: File;
		replace: boolean;
		state: RowState;
	}

	/** What we know of this nems's own library. */
	type Lib =
		/** Still asking (or nems was unreachable, and we'll ask again). */
		| { kind: 'probing' }
		/** This nems serves no library: the section stays hidden. */
		| { kind: 'none' }
		/** It is listed as a server, but its details didn't load. */
		| { kind: 'unknown'; error: string }
		/** `error`: the last refresh failed, and `info` is from before it. */
		| { kind: 'ready'; info: LibraryInfo; error: string | null };

	/** What the button says while the pop-up is shut. */
	type Badge =
		| { kind: 'idle' }
		/** `queued`: files waiting behind this one. */
		| { kind: 'sending'; pct: number; queued: number }
		| { kind: 'unpacking'; queued: number }
		/** Finished since the pop-up was last open; `trouble` need a look. */
		| { kind: 'finished'; total: number; trouble: number };

	const PROBE_RETRY_MS = 10_000;
	/** Named in a skipped-files line; the rest are counted. */
	const SKIPPED_NAMED = 5;

	let lib = $state.raw<Lib>({ kind: 'probing' });
	let rows = $state<Row[]>([]);
	let sheetOpen = $state(false);
	/** Rows that finished while the pop-up was shut, not yet seen. */
	let unseen = $state<number[]>([]);
	let dragging = $state(false);
	let rescanning = $state(false);
	/** Send every file with `replace`: no second 1.5 GB trip after a 409. */
	let replaceExisting = $state(false);
	/** For screen readers: how the last upload ended. */
	let announcement = $state('');
	let input: HTMLInputElement | undefined = $state();

	let nextId = 1;
	let running = false;
	let destroyed = false;
	let current: { id: number; handle: UploadHandle } | null = null;
	let probeTimer: ReturnType<typeof setTimeout> | undefined;

	const info = $derived(lib.kind === 'ready' ? lib.info : null);
	const libError = $derived.by(() => {
		switch (lib.kind) {
			case 'probing':
			case 'none':
				return null;
			case 'unknown':
				return lib.error;
			case 'ready':
				return lib.error;
			default:
				return assertNever(lib);
		}
	});
	const shown = $derived(lib.kind === 'unknown' || lib.kind === 'ready');
	const readOnly = $derived(info !== null && !info.writable);
	const limit = $derived(info?.upload_limit_bytes ?? null);
	/** Bytes are moving, or the server is working on them. */
	const busy = $derived(rows.some((r) => isActive(r.state)));
	/** Anything left that leaving the page would lose. */
	const working = $derived(
		rows.some((r) => isActive(r.state) || r.state.kind === 'waiting')
	);
	const finished = $derived(
		rows.filter((r) => r.state.kind !== 'waiting' && !isActive(r.state))
	);

	function isActive(s: RowState): boolean {
		switch (s.kind) {
			case 'uploading':
			case 'unpacking':
				return true;
			case 'waiting':
			case 'added':
			case 'conflict':
			case 'no_audio':
			case 'failed':
			case 'cancelled':
				return false;
			default:
				return assertNever(s);
		}
	}

	const badge = $derived.by((): Badge => {
		const queued = rows.filter((r) => r.state.kind === 'waiting').length;
		for (const r of rows) {
			const s = r.state;
			switch (s.kind) {
				case 'uploading':
					return { kind: 'sending', pct: percent(s), queued };
				case 'unpacking':
					return { kind: 'unpacking', queued };
				case 'waiting':
				case 'added':
				case 'conflict':
				case 'no_audio':
				case 'failed':
				case 'cancelled':
					continue;
				default:
					return assertNever(s);
			}
		}
		// Between one file and the next.
		if (queued) return { kind: 'sending', pct: 0, queued: queued - 1 };
		const fresh = rows.filter((r) => unseen.includes(r.id));
		if (fresh.length) {
			return {
				kind: 'finished',
				total: fresh.length,
				trouble: fresh.filter((r) => needsYou(r.state)).length
			};
		}
		return { kind: 'idle' };
	});

	/** On the button, beside the plus; null shows the plus alone. */
	const badgeText = $derived.by((): string | null => {
		switch (badge.kind) {
			case 'idle':
				return null;
			case 'sending':
				return `${badge.pct}%`;
			case 'unpacking':
				return 'unpacking';
			case 'finished':
				return badge.trouble ? countOf(badge.trouble, 'issues') : 'added';
			default:
				return assertNever(badge);
		}
	});

	const badgeLabel = $derived.by((): string => {
		switch (badge.kind) {
			case 'idle':
				return 'add music';
			case 'sending':
				return `add music — uploading, ${badge.pct}%${waitingText(badge.queued)}`;
			case 'unpacking':
				return `add music — unpacking an upload${waitingText(badge.queued)}`;
			case 'finished': {
				const done = `${countOf(badge.total, 'uploads')} finished`;
				const look = badge.trouble
					? `, ${badge.trouble} ${badge.trouble === 1 ? 'needs' : 'need'} a look`
					: '';
				return `add music — ${done}${look}`;
			}
			default:
				return assertNever(badge);
		}
	});

	/** The bar along the button's foot; null when nothing is moving. */
	const badgeFill = $derived.by((): number | null => {
		switch (badge.kind) {
			case 'sending':
				return badge.pct;
			case 'unpacking':
				return 100;
			case 'idle':
			case 'finished':
				return null;
			default:
				return assertNever(badge);
		}
	});

	function waitingText(n: number): string {
		return n ? `, ${n} more waiting` : '';
	}

	/** A finished row that wants the user: a decision, or a failure. */
	function needsYou(s: RowState): boolean {
		switch (s.kind) {
			case 'conflict':
			case 'no_audio':
			case 'failed':
				return true;
			case 'waiting':
			case 'uploading':
			case 'unpacking':
			case 'added':
			case 'cancelled':
				return false;
			default:
				return assertNever(s);
		}
	}

	// Open is seen.
	$effect(() => {
		if (!sheetOpen) return;
		untrack(() => {
			if (unseen.length) unseen = [];
		});
	});

	onMount(() => {
		probe();

		// Files dragged over the page open the pop-up to drop them in. Every
		// file drag is claimed, even where it can't be taken: a file dropped
		// on a page the browser would open in its place, and an upload
		// running here would go with it.
		const isFiles = (e: DragEvent) =>
			e.dataTransfer?.types.includes('Files') ?? false;
		const onDragOver = (e: DragEvent) => {
			if (!isFiles(e) || !e.dataTransfer) return;
			e.preventDefault();
			if (!shown || readOnly) {
				e.dataTransfer.dropEffect = 'none';
				return;
			}
			if (!sheetOpen && !document.querySelector('dialog:modal')) {
				sheetOpen = true;
			}
		};
		const onDrop = (e: DragEvent) => {
			if (!isFiles(e)) return;
			// The pop-up's own handler had it first.
			if (e.defaultPrevented) return;
			e.preventDefault();
			if (!shown || readOnly) return;
			add(Array.from(e.dataTransfer?.files ?? []));
			sheetOpen = true;
		};
		window.addEventListener('dragover', onDragOver);
		window.addEventListener('drop', onDrop);

		return () => {
			// Stop the queue, not just the file in flight: otherwise the
			// next one would start on a page that is gone.
			destroyed = true;
			clearTimeout(probeTimer);
			current?.handle.abort();
			window.removeEventListener('dragover', onDragOver);
			window.removeEventListener('drop', onDrop);
		};
	});

	// Leaving mid-upload loses it; ask first, but only then.
	$effect(() => {
		if (!working) return;
		const guard = (e: BeforeUnloadEvent) => {
			e.preventDefault();
			// Older browsers want a returnValue to show their prompt.
			e.returnValue = '';
		};
		window.addEventListener('beforeunload', guard);
		return () => window.removeEventListener('beforeunload', guard);
	});

	// A phone that sleeps mid-upload drops its wifi, and the upload with it.
	// The lock goes when the page is hidden; take it again on the way back.
	$effect(() => {
		if (!working || !('wakeLock' in navigator)) return;
		let lock: WakeLockSentinel | null = null;
		let done = false;
		const take = async () => {
			if (lock || document.visibilityState !== 'visible') return;
			try {
				const l = await navigator.wakeLock.request('screen');
				if (done) {
					void l.release();
					return;
				}
				lock = l;
				l.addEventListener('release', () => {
					if (lock === l) lock = null;
				});
			} catch {
				// Refused (battery saver, say): upload anyway.
			}
		};
		const onVisible = () => void take();
		void take();
		document.addEventListener('visibilitychange', onVisible);
		return () => {
			done = true;
			document.removeEventListener('visibilitychange', onVisible);
			lock?.release().catch(() => {});
			lock = null;
		};
	});

	/** Shown only when this nems has a library of its own. */
	async function probe() {
		const [libResult, servers] = await Promise.allSettled([
			api.library(),
			api.servers()
		]);
		if (destroyed) return;
		if (libResult.status === 'fulfilled') {
			lib = { kind: 'ready', info: libResult.value, error: null };
			return;
		}
		const e: unknown = libResult.reason;
		if (
			servers.status === 'fulfilled' &&
			servers.value.some((s) => s.origin === 'local')
		) {
			lib = { kind: 'unknown', error: errorMessage(e) };
		} else if (e instanceof ApiError && e.status === 404) {
			lib = { kind: 'none' };
		} else {
			// No answer either way (nems unreachable as the page opened).
			probeTimer = setTimeout(probe, PROBE_RETRY_MS);
		}
	}

	/** The library's details again; null when they didn't come. */
	async function refreshInfo(): Promise<LibraryInfo | null> {
		try {
			const fresh = await api.library();
			lib = { kind: 'ready', info: fresh, error: null };
			return fresh;
		} catch (e) {
			const error = errorMessage(e);
			lib =
				lib.kind === 'ready' ? { ...lib, error } : { kind: 'unknown', error };
			return null;
		}
	}

	async function rescan() {
		rescanning = true;
		try {
			lib = { kind: 'ready', info: await api.rescan(), error: null };
			libraryChanged();
		} catch (e) {
			report(e);
		} finally {
			rescanning = false;
		}
	}

	function sameFile(a: File, b: File): boolean {
		return (
			a.name === b.name &&
			a.size === b.size &&
			a.lastModified === b.lastModified
		);
	}

	/** A row that sending the same file again could change. */
	function retryable(s: RowState): boolean {
		switch (s.kind) {
			case 'failed':
			case 'cancelled':
				return true;
			case 'waiting':
			case 'uploading':
			case 'unpacking':
			case 'added':
			case 'conflict':
			case 'no_audio':
				return false;
			default:
				return assertNever(s);
		}
	}

	function add(files: File[]) {
		const notMusic: string[] = [];
		let listed = 0;
		for (const file of files) {
			if (!uploadable(file)) {
				notMusic.push(file.name);
				continue;
			}
			if (rows.some((r) => sameFile(r.file, file) && !retryable(r.state))) {
				listed++;
				continue;
			}
			const row: Row = {
				id: nextId++,
				file,
				replace: false,
				state: { kind: 'waiting' }
			};
			if (limit !== null && file.size > limit) {
				row.state = { kind: 'failed', message: tooLarge(limit) };
			}
			rows.push(row);
		}
		const left: string[] = [];
		if (notMusic.length) {
			left.push(`not a zip or audio, left out: ${notMusic.join(', ')}`);
		}
		if (listed) left.push(`${countOf(listed, 'files')} already listed`);
		if (left.length) flash(left.join(' · '), 'info');
		pump();
	}

	function picked(e: Event & { currentTarget: HTMLInputElement }) {
		add(Array.from(e.currentTarget.files ?? []));
		// Same file again must fire `change` again.
		e.currentTarget.value = '';
	}

	/** Anywhere in the pop-up, backdrop included, is somewhere to drop. */
	function dropped(e: DragEvent) {
		if (!e.dataTransfer?.types.includes('Files')) return;
		e.preventDefault();
		dragging = false;
		if (readOnly) return;
		add(Array.from(e.dataTransfer.files));
	}

	function dragOver(e: DragEvent) {
		// Only files; dragging a link across the page isn't ours to take.
		if (!e.dataTransfer?.types.includes('Files')) return;
		e.preventDefault();
		if (readOnly) {
			e.dataTransfer.dropEffect = 'none';
			return;
		}
		dragging = true;
	}

	/** Left the pop-up altogether, not just one element in it for another. */
	function dragLeave(e: DragEvent) {
		const sheet = e.currentTarget as HTMLElement;
		const into = e.relatedTarget;
		if (!(into instanceof Node && sheet.contains(into))) dragging = false;
	}

	function openSheet(e: MouseEvent & { currentTarget: HTMLElement }) {
		// Closing hands focus back to whatever had it; Safari doesn't give
		// it to a clicked button, so give it here.
		e.currentTarget.focus({ preventScroll: true });
		sheetOpen = true;
	}

	/** One at a time, in order: a phone's wifi has no bandwidth to share. */
	async function pump() {
		if (running) return;
		running = true;
		try {
			while (!destroyed) {
				const row = rows.find((r) => r.state.kind === 'waiting');
				if (!row) return;
				await send(row);
				// How it ended goes on the button until it has been seen.
				if (!sheetOpen && row.state.kind !== 'cancelled') {
					unseen.push(row.id);
				}
			}
		} finally {
			running = false;
		}
	}

	/**
	 * What nems would refuse before reading a byte, said before sending
	 * one: the browser often can't hear an early refusal over its own
	 * sending, and reports the hang-up as "unreachable".
	 */
	function precheck(file: File): string | null {
		if (!info) return null;
		if (!info.writable) return readOnlyText(info);
		if (file.size > info.upload_limit_bytes) {
			return tooLarge(info.upload_limit_bytes);
		}
		if (file.size > info.free_bytes) {
			return `not enough disk space on the server (${formatBytes(info.free_bytes)} free)`;
		}
		return null;
	}

	function readOnlyText(i: LibraryInfo): string {
		return (
			`the library is read-only on the server: ${APP_NAME} can't write to ` +
			`${i.dir} — chown it to the user ${APP_NAME} runs as, or run with ` +
			`--user. Browsing and playing still work.`
		);
	}

	async function send(row: Row) {
		const refusal = precheck(row.file);
		if (refusal) {
			row.state = { kind: 'failed', message: refusal };
			announce(row, `failed: ${refusal}`);
			return;
		}
		// A zip nems imported before stays here: the answer its upload
		// would get, without the trip. Asking for a replace skips the question.
		if (isZip(row.file) && !(row.replace || replaceExisting)) {
			const collision = await alreadyImported(row.file);
			// Cancelled while asking.
			if (destroyed || row.state.kind !== 'waiting') return;
			if (collision) {
				row.state = { kind: 'conflict', collision };
				announce(row, conflictText(collision));
				return;
			}
		}
		const startedAt = performance.now();
		row.state = { kind: 'uploading', loaded: 0, total: row.file.size, bps: 0 };
		const handle = uploadFile(row.file, {
			replace: row.replace || replaceExisting,
			onProgress: (loaded, total) => {
				const secs = (performance.now() - startedAt) / 1000;
				row.state = {
					kind: 'uploading',
					loaded,
					total,
					bps: secs > 0.25 ? loaded / secs : 0
				};
			},
			onSent: () => {
				row.state = { kind: 'unpacking' };
			}
		});
		current = { id: row.id, handle };
		const outcome = await handle.done;
		current = null;
		await settle(row, outcome);
	}

	async function settle(row: Row, outcome: UploadOutcome) {
		switch (outcome.kind) {
			case 'added': {
				const { albums, skipped } = outcome.result;
				row.state = { kind: 'added', albums, skipped };
				announce(
					row,
					`added ${albums.map((a) => `${a.artist} — ${a.title}`).join(', ')}`
				);
				libraryChanged();
				// Free space is less now; the next file is checked against it.
				await refreshInfo();
				return;
			}
			case 'conflict':
				row.state = { kind: 'conflict', collision: outcome.collision };
				announce(row, conflictText(outcome.collision));
				return;
			case 'no_audio':
				row.state = {
					kind: 'no_audio',
					message: outcome.message,
					skipped: outcome.skipped
				};
				announce(row, outcome.message);
				return;
			case 'unreachable': {
				const message = await whyUnreachable(row.file);
				row.state = { kind: 'failed', message };
				announce(row, `failed: ${message}`);
				return;
			}
			case 'failed': {
				const message = uploadErrorMessage(
					outcome.status,
					outcome.message,
					row.file.size,
					limit
				);
				row.state = { kind: 'failed', message };
				announce(row, `failed: ${message}`);
				// Read-only, or the disk filled: the zone should say so now.
				if (outcome.status === 503 || outcome.status === 507) {
					await refreshInfo();
				}
				return;
			}
			case 'cancelled':
				row.state = { kind: 'cancelled' };
				return;
			default:
				assertNever(outcome);
		}
	}

	/**
	 * The connection broke with no answer. nems is gone, or it refused early
	 * and hung up mid-send; if it answers now, it was the second.
	 */
	async function whyUnreachable(file: File): Promise<string> {
		if (!(await refreshInfo())) return `${APP_NAME} is unreachable`;
		return precheck(file) ?? `${APP_NAME} refused the upload`;
	}

	function announce(row: Row, what: string) {
		announcement = `${row.file.name}: ${what}`;
	}

	function replace(row: Row) {
		row.replace = true;
		row.state = { kind: 'waiting' };
		pump();
	}

	/** Stop the running upload, or take a waiting file off the queue. */
	function cancel(row: Row) {
		if (current?.id === row.id) current.handle.abort();
		else if (row.state.kind === 'waiting') row.state = { kind: 'cancelled' };
	}

	function dismiss(row: Row) {
		rows = rows.filter((r) => r.id !== row.id);
	}

	function clearFinished() {
		rows = rows.filter((r) => !finished.includes(r));
	}

	async function play(a: AddedAlbum) {
		const device = live.host;
		if (!device) {
			flash('no WiiM connected');
			return;
		}
		try {
			await api.play(device, a.server, a.id);
		} catch (e) {
			report(e);
		}
	}

	function percent(s: Extract<RowState, { kind: 'uploading' }>): number {
		return s.total > 0 ? Math.floor((s.loaded / s.total) * 100) : 0;
	}

	/** The bar: full while the server works, empty before anything moves. */
	function barPct(s: RowState): number {
		switch (s.kind) {
			case 'uploading':
				return percent(s);
			case 'unpacking':
			case 'added':
			case 'conflict':
			case 'no_audio':
				return 100;
			case 'waiting':
			case 'failed':
			case 'cancelled':
				return 0;
			default:
				return assertNever(s);
		}
	}

	function stateLabel(s: RowState): string {
		switch (s.kind) {
			case 'waiting':
				return 'waiting';
			case 'uploading':
				return `uploading ${percent(s)}%`;
			case 'unpacking':
				return 'unpacking…';
			case 'added':
				return 'added';
			case 'conflict':
				return 'already in library';
			case 'no_audio':
				return 'nothing added';
			case 'failed':
				return 'failed';
			case 'cancelled':
				return 'cancelled';
			default:
				return assertNever(s);
		}
	}

	function isError(s: RowState): boolean {
		return s.kind === 'failed' || s.kind === 'no_audio';
	}

	function conflictText(c: Collision): string {
		switch (c.kind) {
			case 'album':
				return `${c.artist} — ${c.album} is already in the library`;
			case 'track':
				return `“${c.track}” is already in ${c.artist} — ${c.album}`;
			default:
				return assertNever(c);
		}
	}

	function replaceLabel(c: Collision): string {
		switch (c.kind) {
			case 'album':
				return 'replace';
			case 'track':
				return 'replace track';
			default:
				return assertNever(c);
		}
	}

	function skippedLine(list: Skipped[]): string {
		const named = list
			.slice(0, SKIPPED_NAMED)
			.map((s) => `${s.name} (${skipReasonLabel(s.reason)})`);
		const more = list.length - named.length;
		return `skipped ${list.length}: ${named.join(', ')}${more > 0 ? `, and ${more} more` : ''}`;
	}

	const stats = $derived(
		info
			? [
					`this ${APP_NAME}`,
					countOf(info.albums, 'albums'),
					countOf(info.tracks, 'tracks'),
					formatBytes(info.bytes),
					`${formatBytes(info.free_bytes)} free`
				].join(' · ')
			: `this ${APP_NAME}`
	);
</script>

{#if shown}
	<button
		type="button"
		class="add-button"
		aria-label={badgeLabel}
		aria-haspopup="dialog"
		aria-controls="add-music-dialog"
		aria-expanded={sheetOpen}
		title="add music"
		onclick={openSheet}
	>
		<span class="plus" aria-hidden="true"></span>
		{#if badgeText !== null}
			<span class="badge-text tnum" aria-hidden="true">{badgeText}</span>
		{/if}
		{#if badgeFill !== null}
			<span class="fill" style:--pct="{badgeFill}%" aria-hidden="true"></span>
		{/if}
	</button>

	<Sheet
		id="add-music"
		title="add music"
		bind:open={sheetOpen}
		ondragover={dragOver}
		ondragleave={dragLeave}
		ondrop={dropped}
	>
		<div class="stats">
			<p class="muted">{stats}</p>
			<button
				class="btn-secondary btn-small"
				disabled={rescanning || busy}
				onclick={rescan}>{rescanning ? 'scanning…' : 'rescan'}</button
			>
		</div>
		{#if libError}
			<p class="muted note">library info unavailable: {libError}</p>
		{/if}

		{#if info && readOnly}
			<div class="zone off">
				<p class="big">uploads are off</p>
				<p class="muted hint">{readOnlyText(info)}</p>
			</div>
		{:else}
			<div class="zone" class:dragging>
				<button
					type="button"
					class="pick"
					data-initial-focus
					onclick={() => input?.click()}
				>
					<span class="big">pick files</span>
					<span class="muted hint"
						>or drop them anywhere on the page · bandcamp zips or audio{limit !==
						null
							? ` · up to ${formatBytes(limit)} each`
							: ''}</span
					>
				</button>
				<input
					bind:this={input}
					type="file"
					multiple
					accept={UPLOAD_ACCEPT}
					hidden
					onchange={picked}
				/>
			</div>
			<label class="option">
				<input type="checkbox" bind:checked={replaceExisting} />
				<span>replace what's already in the library</span>
			</label>
		{/if}

		{#if rows.length}
			<ul class="uploads" role="list">
				{#each rows as row (row.id)}
					{@const s = row.state}
					{@const name = row.file.name}
					<li class="item">
						<div class="line">
							<span class="name" title={name}>{name}</span>
							<span class="muted tnum size">{formatBytes(row.file.size)}</span>
						</div>
						<div class="line status">
							<span class="bar" style:--pct="{barPct(s)}%" aria-hidden="true"
							></span>
							<span class="state tnum" class:error-text={isError(s)}>
								{stateLabel(s)}
								{#if s.kind === 'uploading' && s.bps > 0}<span class="muted"
										>{formatRateBps(s.bps)}</span
									>{/if}
							</span>
							{#if s.kind === 'uploading' || s.kind === 'waiting'}
								<button
									class="btn-secondary btn-small"
									aria-label="cancel {name}"
									onclick={() => cancel(row)}>cancel</button
								>
							{:else if !isActive(s)}
								<button
									class="btn-secondary btn-small"
									aria-label="dismiss {name}"
									onclick={() => dismiss(row)}>clear</button
								>
							{/if}
						</div>

						{#if s.kind === 'added'}
							{#each s.albums as a}
								{@const album = `${a.artist} — ${a.title}`}
								<div class="line album">
									<span class="album-text">
										{album}
										<span class="muted"
											>· {countOf(a.tracks, 'tracks')}{a.replaced
												? ' · replaced'
												: ''}</span
										>
									</span>
									<button
										class="btn-secondary btn-small"
										aria-label="open {album}"
										onclick={() => {
											sheetOpen = false;
											openAlbum(a.server, a.id, a.title);
										}}>open</button
									>
									<button
										class="btn-secondary btn-small"
										aria-label="play {album}"
										onclick={() => play(a)}>play</button
									>
								</div>
							{/each}
							{#if s.skipped.length}
								<p class="muted fine">{skippedLine(s.skipped)}</p>
							{/if}
						{:else if s.kind === 'conflict'}
							<div class="line album">
								<span class="album-text">{conflictText(s.collision)}</span>
								<button
									class="btn-secondary btn-small"
									aria-label="{replaceLabel(s.collision)}: {name}"
									onclick={() => replace(row)}
									>{replaceLabel(s.collision)}</button
								>
							</div>
							{#if isZip(row.file)}
								<p class="muted fine">
									replace applies to the whole zip: every album in it that's
									already in the library is overwritten
								</p>
							{/if}
						{:else if s.kind === 'no_audio'}
							<p class="error-text msg">{s.message}</p>
							{#if s.skipped.length}
								<p class="muted fine">{skippedLine(s.skipped)}</p>
							{/if}
						{:else if s.kind === 'failed'}
							<p class="error-text msg">{s.message}</p>
						{/if}
					</li>
				{/each}
			</ul>
			{#if finished.length > 1}
				<button class="btn-secondary btn-small clear" onclick={clearFinished}
					>clear finished</button
				>
			{/if}
		{/if}
	</Sheet>
	<!-- Outside the pop-up: uploads go on, and are heard, while it's shut. -->
	<p class="sr-only" aria-live="polite">{announcement}</p>
{/if}

<style>
	/* The yellow box with the black plus, in either theme: text on yellow
	   is always #111. Header-sized; the target reaches thumb size beyond
	   it, invisibly, as the header's own controls do. */
	.add-button {
		position: relative;
		display: inline-flex;
		align-items: center;
		justify-content: center;
		gap: 0.4rem;
		min-width: 2rem;
		height: 2rem;
		padding: 0 0.5rem;
		border: 1px solid #111111;
		background: var(--yellow);
		color: #111111;
		font-size: 0.75rem;
		font-weight: 600;
		line-height: 1;
		white-space: nowrap;
	}

	.add-button::after {
		content: '';
		position: absolute;
		inset: -0.375rem;
	}

	/* Drawn, not typed: a glyph's plus sits on the font's maths axis, off
	   the box's centre, and thins out at this size. */
	.plus {
		position: relative;
		flex: none;
		width: 14px;
		height: 14px;
	}

	.plus::before,
	.plus::after {
		content: '';
		position: absolute;
		background: currentColor;
	}

	.plus::before {
		left: 0;
		right: 0;
		top: 6px;
		height: 2px;
	}

	.plus::after {
		top: 0;
		bottom: 0;
		left: 6px;
		width: 2px;
	}

	/* "  9%" and "42%" the same width: the box doesn't twitch per tick. */
	.badge-text {
		min-width: 4ch;
		text-align: right;
	}

	/* How far the file in flight has got, along the foot of the box. */
	.fill {
		position: absolute;
		left: 0;
		bottom: 0;
		height: 3px;
		width: var(--pct, 0%);
		background: #111111;
	}

	@media (hover: hover) {
		.add-button:hover:not(:disabled) {
			background: #111111;
			color: var(--yellow);
			border-color: var(--yellow);
		}

		.add-button:hover .fill {
			background: var(--yellow);
		}
	}

	.add-button:active:not(:disabled) {
		background: #111111;
		color: var(--yellow);
		border-color: var(--yellow);
	}

	.add-button:active .fill {
		background: var(--yellow);
	}

	.stats {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 0.75rem;
		margin: 0.25rem 0 0.75rem;
	}

	.stats p {
		margin: 0;
		font-size: 0.875rem;
		min-width: 0;
		overflow-wrap: anywhere;
	}

	.stats button {
		flex: none;
		min-height: var(--touch);
	}

	.note {
		font-size: 0.875rem;
		margin: 0 0 0.75rem;
		overflow-wrap: anywhere;
	}

	.zone {
		border: 2px dashed var(--border);
		transition:
			border-color 0.15s ease,
			background 0.15s ease;
	}

	.zone.dragging {
		border-color: var(--yellow);
		background: var(--yellow-wash);
	}

	/* No target, and nothing that looks like one. */
	.zone.off {
		border-style: solid;
		padding: 1rem;
		text-align: center;
	}

	.zone.off p {
		margin: 0;
		overflow-wrap: anywhere;
	}

	.zone.off p + p {
		margin-top: 0.25rem;
	}

	/* The whole box is the button: the biggest target on the page. */
	button.pick {
		display: flex;
		flex-direction: column;
		align-items: center;
		justify-content: center;
		gap: 0.25rem;
		width: 100%;
		min-height: 7rem;
		padding: 1rem;
		border: 0;
		background: transparent;
		color: var(--fg);
		font-weight: 400;
		text-align: center;
	}

	.big {
		font-weight: 600;
	}

	.hint {
		font-size: 0.75rem;
		line-height: 1.5;
	}

	@media (hover: hover) {
		.zone:not(.off):hover {
			border-color: var(--yellow);
		}

		button.pick:hover:not(:disabled) {
			background: var(--yellow-wash);
			color: var(--fg);
			border: 0;
		}
	}

	button.pick:active:not(:disabled) {
		background: var(--yellow-wash);
		color: var(--fg);
	}

	/* A label row a thumb tall, the box square like everything else. */
	.option {
		display: flex;
		align-items: center;
		gap: 0.75rem;
		min-height: var(--touch);
		margin: 0.25rem 0 0;
		font-weight: 400;
		cursor: pointer;
	}

	.option input {
		appearance: none;
		-webkit-appearance: none;
		flex: none;
		width: 1.25rem;
		height: 1.25rem;
		margin: 0;
		padding: 0;
		border: 1px solid var(--fg);
		background: transparent;
		cursor: pointer;
	}

	.option input:checked {
		background: var(--yellow);
		border-color: #111111;
	}

	.option input:focus {
		box-shadow: none;
	}

	.option input:focus-visible {
		outline: 2px solid var(--yellow);
		outline-offset: 2px;
	}

	.uploads {
		list-style: none;
		margin: 0.75rem 0 0;
		padding: 0;
		border-top: 1px solid var(--border);
	}

	.item {
		padding: 0.5rem 0.25rem;
		border-bottom: 1px solid var(--border);
		font-size: 0.875rem;
	}

	.line {
		display: flex;
		align-items: center;
		gap: 0.75rem;
		min-width: 0;
	}

	.name {
		flex: 1;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}

	.size {
		flex: none;
		font-size: 0.75rem;
	}

	.status {
		margin-top: 0.25rem;
		flex-wrap: wrap;
	}

	/* The volume bar's look: a thin bordered track filled with yellow. */
	.bar {
		flex: 1 1 6rem;
		min-width: 4rem;
		height: 0.5rem;
		border: 1px solid var(--fg);
		background: linear-gradient(
			to right,
			var(--yellow) var(--pct, 0%),
			transparent var(--pct, 0%)
		);
	}

	/* `.error-text` supplies the colour when it failed; not its size. */
	.state {
		flex: none;
		font-size: 0.75rem;
		margin: 0;
	}

	.status button,
	.album button {
		flex: none;
		min-height: var(--touch);
		min-width: var(--touch);
	}

	.album {
		margin-top: 0.25rem;
	}

	.album-text {
		flex: 1;
		min-width: 0;
		overflow-wrap: anywhere;
	}

	.fine {
		font-size: 0.75rem;
		margin: 0.25rem 0 0;
		overflow-wrap: anywhere;
	}

	.msg {
		margin: 0.25rem 0 0;
		overflow-wrap: anywhere;
	}

	.clear {
		margin-top: 0.5rem;
		min-height: var(--touch);
	}
</style>
