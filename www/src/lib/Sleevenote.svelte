<script lang="ts">
	/**
	 * Top-header button and compact modal sheet for two-way Sleevenote sync.
	 * Probes `/api/sleevenote` on mount. Where sync can't be used, because it
	 * is disabled (404) or this nems has no writable library
	 * (`available: false`), the logo stays as a plain link to sleevenote.com,
	 * so the header doesn't change shape and the logo still says what it is.
	 * Nothing shows until nems has answered either way.
	 */
	import { onMount, tick, untrack } from 'svelte';
	import {
		api,
		ApiError,
		type SleevenoteProgress,
		type SleevenoteStatus
	} from './api';
	import { countOf } from './format';
	import { libraryChanged } from './libraryNav.svelte';
	import { flash, report } from './notice.svelte';
	import Sheet from './Sheet.svelte';
	import { refreshOnReturn } from './util';

	let {
		onopen
	}: {
		/** The sheet is opening: the caller closes whatever it would overlap. */
		onopen?: () => void;
	} = $props();

	const POLL_MS = 750;
	const PROBE_RETRY_MS = 10_000;
	/** The least time between two refreshes on coming back. */
	const AGAIN_MIN_MS = 1000;

	let open = $state(false);
	let status = $state<SleevenoteStatus | null>(null);
	let absent = $state(false);
	let confirmingUnpair = $state(false);
	let hostDraft = $state('');
	let codeDraft = $state('');
	let pairing = $state(false);
	let unpairing = $state(false);
	let discovering = $state(false);
	let requestingCode = $state(false);
	let startingSync = $state(false);
	let announcement = $state('');
	let body: HTMLElement | undefined = $state();

	let destroyed = false;
	let polling = false;
	let probeTimer: ReturnType<typeof setTimeout> | undefined;
	/** The `finished_at` of the last sync summary we already reacted to. */
	let seenFinishedAt: number | null = null;
	let initialized = false;

	const visible = $derived(!absent && status !== null && status.available);
	/** Known to be unusable here, as opposed to not yet known. */
	const off = $derived(absent || (status !== null && !status.available));
	const syncState = $derived(status?.state ?? 'idle');
	const busy = $derived(
		syncState !== 'idle' ||
			pairing ||
			unpairing ||
			discovering ||
			requestingCode ||
			startingSync
	);
	const buttonLabel = $derived(
		syncState === 'syncing' ? 'sleevenote — syncing…' : 'sleevenote'
	);

	// Back in view with the sheet open: what's there now, not what was there
	// when it was last looked at.
	const whenBack = refreshOnReturn(
		() => void refreshQuiet(),
		AGAIN_MIN_MS,
		() => open && !absent
	);

	onMount(() => {
		void probe();
		const stopWhenBack = whenBack.listen();
		return () => {
			destroyed = true;
			clearTimeout(probeTimer);
			stopWhenBack();
		};
	});

	// Refresh when opened so pairing or sync started elsewhere shows up.
	$effect(() => {
		if (!open) {
			confirmingUnpair = false;
			return;
		}
		untrack(() => {
			whenBack.reset();
			whenBack.ask();
		});
	});

	// Poll while a sync (or discovery) is active, even if the sheet is closed.
	$effect(() => {
		const active = syncState === 'syncing' || syncState === 'discovering';
		if (!active) return;
		const timer = setInterval(() => {
			void poll();
		}, POLL_MS);
		return () => clearInterval(timer);
	});

	function adopt(fresh: SleevenoteStatus) {
		const prevState = status?.state ?? 'idle';
		status = fresh;
		if (!fresh.paired) {
			confirmingUnpair = false;
		}
		if (!initialized) {
			initialized = true;
			seenFinishedAt = fresh.last_sync?.finished_at ?? null;
			return;
		}
		const finished = fresh.last_sync;
		const justFinished =
			finished !== null &&
			finished.finished_at !== seenFinishedAt &&
			fresh.state !== 'syncing';
		if (justFinished) {
			seenFinishedAt = finished.finished_at;
			if (finished.pulled > 0) {
				libraryChanged();
			}
			const summary =
				finished.pulled > 0 || finished.pushed > 0
					? `sleevenote sync done: ${finished.pulled} pulled, ${finished.pushed} pushed`
					: 'sleevenote sync done — already in sync';
			announcement = summary;
			if (prevState === 'syncing' && !fresh.error && finished.failed === 0) {
				flash(summary, 'info');
			}
		}
	}

	async function probe() {
		try {
			const fresh = await api.sleevenote();
			if (destroyed) return;
			adopt(fresh);
		} catch (e) {
			if (destroyed) return;
			if (e instanceof ApiError && e.status === 404) {
				absent = true;
				return;
			}
			probeTimer = setTimeout(probe, PROBE_RETRY_MS);
		}
	}

	async function refreshQuiet() {
		try {
			const fresh = await api.sleevenote();
			if (!destroyed) adopt(fresh);
		} catch {
			// Quiet refresh leaves the last known status on screen.
		}
	}

	async function poll() {
		if (polling || destroyed) return;
		polling = true;
		try {
			const fresh = await api.sleevenote();
			if (!destroyed) adopt(fresh);
		} catch {
			// Keep polling until the next tick or the user acts.
		} finally {
			polling = false;
		}
	}

	function toggle() {
		if (!open) onopen?.();
		open = !open;
	}

	async function focusSoon(selector: string) {
		await tick();
		body?.querySelector<HTMLElement>(selector)?.focus();
	}

	async function discover() {
		if (busy) return;
		discovering = true;
		try {
			const host = hostDraft.trim() || null;
			const fresh = await api.sleevenoteDiscover({ host, ftp_port: null });
			if (destroyed) return;
			adopt(fresh);
			if (fresh.discovered) {
				flash(
					`found ${fresh.discovered.name} at ${fresh.discovered.ip}`,
					'info'
				);
			} else if (!fresh.error) {
				flash('no sleevenote found in transfer mode', 'info');
			}
		} catch (e) {
			report(e);
			await refreshQuiet();
		} finally {
			discovering = false;
		}
	}

	async function requestCode() {
		if (busy) return;
		requestingCode = true;
		try {
			const host = hostDraft.trim() || null;
			const fresh = await api.sleevenoteCode({ host, ftp_port: null });
			if (destroyed) return;
			adopt(fresh);
			flash('code requested — check your sleevenote screen', 'info');
			void focusSoon('input[name="code"]');
		} catch (e) {
			report(e);
			await refreshQuiet();
		} finally {
			requestingCode = false;
		}
	}

	async function pair(e: SubmitEvent) {
		e.preventDefault();
		const code = codeDraft.trim();
		if (!code || busy) return;
		pairing = true;
		try {
			const host = hostDraft.trim() || null;
			const fresh = await api.sleevenotePair({ host, ftp_port: null, code });
			if (destroyed) return;
			adopt(fresh);
			codeDraft = '';
			if (fresh.paired) {
				const msg = `paired with ${fresh.paired.name}`;
				announcement = msg;
				flash(msg, 'info');
			}
		} catch (e) {
			report(e);
			await refreshQuiet();
		} finally {
			pairing = false;
		}
	}

	function askUnpair() {
		confirmingUnpair = true;
		void focusSoon('[data-act="keep"]');
	}

	function cancelUnpair() {
		confirmingUnpair = false;
		void focusSoon('[data-act="unpair"]');
	}

	async function confirmUnpair() {
		if (unpairing) return;
		const name = status?.paired?.name ?? 'sleevenote';
		unpairing = true;
		try {
			const fresh = await api.sleevenoteUnpair();
			if (destroyed) return;
			adopt(fresh);
			confirmingUnpair = false;
			const msg = `unpaired ${name}`;
			announcement = msg;
			flash(msg, 'info');
		} catch (e) {
			report(e);
			await refreshQuiet();
		} finally {
			unpairing = false;
		}
	}

	async function syncNow() {
		if (busy) return;
		startingSync = true;
		try {
			const fresh = await api.sleevenoteSync();
			if (destroyed) return;
			adopt(fresh);
		} catch (e) {
			report(e);
			await refreshQuiet();
		} finally {
			startingSync = false;
		}
	}

	function formatTime(unixSec: number | null): string {
		if (unixSec === null || unixSec <= 0) return 'never synced';
		const d = new Date(unixSec * 1000);
		const diffSec = Math.floor((Date.now() - d.getTime()) / 1000);
		if (diffSec >= 0 && diffSec < 60) return 'just now';
		if (diffSec >= 60 && diffSec < 3600) {
			return `${Math.floor(diffSec / 60)}m ago`;
		}
		if (diffSec >= 3600 && diffSec < 86400) {
			return `${Math.floor(diffSec / 3600)}h ago`;
		}
		return d.toLocaleString(undefined, {
			month: 'short',
			day: 'numeric',
			hour: '2-digit',
			minute: '2-digit'
		});
	}

	/**
	 * How far through its current phase the sync is, or null in a phase with
	 * nothing to count. Not `pulled` or `pushed` over their totals: those
	 * count only what succeeded, so a failed pull would leave the bar short
	 * for good, and `pushed` stays 0 until the uploads are over.
	 */
	function progressPercent(p: SleevenoteProgress): number | null {
		if (p.phase_total <= 0) return null;
		return Math.min(100, Math.floor((p.phase_done / p.phase_total) * 100));
	}
</script>

{#snippet logo()}
	<svg class="logo" viewBox="0 0 51 54" fill="none" aria-hidden="true">
		<path
			d="M50.161 0.457031L14.1208 3.41835V37.1922V43.4406C12.6595 42.9964 10.9746 42.8632 9.06596 43.026C6.5758 43.2037 4.41369 43.87 2.66909 44.9657C0.894667 46.1206 0 47.3792 0 48.7562C0 50.1332 0.894667 51.2437 2.66909 52.0581C4.41369 52.902 6.56089 53.213 9.06596 53.0057C11.571 52.828 13.7182 52.1617 15.4628 51.0068C16.2531 50.533 16.8943 49.8223 17.3715 48.9635C17.8188 48.1195 18.0574 47.2903 18.117 46.3723V36.8221L50.1759 34.2457L50.161 0.457031Z"
			fill="currentColor"
		/>
	</svg>
{/snippet}

{#if off}
	<a
		class="header-control header-control-square off"
		href="https://sleevenote.com"
		target="_blank"
		rel="noopener noreferrer"
		aria-label="sleevenote sync is off here: open sleevenote.com"
		title="sleevenote sync is off here · sleevenote.com"
	>
		{@render logo()}
	</a>
{:else if visible && status}
	<button
		type="button"
		class="header-control header-control-square"
		class:active={open || syncState === 'syncing'}
		aria-label={buttonLabel}
		title={buttonLabel}
		aria-haspopup="dialog"
		aria-expanded={open}
		aria-controls="sleevenote-dialog"
		onclick={toggle}
	>
		{@render logo()}
	</button>

	<Sheet id="sleevenote" title="sleevenote" variant="compact" bind:open>
		<div class="body" bind:this={body}>
			{#if status.paired}
				{@const p = status.paired}
				<p class="status-line tnum">
					<mark>{p.name}</mark>
					<span class="muted">
						· {p.last_ip} · {countOf(p.synced_tracks, 'tracks')} · {formatTime(
							p.last_synced_at
						)}
					</span>
				</p>

				<div class="actions">
					<button
						type="button"
						data-initial-focus
						disabled={busy}
						onclick={syncNow}
					>
						{syncState === 'syncing' || startingSync ? 'syncing…' : 'sync now'}
					</button>
					<button
						type="button"
						class="btn-secondary"
						disabled={busy}
						onclick={discover}
					>
						{syncState === 'discovering' || discovering
							? 'discovering…'
							: 'discover'}
					</button>
					{#if !confirmingUnpair}
						<button
							type="button"
							class="btn-secondary"
							data-act="unpair"
							disabled={busy}
							onclick={askUnpair}>unpair</button
						>
					{/if}
				</div>

				{#if confirmingUnpair}
					<div class="confirm" role="group" aria-labelledby="sn-unpair-confirm">
						<span id="sn-unpair-confirm" class="confirm-text">
							unpair “{p.name}”?
						</span>
						<div class="confirm-actions">
							<button
								type="button"
								class="btn-secondary btn-small danger"
								disabled={unpairing}
								onclick={confirmUnpair}
								>{unpairing ? 'unpairing…' : 'unpair'}</button
							>
							<button
								type="button"
								class="btn-secondary btn-small"
								data-act="keep"
								disabled={unpairing}
								onclick={cancelUnpair}>keep</button
							>
						</div>
					</div>
				{/if}
			{:else}
				<div class="unpaired-row">
					{#if status.discovered}
						{@const d = status.discovered}
						<p class="discovered-line tnum">
							{d.name} <span class="muted">· {d.ip}:{d.http_port}</span>
						</p>
					{:else}
						<p class="discovered-line muted">not paired</p>
					{/if}
					<button
						type="button"
						class="btn-secondary btn-small discover-btn"
						disabled={busy}
						onclick={discover}
					>
						{syncState === 'discovering' || discovering
							? 'discovering…'
							: 'discover'}
					</button>
				</div>

				<form class="pair-form" onsubmit={pair}>
					<div class="fields">
						<div class="field">
							<label for="sn-host">host</label>
							<input
								id="sn-host"
								name="host"
								type="text"
								autocomplete="off"
								placeholder={status.discovered
									? status.discovered.ip
									: 'ip (optional)'}
								bind:value={hostDraft}
								disabled={busy}
							/>
						</div>
						<div class="field code-field">
							<label for="sn-code">code</label>
							<input
								id="sn-code"
								name="code"
								type="text"
								inputmode="numeric"
								autocomplete="one-time-code"
								placeholder="6-digit"
								required
								data-initial-focus
								bind:value={codeDraft}
								disabled={busy}
							/>
						</div>
					</div>
					<div class="actions">
						<button type="submit" disabled={busy || !codeDraft.trim()}>
							{pairing ? 'pairing…' : 'pair'}
						</button>
						<button
							type="button"
							class="btn-secondary"
							disabled={busy || (!status.discovered && !hostDraft.trim())}
							onclick={requestCode}
						>
							{requestingCode ? 'requesting…' : 'show code'}
						</button>
					</div>
				</form>
			{/if}

			{#if status.state === 'syncing'}
				{@const pr = status.progress}
				{@const pct = pr ? progressPercent(pr) : null}
				<div class="progress" aria-live="polite">
					<div class="progress-head">
						<span class="phase">{pr ? pr.phase : 'syncing'}…</span>
						{#if pr && pct !== null}
							<span class="muted tnum"
								>{pr.phase_done}/{pr.phase_total} · {pct}%</span
							>
						{/if}
					</div>
					{#if pr?.current_item}
						<p class="current-item muted">{pr.current_item}</p>
					{/if}
					{#if pct !== null}
						<div class="bar" aria-hidden="true">
							<div class="bar-fill" style:width="{pct}%"></div>
						</div>
					{/if}
					{#if pr}
						<p class="counts muted tnum">
							pulled {pr.pulled}{#if pr.total_to_pull > 0}/{pr.total_to_pull}{/if}
							· pushed {pr.pushed}{#if pr.total_to_push > 0}/{pr.total_to_push}{/if}
							· verified {pr.verified}
							{#if pr.skipped > 0}· skipped {pr.skipped}{/if}
						</p>
					{/if}
				</div>
			{:else if status.last_sync}
				{@const s = status.last_sync}
				<div class="summary">
					<p class="counts muted tnum">
						last sync {formatTime(s.finished_at)} · pulled {s.pulled} · pushed {s.pushed}
						· verified {s.verified}{#if s.deduplicated > 0}
							· deduplicated {s.deduplicated}{/if}{#if s.skipped > 0}
							· skipped {s.skipped}{/if}{#if s.failed > 0}
							· <span class="error-inline">failed {s.failed}</span>{/if}
					</p>
					{#if s.errors.length > 0}
						<ul class="errors" role="list">
							{#each s.errors as err}
								<li class="error-text">{err}</li>
							{/each}
						</ul>
					{/if}
				</div>
			{/if}

			{#if status.error}
				<p class="error-text status-error">{status.error}</p>
			{/if}
		</div>
	</Sheet>
	<p class="sr-only" aria-live="polite">{announcement}</p>
{/if}

<style>
	/* Off: the same square, quieter, so it reads as a link out rather than
	   a control that does something here. A single class, so it weighs less
	   than the header control's hover and active rules, which must still
	   win: the link lights up like the others under the pointer. */
	.off {
		color: var(--muted);
	}

	.logo {
		display: block;
		height: 1.05rem;
		width: auto;
	}

	.body {
		display: flex;
		flex-direction: column;
		gap: 0.75rem;
	}

	.status-line,
	.discovered-line {
		margin: 0;
		font-size: 0.875rem;
		overflow-wrap: anywhere;
	}

	.unpaired-row {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 0.75rem;
	}

	.discover-btn {
		flex: none;
		min-height: 2rem;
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

	.confirm {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		justify-content: space-between;
		gap: 0.5rem 0.75rem;
		padding: 0.5rem 0.75rem;
		border: 1px solid var(--fg);
		font-size: 0.875rem;
	}

	.confirm-text {
		overflow-wrap: anywhere;
	}

	.confirm-actions {
		display: flex;
		align-items: center;
		gap: 0.5rem;
	}

	.confirm-actions button {
		min-height: 2rem;
	}

	.danger {
		color: #a00;
		border-color: #a00;
	}

	:global(:root.dark) .danger {
		color: #e05050;
		border-color: #e05050;
	}

	.pair-form {
		display: flex;
		flex-direction: column;
		gap: 0.75rem;
	}

	.fields {
		display: flex;
		flex-wrap: wrap;
		gap: 0.5rem;
	}

	.field {
		flex: 2 1 11rem;
		min-width: 0;
	}

	.code-field {
		flex: 1 1 7rem;
	}

	.field label {
		font-size: 0.75rem;
		margin-bottom: 0.25rem;
	}

	.field input {
		width: 100%;
		height: var(--touch);
	}

	.progress {
		display: flex;
		flex-direction: column;
		gap: 0.35rem;
		padding-top: 0.75rem;
		border-top: 1px solid var(--border);
		font-size: 0.8125rem;
	}

	.progress-head {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 0.75rem;
	}

	.phase {
		font-weight: 600;
	}

	.current-item {
		margin: 0;
		font-size: 0.75rem;
		overflow-wrap: anywhere;
	}

	.bar {
		height: 0.4rem;
		border: 1px solid var(--fg);
		background: transparent;
	}

	.bar-fill {
		height: 100%;
		background: var(--yellow);
		transition: width 0.2s ease;
	}

	.summary {
		padding-top: 0.75rem;
		border-top: 1px solid var(--border);
	}

	.counts {
		margin: 0;
		font-size: 0.75rem;
		overflow-wrap: anywhere;
	}

	.error-inline {
		color: #a00;
		font-weight: 600;
	}

	:global(:root.dark) .error-inline {
		color: #e05050;
	}

	.errors {
		list-style: none;
		margin: 0.25rem 0 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		gap: 0.2rem;
	}

	.errors .error-text {
		margin: 0;
		font-size: 0.75rem;
		overflow-wrap: anywhere;
	}

	.status-error {
		margin: 0;
		overflow-wrap: anywhere;
	}
</style>
