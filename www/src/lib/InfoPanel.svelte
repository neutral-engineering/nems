<script lang="ts">
	/**
	 * The small "i" at the end of the header, and the panel under it: how
	 * much of this nems's disk the library takes and how much is left, what
	 * the library holds, and how the nems process is doing. Hover, keyboard
	 * focus or a tap opens it. The storage and library facts are left out
	 * when this nems has no library of its own.
	 */
	import { onMount } from 'svelte';
	import {
		api,
		ApiError,
		assertNever,
		errorMessage,
		type LibraryInfo,
		type ServerInfo
	} from './api';
	import {
		countOf,
		formatBytes,
		formatCpu,
		formatSpan,
		formatUptime
	} from './format';

	let {
		suppressed = false,
		onopen
	}: {
		/** Something else under the header is open and owns the space. */
		suppressed?: boolean;
		/** The panel is opening: the caller closes whatever it would cover. */
		onopen?: () => void;
	} = $props();

	/** One thing we fetch on open, and how that has gone. */
	type Fetched<T> =
		| { kind: 'unfetched' }
		/** 404: the server has none of this (no library). */
		| { kind: 'absent' }
		/** `value` is the last numbers we got; `error` the last failure. */
		| { kind: 'loaded'; value: T; error: string | null }
		| { kind: 'failed'; error: string };

	/** Why the panel is (or isn't) showing. */
	type View =
		| { kind: 'closed' }
		| { kind: 'hover' }
		| { kind: 'focus' }
		/** A tap or click: stays until tapped again, elsewhere, or Escape. */
		| { kind: 'pinned' };

	/** The server's counters when it said so, and when we heard them. */
	type InfoBase = {
		uptimeS: number;
		discoveryInS: number | null;
		heardAt: number;
	};

	let lib = $state<Fetched<LibraryInfo>>({ kind: 'unfetched' });
	let info = $state<Fetched<ServerInfo>>({ kind: 'unfetched' });
	let view = $state<View>({ kind: 'closed' });
	let infoBase = $state<InfoBase | null>(null);
	let now = $state(performance.now());
	let zone = $state<HTMLElement>();
	let button = $state<HTMLButtonElement>();

	const shown = $derived(view.kind !== 'closed' && !suppressed);

	onMount(() => {
		const onClick = (e: MouseEvent) => {
			if (!zone?.contains(e.target as Node)) close();
		};
		const onKey = (e: KeyboardEvent) => {
			if (e.key === 'Escape' && view.kind !== 'closed') {
				close();
				button?.focus();
			}
		};
		window.addEventListener('click', onClick);
		window.addEventListener('keydown', onKey);
		return () => {
			window.removeEventListener('click', onClick);
			window.removeEventListener('keydown', onKey);
		};
	});

	$effect(() => {
		if (suppressed) view = { kind: 'closed' };
	});

	// Uptime and discovery cooldown tick here while the panel shows; the
	// server isn't polled until the discovery countdown reaches zero.
	$effect(() => {
		if (!shown) return;
		now = performance.now();
		const t = setInterval(() => (now = performance.now()), 1000);
		return () => clearInterval(t);
	});

	// Once a ticking discovery cooldown hits zero while the panel is open,
	// re-read /api/info after the scan settles so the new countdown and any
	// newly found WiiMs show up.
	$effect(() => {
		if (!shown || !infoBase || discoveryInS !== 0) return;
		const t = setTimeout(() => {
			if (shown) void refreshInfo();
		}, 3500);
		return () => clearTimeout(t);
	});

	/** The fetch `prev` was before, now that `next` came back. */
	function settle<T>(
		prev: Fetched<T>,
		next: { ok: T } | { error: unknown }
	): Fetched<T> {
		if ('ok' in next) return { kind: 'loaded', value: next.ok, error: null };
		if (next.error instanceof ApiError && next.error.status === 404) {
			return { kind: 'absent' };
		}
		const error = errorMessage(next.error);
		return prev.kind === 'loaded'
			? { kind: 'loaded', value: prev.value, error }
			: { kind: 'failed', error };
	}

	async function refreshLibrary() {
		try {
			lib = settle(lib, { ok: await api.library() });
		} catch (error) {
			lib = settle(lib, { error });
		}
	}

	async function refreshInfo() {
		try {
			const got = await api.info();
			infoBase = {
				uptimeS: got.uptime_s,
				discoveryInS: got.discovery_in_s,
				heardAt: performance.now()
			};
			info = settle(info, { ok: got });
		} catch (error) {
			// A 404 from a server without /api/info is a failure here, not
			// "none": the process facts always exist.
			info =
				error instanceof ApiError && error.status === 404
					? { kind: 'failed', error: errorMessage(error) }
					: settle(info, { error });
		}
	}

	/** Independent: one failing leaves the other as it was. */
	function refresh() {
		void refreshLibrary();
		void refreshInfo();
	}

	function open(next: View) {
		if (view.kind === 'closed') {
			onopen?.();
			refresh();
		}
		view = next;
	}

	function close() {
		view = { kind: 'closed' };
	}

	function onclick() {
		if (view.kind === 'pinned') close();
		else open({ kind: 'pinned' });
	}

	function onpointerenter(e: PointerEvent) {
		if (e.pointerType === 'mouse' && view.kind === 'closed' && !suppressed) {
			open({ kind: 'hover' });
		}
	}

	function onpointerleave(e: PointerEvent) {
		if (e.pointerType === 'mouse' && view.kind === 'hover') close();
	}

	function onfocusin() {
		// Keyboard only: a tap or click also focuses, and then click decides.
		if (button?.matches(':focus-visible') && view.kind === 'closed') {
			open({ kind: 'focus' });
		}
	}

	function onfocusout(e: FocusEvent) {
		if (!zone?.contains(e.relatedTarget as Node | null)) close();
	}

	/** Library's share of what it and the free space add up to. */
	function share(l: LibraryInfo): number {
		const total = l.bytes + l.free_bytes;
		return total > 0 ? Math.min(100, (l.bytes / total) * 100) : 0;
	}

	/** What a fetch has to show: its numbers, if any, and its error, if any. */
	function body<T>(f: Fetched<T>): { value: T | null; error: string | null } {
		switch (f.kind) {
			case 'unfetched':
			case 'absent':
				return { value: null, error: null };
			case 'loaded':
				return { value: f.value, error: f.error };
			case 'failed':
				return { value: null, error: f.error };
			default:
				return assertNever(f);
		}
	}

	type Row = { label: string; value: string };

	/** The process block's rows; a fact the server couldn't tell has none. */
	function rows(
		i: ServerInfo,
		uptimeS: number,
		discoveryInS: number | null
	): Row[] {
		const out: Row[] = [];
		if (i.library) {
			out.push(
				{ label: 'music', value: formatSpan(i.library.duration_ms) },
				{ label: 'artists', value: String(i.library.artists) },
				{ label: 'playlists', value: String(i.library.playlists) }
			);
		}
		out.push({ label: 'uptime', value: formatUptime(uptimeS) });
		if (i.memory_rss_bytes !== null) {
			out.push({ label: 'memory', value: formatBytes(i.memory_rss_bytes) });
		}
		if (i.cpu_s !== null) {
			out.push({ label: 'cpu', value: formatCpu(i.cpu_s) });
		}
		out.push(
			{ label: 'watching', value: String(i.listeners) },
			{ label: 'wiims', value: String(i.devices) }
		);
		if (discoveryInS !== null) {
			out.push({
				label: 'discovery',
				value: discoveryInS === 0 ? 'scanning…' : `${discoveryInS}s`
			});
		}
		return out;
	}

	const libBody = $derived(body(lib));
	const infoBody = $derived(body(info));
	const elapsedS = $derived(
		infoBase ? Math.max(0, (now - infoBase.heardAt) / 1000) : 0
	);
	const uptimeS = $derived(infoBase ? infoBase.uptimeS + elapsedS : 0);
	const discoveryInS = $derived(
		infoBase && infoBase.discoveryInS !== null
			? Math.max(0, Math.ceil(infoBase.discoveryInS - elapsedS))
			: null
	);
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
	class="zone"
	bind:this={zone}
	{onpointerenter}
	{onpointerleave}
	{onfocusin}
	{onfocusout}
>
	<button
		bind:this={button}
		class="header-control header-control-square info"
		class:active={shown}
		aria-label="info"
		aria-expanded={shown}
		aria-controls="info-panel"
		{onclick}
	>
		i
	</button>

	<div
		class="panel"
		id="info-panel"
		role="group"
		aria-label="info"
		hidden={!shown}
	>
		{#if libBody.value || libBody.error}
			<div class="block">
				{#if libBody.value}
					{@const l = libBody.value}
					<dl class="rows tnum">
						<dt>library</dt>
						<dd>{formatBytes(l.bytes)}</dd>
						<dt>free</dt>
						<dd>{formatBytes(l.free_bytes)}</dd>
					</dl>
					<div
						class="bar"
						style:--pct="{share(l)}%"
						role="img"
						aria-label="library is {Math.round(
							share(l)
						)}% of library plus free space"
					></div>
					<p class="counts tnum">
						{countOf(l.albums, 'albums')} · {countOf(l.tracks, 'tracks')}
					</p>
					<p class="dir muted">{l.dir}</p>
					{#if !l.writable}
						<p class="ro">read-only</p>
					{/if}
				{/if}
				{#if libBody.error}
					<p class="error-text">couldn't load storage info: {libBody.error}</p>
				{/if}
			</div>
		{/if}
		{#if infoBody.value || infoBody.error}
			<div class="block">
				{#if infoBody.value}
					<dl class="rows tnum">
						{#each rows(infoBody.value, uptimeS, discoveryInS) as row (row.label)}
							<dt>{row.label}</dt>
							<dd>{row.value}</dd>
						{/each}
					</dl>
				{/if}
				{#if infoBody.error}
					<p class="error-text">couldn't load server info: {infoBody.error}</p>
				{/if}
			</div>
		{/if}
		{#if !libBody.value && !libBody.error && !infoBody.value && !infoBody.error}
			<p class="muted">loading…</p>
		{/if}
	</div>
</div>

<style>
	.zone {
		position: relative;
		flex: none;
		/* Above the "+" hanging under the header. */
		z-index: 2;
	}

	.info {
		font-size: 1rem;
		font-weight: 600;
		line-height: 1;
	}

	.panel {
		position: absolute;
		top: calc(100% + 0.5rem);
		right: 0;
		box-sizing: border-box;
		width: 17rem;
		max-width: calc(100vw - 2rem);
		/* Under the sticky header and above the sticky footer (each about
		   3.5rem, with the gap), scrolling inside when it is taller. */
		max-height: calc(100dvh - 9rem);
		overflow-y: auto;
		overscroll-behavior: contain;
		padding: 0.75rem;
		background: var(--bg);
		border: 1px solid var(--fg);
		font-size: 0.875rem;
		line-height: 1.4;
		text-align: left;
	}

	.panel[hidden] {
		display: none;
	}

	/* The 0.5rem gap is not hoverable on its own; bridge it so the pointer can
	   travel from the button to the panel. */
	.panel::before {
		content: '';
		position: absolute;
		left: 0;
		right: 0;
		bottom: 100%;
		height: 0.5rem;
	}

	.panel p {
		margin: 0;
	}

	.rows {
		display: grid;
		grid-template-columns: 1fr auto;
		gap: 0.15rem 1rem;
		margin: 0;
	}

	.rows dt {
		color: var(--muted);
	}

	.rows dd {
		margin: 0;
		text-align: right;
	}

	/* The blocks are told apart by one hairline. */
	.block + .block {
		margin-top: 0.75rem;
		padding-top: 0.75rem;
		border-top: 1px solid var(--border);
	}

	.bar {
		height: 4px;
		margin: 0.6rem 0;
		background: var(--border);
	}

	.bar::before {
		content: '';
		display: block;
		height: 100%;
		width: var(--pct);
		background: var(--yellow);
	}

	.counts {
		margin-bottom: 0.5rem;
	}

	.dir {
		overflow-wrap: anywhere;
		font-size: 0.75rem;
	}

	.ro {
		margin-top: 0.5rem;
	}

	@media (max-width: 600px) {
		.info {
			font-size: 0.8rem;
		}

		.panel {
			/* Nearly the whole column. */
			width: calc(100vw - 2rem);
		}
	}
</style>
