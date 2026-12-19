<script lang="ts">
	import { untrack } from 'svelte';
	import { storageKey } from './app';
	import { api, errorMessage, type Preset } from './api';
	import Disclosure from './Disclosure.svelte';
	import { live } from './live.svelte';
	import { report } from './notice.svelte';

	/**
	 * Presets live on the WiiM, not in nems, so a list belongs to the device
	 * it was loaded from: preset 3 on one speaker is another station on the
	 * next, and a tap is sent to the device the list came from.
	 */
	type List =
		| { kind: 'idle' }
		| { kind: 'loading'; host: string }
		| { kind: 'ready'; host: string; presets: Preset[] }
		| { kind: 'failed'; host: string; error: string };

	let open = $state(false);
	let list = $state.raw<List>({ kind: 'idle' });
	let starting = $state<number | null>(null);

	const host = $derived(live.host);
	const nowTitle = $derived(live.snapshot?.player.title ?? '');
	const disabled = $derived(!live.usable);

	// Fetch on open, and again whenever we're pointed at another WiiM. A
	// failed load retries on the next open (or the retry button), never in
	// a loop.
	$effect(() => {
		const h = host;
		if (!open || !h) return;
		untrack(() => {
			if (list.kind === 'idle' || list.kind === 'failed' || list.host !== h) {
				load(h);
			}
		});
	});

	async function load(forHost: string) {
		const mine: List = { kind: 'loading', host: forHost };
		list = mine;
		try {
			const presets = await api.presets();
			if (list === mine) list = { kind: 'ready', host: forHost, presets };
		} catch (e) {
			if (list === mine) {
				list = { kind: 'failed', host: forHost, error: errorMessage(e) };
			}
		}
	}

	async function play(device: string, p: Preset) {
		starting = p.number;
		try {
			await api.cmd(device, { cmd: 'preset', value: p.number });
		} catch (e) {
			report(e);
		} finally {
			if (starting === p.number) starting = null;
		}
	}
</script>

<Disclosure
	id="presets"
	title="presets"
	storageKey={storageKey('presets-open')}
	bind:open
>
	{#if !host}
		<p class="muted note">no device</p>
	{:else if list.kind === 'failed' && list.host === host}
		<p class="note">
			<span class="muted">presets unavailable: {list.error}</span>
			<button class="btn-secondary btn-small" onclick={() => load(host)}
				>retry</button
			>
		</p>
	{:else if list.kind !== 'ready' || list.host !== host}
		<p class="muted note">loading…</p>
	{:else if list.presets.length === 0}
		<p class="muted note">no presets on this device</p>
	{:else}
		{@const device = list.host}
		<ul role="list">
			{#each list.presets as p}
				<li>
					<button class="row" {disabled} onclick={() => play(device, p)}>
						<span class="num muted tnum">{p.number}</span>
						<span class="name">
							{#if !p.name}<span class="muted">empty</span>
							{:else if p.name === nowTitle}<mark>{p.name}</mark>
							{:else}{p.name}{/if}
						</span>
						<span class="meta muted">
							{starting === p.number ? 'starting…' : (p.source ?? '')}
						</span>
					</button>
				</li>
			{/each}
		</ul>
	{/if}
</Disclosure>

<style>
	.note {
		font-size: 0.875rem;
		margin: 0.5rem 0 0;
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 0.75rem;
	}

	.note button {
		min-height: var(--touch);
		min-width: var(--touch);
	}

	ul {
		list-style: none;
		margin: 0.25rem 0 0;
		padding: 0;
		border-top: 1px solid var(--border);
	}

	li {
		border-bottom: 1px solid var(--border);
	}

	.row {
		font-size: 0.875rem;
	}

	.num {
		flex: none;
		width: 1.5rem;
		text-align: right;
	}

	.name {
		flex: 1;
		min-width: 0;
		overflow-wrap: anywhere;
	}

	.meta {
		flex: none;
		font-size: 0.75rem;
	}
</style>
