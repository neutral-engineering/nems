<script lang="ts">
	import { untrack } from 'svelte';
	import { api } from './api';
	import { live } from './live.svelte';
	import { report } from './notice.svelte';
	import { formatDuration, transportLabel } from './format';
	import { latestOnly } from './util';

	/** Screen readers hear the position move in steps this big, not 4×/s. */
	const ARIA_STEP_MS = 15_000;

	const host = $derived(live.host);
	const player = $derived(live.snapshot?.player ?? null);
	const duration = $derived(player?.duration_ms ?? 0);
	const transport = $derived(player?.transport ?? 'unknown');
	// Lost, the position is last-known: hold it still rather than guess.
	const playing = $derived(transport === 'playing' && live.usable);
	const seekable = $derived(live.usable && duration > 0);
	const isLive = $derived(duration === 0 && !!player?.title);
	// An input (optical, line-in) has no position worth a clock, and a live
	// stream has no length worth a bar.
	const hasClock = $derived(live.hasPlayer && (duration > 0 || isLive));

	/** Ticks only while playing; the bar interpolates from it. */
	let now = $state(performance.now());
	$effect(() => {
		if (!playing) return;
		now = performance.now();
		const timer = setInterval(() => (now = performance.now()), 250);
		return () => clearInterval(timer);
	});

	/** Fraction under the finger while dragging. */
	let drag = $state<number | null>(null);

	// The bar can vanish mid-drag (track change to a live stream, device
	// lost). Its pointer capture goes with it, so no pointerup will arrive.
	$effect(() => {
		if (!seekable) drag = null;
	});

	/**
	 * Where we just seeked to. Snapshots polled before the device caught up
	 * still carry the old position; showing them would bounce the bar back and
	 * forth, so hold ours until the server agrees or the hold runs out.
	 */
	let hold = $state.raw<{ ms: number; since: number } | null>(null);
	const HOLD_MS = 3000;
	const AGREE_MS = 2500;

	$effect(() => {
		const at = live.at;
		const h = hold;
		// Only a snapshot newer than the seek can confirm it; the one on screen
		// when the hold was set says where we were, not where we're going.
		if (!h || at <= h.since) return;
		const server = live.position(at);
		const expect = h.ms + (playing ? at - h.since : 0);
		if (Math.abs(server - expect) < AGREE_MS || at - h.since > HOLD_MS) {
			hold = null;
		}
	});

	const position = $derived.by(() => {
		if (drag !== null) return drag * duration;
		const t = Math.max(now, live.at);
		if (hold) {
			const ms = hold.ms + (playing ? Math.max(0, t - hold.since) : 0);
			return duration > 0 ? Math.min(ms, duration) : ms;
		}
		return live.position(t);
	});

	const pct = $derived(
		duration > 0 ? Math.min(100, (position / duration) * 100) : 0
	);

	// Exact while the user is moving it; coarse while it just plays.
	const ariaMs = $derived(
		drag !== null || hold
			? position
			: Math.floor(position / ARIA_STEP_MS) * ARIA_STEP_MS
	);

	/** A seek and the device it was made on, decided when it was made. */
	interface Intent {
		seconds: number;
		device: string;
	}

	const seeker = latestOnly(async ({ seconds, device }: Intent) => {
		try {
			await api.cmd(device, { cmd: 'seek', value: seconds });
		} catch (e) {
			report(e);
			hold = null;
		}
	}, 250);

	// Another WiiM now: a seek into the old one's track means nothing on the
	// new one. Drop what is queued, and any drag or hold with it.
	let seenHost: string | null | undefined;
	$effect(() => {
		const h = host;
		if (seenHost !== undefined && h !== seenHost) {
			untrack(() => {
				seeker.clear();
				hold = null;
				drag = null;
			});
		}
		seenHost = h;
	});

	function seekTo(ms: number) {
		const device = host;
		if (!device) return;
		const target = Math.max(0, Math.min(duration, ms));
		const h = { ms: target, since: performance.now() };
		hold = h;
		seeker.push({ seconds: Math.round(target / 1000), device });
		// Paused, the server may say nothing at all; don't hold forever.
		setTimeout(() => {
			if (hold === h) hold = null;
		}, HOLD_MS);
	}

	function fraction(e: PointerEvent): number {
		const r = (e.currentTarget as HTMLElement).getBoundingClientRect();
		if (r.width === 0) return 0;
		return Math.max(0, Math.min(1, (e.clientX - r.left) / r.width));
	}

	function onDown(e: PointerEvent) {
		if (!seekable || e.button !== 0) return;
		(e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
		drag = fraction(e);
	}

	function onMove(e: PointerEvent) {
		if (drag !== null) drag = fraction(e);
	}

	function onUp(e: PointerEvent) {
		if (drag === null) return;
		const f = fraction(e);
		drag = null;
		seekTo(f * duration);
	}

	// A vertical swipe that started on the bar becomes a page scroll; the
	// browser cancels the pointer and that must not count as a seek.
	function onCancel() {
		drag = null;
	}

	function onKey(e: KeyboardEvent) {
		if (!seekable) return;
		const steps: Record<string, number> = {
			ArrowLeft: -5000,
			ArrowDown: -5000,
			ArrowRight: 5000,
			ArrowUp: 5000,
			PageDown: -30_000,
			PageUp: 30_000
		};
		if (e.key in steps) seekTo(position + steps[e.key]);
		else if (e.key === 'Home') seekTo(0);
		else return;
		e.preventDefault();
	}
</script>

{#if hasClock}
	<div class="progress">
		{#if duration > 0}
			<div
				class="seek"
				class:seekable
				class:dragging={drag !== null}
				role="slider"
				tabindex={seekable ? 0 : -1}
				aria-label="seek"
				aria-disabled={!seekable}
				aria-valuemin={0}
				aria-valuemax={Math.round(duration / 1000)}
				aria-valuenow={Math.round(ariaMs / 1000)}
				aria-valuetext="{formatDuration(ariaMs)} of {formatDuration(duration)}"
				onpointerdown={onDown}
				onpointermove={onMove}
				onpointerup={onUp}
				onpointercancel={onCancel}
				onlostpointercapture={onCancel}
				onkeydown={onKey}
			>
				<div class="track">
					<div class="fill" style:width="{pct}%"></div>
				</div>
			</div>
		{/if}
		<div class="times" class:bare={duration === 0}>
			<span class="tnum">
				{#if drag !== null}<mark>{formatDuration(position)}</mark
					>{:else}{formatDuration(position)}{/if}
				<span class="muted">/</span>
				{#if isLive}live{:else}{formatDuration(duration)}{/if}
			</span>
			<span class="muted">{transportLabel(transport)}</span>
		</div>
	</div>
{/if}

<style>
	.progress {
		margin-top: 0.75rem;
	}

	/* The visible track is thin; the target around it is a full thumb tall. */
	.seek {
		display: flex;
		align-items: center;
		height: var(--touch);
		/* Vertical swipes still scroll the page; only horizontal drags seek. */
		touch-action: pan-y;
		user-select: none;
		-webkit-user-select: none;
	}

	.seek.seekable {
		cursor: pointer;
	}

	.track {
		flex: 1;
		height: 0.5rem;
		border: 1px solid var(--fg);
	}

	.seek:not(.seekable) .track {
		border-color: var(--border);
	}

	.fill {
		height: 100%;
		background: var(--yellow);
	}

	.times.bare {
		margin-top: 0;
	}

	.times {
		display: flex;
		justify-content: space-between;
		gap: 1rem;
		margin-top: -0.5rem;
		font-size: 0.875rem;
	}
</style>
