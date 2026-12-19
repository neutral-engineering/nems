<script lang="ts">
	import { onDestroy } from 'svelte';
	import { api } from './api';
	import { live } from './live.svelte';
	import { report } from './notice.svelte';
	import { latestOnly } from './util';

	/** In the desktop side rail (a vertical bar) rather than in the page. */
	let { rail = false }: { rail?: boolean } = $props();

	const STEP = 2;
	/** After the last request lands, how long ours outranks the server's. */
	const SETTLE_MS = 800;

	const host = $derived(live.host);
	const player = $derived(live.snapshot?.player ?? null);
	const muted = $derived(player?.muted ?? false);
	const disabled = $derived(!live.usable);

	/**
	 * What the user is setting, while they are setting it. Non-null means
	 * snapshots don't get to move the slider: they'd be a step behind the
	 * finger and yank the thumb back.
	 */
	let local = $state<number | null>(null);
	const volume = $derived(local ?? player?.volume ?? 0);

	let holding = false;
	/** The device a drag started on; the drag never moves another. */
	let grabbedFor: string | null = null;
	/** The device `local` and anything queued are for. */
	let target: string | null = null;
	let settleTimer: ReturnType<typeof setTimeout> | undefined;

	/** A volume and the device it was set for, decided when it was set. */
	interface Intent {
		value: number;
		device: string;
	}

	const sender = latestOnly(
		async ({ value, device }: Intent) => {
			try {
				await api.cmd(device, { cmd: 'volume', value });
			} catch (e) {
				report(e);
			}
		},
		150,
		settle
	);

	// Another WiiM now (picked here, in the TUI, or the old one gone): a
	// volume meant for the old one must never reach the new one. Drop what
	// is queued and show the new device's own level.
	$effect(() => {
		const h = host;
		if (target === null || h === target) return;
		sender.clear();
		clearTimeout(settleTimer);
		target = null;
		local = null;
	});

	function settle() {
		clearTimeout(settleTimer);
		settleTimer = setTimeout(() => {
			if (!holding && sender.idle) local = null;
		}, SETTLE_MS);
	}

	/** Whether the value was taken: not when the device changed mid-drag. */
	function set(value: number): boolean {
		const device = host;
		if (!device || (holding && grabbedFor !== device)) return false;
		const v = Math.max(0, Math.min(100, Math.round(value)));
		clearTimeout(settleTimer);
		target = device;
		local = v;
		sender.push({ value: v, device });
		return true;
	}

	function grab() {
		holding = true;
		grabbedFor = host;
		clearTimeout(settleTimer);
		window.addEventListener('pointerup', release, { once: true });
		window.addEventListener('pointercancel', release, { once: true });
	}

	function release() {
		holding = false;
		grabbedFor = null;
		window.removeEventListener('pointerup', release);
		window.removeEventListener('pointercancel', release);
		if (sender.idle) settle();
	}

	async function toggleMute() {
		const device = host;
		if (!device) return;
		const next = !muted;
		try {
			await live.optimistic({ muted: next }, () =>
				api.cmd(device, { cmd: 'mute', value: next })
			);
		} catch (e) {
			report(e);
		}
	}

	onDestroy(() => {
		holding = false;
		window.removeEventListener('pointerup', release);
		window.removeEventListener('pointercancel', release);
		clearTimeout(settleTimer);
	});
</script>

{#snippet slider()}
	<input
		type="range"
		min="0"
		max="100"
		step="1"
		value={volume}
		style:--pct="{volume}%"
		aria-label="volume"
		{disabled}
		onpointerdown={grab}
		oninput={(e) => {
			// Refused, put the thumb back where the device is.
			if (!set(Number(e.currentTarget.value))) {
				e.currentTarget.value = String(volume);
			}
		}}
	/>
{/snippet}

{#if rail}
	<div class="rail" role="group" aria-label="volume">
		<!-- With no device, any number here would be a stale guess. -->
		<span class="tnum rail-value" aria-hidden="true"
			>{live.hasPlayer ? volume : '–'}</span
		>
		<div class="bar">{@render slider()}</div>
		<button
			class="btn-secondary rail-mute"
			class:on={muted}
			{disabled}
			aria-pressed={muted}
			onclick={toggleMute}>mute</button
		>
	</div>
{:else}
	<section class="volume" aria-labelledby="volume-head">
		<div class="section-head">
			<h2 id="volume-head">
				volume
				<!-- With no device, any number here would be a stale guess. -->
				{#if !live.hasPlayer}{:else if muted}<mark>muted</mark>{:else}<span
						class="tnum value">{volume}</span
					>{/if}
			</h2>
		</div>
		<div class="row-controls">
			<button
				class="btn-secondary step"
				{disabled}
				aria-label="volume down"
				onclick={() => set(volume - STEP)}>−</button
			>
			{@render slider()}
			<button
				class="btn-secondary step"
				{disabled}
				aria-label="volume up"
				onclick={() => set(volume + STEP)}>+</button
			>
			<button
				class="btn-secondary mute"
				class:on={muted}
				{disabled}
				aria-pressed={muted}
				onclick={toggleMute}>mute</button
			>
		</div>
	</section>
{/if}

<style>
	.volume {
		margin-top: 2rem;
	}

	.section-head {
		margin-bottom: 0.25rem;
	}

	.value {
		font-weight: 400;
		margin-left: 0.5rem;
	}

	h2 mark {
		margin-left: 0.5rem;
	}

	/* On the slider's row, after "+": one line holds all of the volume. */
	.mute {
		flex: none;
		height: var(--touch);
		padding: 0 0.75rem;
	}

	/* Pressed, it wears the accent: you can see across the room that it's on. */
	.mute.on,
	.rail-mute.on {
		background: var(--yellow);
		border-color: #111111;
		color: #111111;
		font-weight: 600;
	}

	.row-controls {
		display: flex;
		align-items: center;
		gap: 0.75rem;
	}

	.step {
		flex: none;
		width: var(--touch);
		height: var(--touch);
		padding: 0;
		font-size: 1.25rem;
		line-height: 1;
	}

	.row-controls input[type='range'] {
		flex: 1;
		min-width: 0;
	}

	/* Desktop: the page's volume section gives way to the bar in the right
	   rail, above the clock. Same breakpoint as the transport's left rail,
	   worked out from `--column` the same way. */
	.rail {
		display: none;
	}

	@media (min-width: 900px) {
		.volume {
			display: none;
		}

		.rail {
			/* Shorter in a short window, so bar + mute + clock still fit
			   between the header and the footer. */
			--len: clamp(6rem, 22vh, 10rem);
			display: flex;
			flex-direction: column;
			align-items: center;
			gap: 0.5rem;
		}
	}

	.rail-value {
		font-size: 0.875rem;
		line-height: 1;
	}

	/* The ordinary horizontal slider, turned a quarter: loud is up, and the
	   track, fill and thumb are app.css's without a second set of rules. */
	.bar {
		position: relative;
		width: var(--touch);
		height: var(--len);
	}

	.bar input[type='range'] {
		position: absolute;
		top: 50%;
		left: 50%;
		width: var(--len);
		transform: translate(-50%, -50%) rotate(-90deg);
		touch-action: none;
	}

	/* Reads down the rail, like the clock under it.
	   Exactly the clock's width (its 0.875rem line plus 0.3rem each side),
	   and about one mute's height of clear space before the clock. */
	.rail-mute {
		width: 1.475rem;
		padding: 0.75rem 0;
		margin-bottom: 3.5rem;
		font-size: 0.875rem;
		writing-mode: vertical-rl;
		letter-spacing: 0.05em;
		line-height: 1;
	}
</style>
