<script lang="ts">
	import type { Snippet } from 'svelte';

	/** What shares the rail, above the clock. */
	let { children }: { children?: Snippet } = $props();

	let now = $state(new Date());
	let userTz = $state('UTC');

	$effect(() => {
		userTz =
			new Intl.DateTimeFormat('en-US', { timeZoneName: 'short' })
				.formatToParts(new Date())
				.find((p) => p.type === 'timeZoneName')?.value ?? 'local';
		const id = setInterval(() => {
			now = new Date();
		}, 1000);
		return () => clearInterval(id);
	});

	const utcTime = $derived(
		now.toLocaleTimeString('en-US', {
			timeZone: 'UTC',
			hour12: false
		})
	);
	const localTime = $derived(
		now.toLocaleTimeString('en-US', { hour12: false })
	);
	// A viewer whose own zone is UTC would see the same clock twice. It is
	// also what shows before the zone is known, so no wrong label flashes.
	const inUtc = $derived(userTz === 'UTC');
</script>

<aside class="side-rail" aria-label="volume and time">
	{@render children?.()}
	<mark class="clock" aria-label="local and utc time"
		>{#if !inUtc}{localTime} {userTz} |
		{/if}{utcTime} UTC</mark
	>
</aside>

<style>
	/* Fixed, hanging off the right edge of the column (the transport hangs
	   off its left, by the same gap). Below 760px the gutter (half of what
	   the column leaves) is narrower than the clock plus that gap, and the
	   column's right edge holds tap targets, so it is hidden. The breakpoint
	   is the 640px `--column` plus a rail and its gap on each side, with
	   slack; a media query cannot read the property, so it is kept in step
	   by hand. */
	.side-rail {
		display: none;
	}

	@media (min-width: 760px) {
		.side-rail {
			position: fixed;
			top: 50%;
			/* Measured from the centre line: half the column, then the gap. */
			left: calc(50% + var(--column) / 2 + var(--rail-gap));
			transform: translateY(-50%);
			display: flex;
			flex-direction: column;
			align-items: center;
			gap: 0.5rem;
			/* Under the header (100). */
			z-index: 10;
		}
	}

	.clock {
		display: inline-block;
		writing-mode: vertical-rl;
		font-size: 0.875rem;
		font-weight: 400;
		font-variant-numeric: tabular-nums;
		letter-spacing: 0.05em;
		padding: 0.5rem 0.3rem;
		line-height: 1;
		white-space: nowrap;
	}
</style>
