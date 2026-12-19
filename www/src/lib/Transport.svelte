<script lang="ts">
	import { api, type Command, type PlayerState } from './api';
	import { live } from './live.svelte';
	import { isActive } from './format';
	import { report } from './notice.svelte';
	import Triangles from './Triangles.svelte';

	const transport = $derived(live.snapshot?.player.transport ?? 'unknown');
	const active = $derived(isActive(transport));
	const disabled = $derived(!live.usable);

	/** To the device on screen as the button is pressed, and no other. */
	async function send(command: Command, optimistic?: Partial<PlayerState>) {
		const device = live.host;
		if (!device) return;
		try {
			if (optimistic) {
				await live.optimistic(optimistic, () => api.cmd(device, command));
			} else {
				await api.cmd(device, command);
			}
		} catch (e) {
			report(e);
		}
	}

	// Explicit play/pause from what's on screen rather than a blind toggle: if
	// the screen is a beat stale, the button still does what its label says.
	function playPause() {
		if (active) send({ cmd: 'pause' }, { transport: 'paused' });
		else send({ cmd: 'play' }, { transport: 'playing' });
	}
</script>

<!-- Drawn rather than typed: the Unicode media glyphs turn into coloured
     emoji on phones and fall out of the monospace font elsewhere. -->
<div class="transport" role="group" aria-label="transport">
	<button
		class="btn-secondary"
		{disabled}
		aria-label="previous"
		title="previous"
		onclick={() => send({ cmd: 'prev' })}
	>
		<span class="flip"><Triangles /></span>
	</button>
	<button
		class="primary"
		{disabled}
		aria-label={active ? 'pause' : 'play'}
		title={active ? 'pause' : 'play'}
		onclick={playPause}
	>
		<svg class="icon" viewBox="0 0 21 24" aria-hidden="true">
			{#if active}
				<path d="M2 1H8V23H2ZM13 1H19V23H13Z" />
			{:else}
				<path d="M0 0 20.8 12 0 24Z" />
			{/if}
		</svg>
	</button>
	<button
		class="btn-secondary"
		{disabled}
		aria-label="stop"
		title="stop"
		onclick={() => send({ cmd: 'stop' }, { transport: 'stopped' })}
	>
		<svg class="icon" viewBox="0 0 24 24" aria-hidden="true">
			<path d="M3 3H21V21H3Z" />
		</svg>
	</button>
	<button
		class="btn-secondary"
		{disabled}
		aria-label="next"
		title="next"
		onclick={() => send({ cmd: 'next' })}
	>
		<Triangles />
	</button>
</div>

<style>
	.transport {
		display: grid;
		grid-template-columns: repeat(4, minmax(0, 1fr));
		gap: 0.5rem;
		margin-top: 1rem;
		/* One height for every symbol, the triangles' included. */
		--icon: 1.125rem;
	}

	.transport button {
		min-height: var(--touch);
		padding: 0 0.5rem;
		display: inline-flex;
		align-items: center;
		justify-content: center;
	}

	.icon {
		display: block;
		height: var(--icon);
		width: auto;
		fill: currentColor;
	}

	/* The leading triangle of the three: right-most on next, left-most on
	   previous (the same shape, flipped). On a yellow button it would vanish,
	   so there it goes back to the ink of the other two. */
	@media (hover: hover) {
		.transport button:hover:not(:disabled) {
			--tip: currentColor;
		}
	}

	.transport button:active:not(:disabled) {
		--tip: currentColor;
	}

	.flip {
		display: flex;
		transform: scaleX(-1);
	}

	/* Wide enough that the column leaves a gutter: the controls leave the
	   flow and hang off the column's left edge, vertically centred, so they
	   stay in reach while the library scrolls and stay beside the content
	   however wide the window is. Each is a square with its symbol dead
	   centre. 900px = the 640px `--column` + 2 x (rail 4.5rem + `--rail-gap`)
	   with slack to spare; a media query cannot read the properties, so it is
	   kept in step by hand. Under the header (100) and the footer, which are
	   sticky and opaque. */
	@media (min-width: 900px) {
		.transport {
			position: fixed;
			top: 50%;
			/* Measured from the centre line: half the column, then the gap. */
			right: calc(50% + var(--column) / 2 + var(--rail-gap));
			transform: translateY(-50%);
			z-index: 10;
			display: flex;
			flex-direction: column;
			width: 4.5rem;
			margin-top: 0;
		}

		.transport button {
			width: 100%;
			aspect-ratio: 1;
			min-height: 0;
			padding: 0;
		}

		.transport {
			--icon: 2.25rem;
		}
	}

	/* On a phone the controls are the point of the page: let the text be
	   readable from arm's length. */
	@media (pointer: coarse) {
		.transport button {
			font-size: 1rem;
		}
	}
</style>
