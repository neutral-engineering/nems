<script lang="ts">
	import { APP_NAME } from './app';
	import { artSrc, assertNever, type PlayerState } from './api';
	import { isIdle, qualityParts, sourceLabel } from './format';
	import { live } from './live.svelte';
	import Progress from './Progress.svelte';

	/** Everything this block can show, as one value to branch on. */
	type View =
		| { kind: 'connecting' }
		/** nems itself is unreachable. */
		| { kind: 'unreachable' }
		| { kind: 'searching' }
		| {
				kind: 'player';
				player: PlayerState;
				lost: { device: string; error: string } | null;
		  };

	const view = $derived.by((): View => {
		if (live.link === 'down') return { kind: 'unreachable' };
		const snap = live.snapshot;
		if (!snap) return { kind: 'connecting' };
		const c = snap.connection;
		switch (c.state) {
			case 'searching':
				return { kind: 'searching' };
			case 'connected':
				return { kind: 'player', player: snap.player, lost: null };
			case 'lost':
				return {
					kind: 'player',
					player: snap.player,
					lost: { device: c.device.name, error: c.error }
				};
			default:
				return assertNever(c);
		}
	});

	const player = $derived(view.kind === 'player' ? view.player : null);
	const queue = $derived(
		view.kind === 'player' ? (live.snapshot?.queue ?? null) : null
	);

	const artUrl = $derived(player?.art_url ?? null);
	/** The URL that last failed to load; a new track's art gets a fresh try. */
	let brokenArt = $state<string | null>(null);
	const showArt = $derived(artUrl !== null && artUrl !== brokenArt);

	/**
	 * Inputs (optical, HDMI, line in) and some apps send no track at all. Then
	 * the source is the news — "optical", not a blank where a title should be.
	 */
	const headline = $derived.by(() => {
		if (!player) return null;
		if (player.title) return { text: player.title, isSource: false };
		if (player.source !== 'idle' && !isIdle(player.transport)) {
			return { text: sourceLabel(player.source), isSource: true };
		}
		return null;
	});

	const byline = $derived(
		[player?.artist, player?.album].filter((s) => !!s).join(' — ')
	);
	const sourceBadge = $derived(
		player && player.source !== 'idle' && !headline?.isSource
			? sourceLabel(player.source)
			: null
	);
	const quality = $derived(qualityParts(player?.quality ?? null));
	const queueLine = $derived(
		queue
			? `${queue.index + 1} / ${queue.len}${queue.title ? ` · ${queue.title}` : ''}`
			: null
	);

	const statusText: Record<Exclude<View['kind'], 'player'>, string> = {
		connecting: 'connecting…',
		unreachable: `lost contact with ${APP_NAME}`,
		searching: 'searching for a wiim…'
	};
</script>

{#if view.kind === 'player'}
	<section class="now" class:dimmed={view.lost} aria-label="now playing">
		<div class="art" class:empty={!showArt}>
			{#if showArt && artUrl}
				<img
					src={artSrc(artUrl)}
					alt=""
					width="160"
					height="160"
					onerror={() => (brokenArt = artUrl)}
				/>
			{:else}
				<span class="muted">no art</span>
			{/if}
		</div>

		<div class="meta">
			<h1 class="title">
				{#if headline}{headline.text}{:else}<span class="muted"
						>nothing playing</span
					>{/if}
			</h1>
			{#if byline}
				<p class="byline muted">{byline}</p>
			{:else if headline?.isSource}
				<p class="byline muted">no track info from this source</p>
			{/if}
			{#if sourceBadge || quality.length}
				<p class="badges">
					{#if sourceBadge}<span class="badge">{sourceBadge}</span>{/if}
					{#each quality as q}<span class="badge">{q}</span>{/each}
				</p>
			{/if}
			{#if queueLine}
				<p class="queue muted tnum">{queueLine}</p>
			{/if}
		</div>
	</section>

	<!-- Outside the dimmed block: this line is the news. -->
	{#if view.lost}
		<p class="lost">
			lost contact with {view.lost.device}
			<span class="muted">— {view.lost.error}</span>
		</p>
	{/if}

	<div class:dimmed={view.lost}>
		<Progress />
	</div>
{:else}
	<section class="now" aria-label="now playing">
		<!-- Decoration: the heading beside it already says the state. -->
		<div class="art empty waiting" aria-hidden="true">
			<span class="dot"></span><span class="dot"></span><span class="dot"
			></span>
		</div>
		<div class="meta">
			<h1 class="title">{statusText[view.kind]}</h1>
			{#if view.kind === 'unreachable'}
				<p class="byline muted">retrying…</p>
			{/if}
		</div>
	</section>
{/if}

<style>
	.now {
		display: grid;
		grid-template-columns: 7.5rem minmax(0, 1fr);
		gap: 1rem;
		align-items: start;
	}

	/* Last-known, not live: still readable, plainly not current. */
	.dimmed {
		opacity: 0.45;
	}

	.art {
		aspect-ratio: 1;
		border: 1px solid var(--border);
		overflow: hidden;
	}

	.art img {
		display: block;
		width: 100%;
		height: 100%;
		object-fit: cover;
	}

	.art.empty {
		display: flex;
		align-items: center;
		justify-content: center;
		font-size: 0.75rem;
	}

	/* Percentages, not rem, so the three dots read at both cover sizes: a
	   flex item's width and the column gap both resolve against the square. */
	.waiting {
		gap: 11%;
	}

	/* The same mark as .marker-dot in app.css, only larger. */
	.dot {
		box-sizing: border-box;
		flex: none;
		width: 11%;
		aspect-ratio: 1;
		border-radius: 50%;
		background: var(--fg);
		border: 1.5px solid var(--yellow);
		opacity: 0.2;
		animation: type-dot 1.4s ease-in-out infinite;
	}

	.dot:nth-child(2) {
		animation-delay: 0.2s;
	}

	.dot:nth-child(3) {
		animation-delay: 0.4s;
	}

	/* Each dot is lit for the first third of the loop and rests for the rest,
	   so the three read as an ellipsis being typed, not as a pulse. */
	@keyframes type-dot {
		0%,
		60%,
		100% {
			opacity: 0.2;
			transform: scale(1);
		}
		25% {
			opacity: 1;
			transform: scale(1.06);
		}
	}

	/* Still dots, dim but readable, for people who ask for no motion. */
	@media (prefers-reduced-motion: reduce) {
		.dot {
			animation: none;
			opacity: 0.6;
		}
	}

	.meta {
		min-width: 0;
		overflow-wrap: anywhere;
	}

	/* The add-music "+" hangs under the header over this corner when the
	   page is at the top. A float 1px tall shortens the title's first line
	   only, by the width the layout says the button needs. */
	.meta::before {
		content: '';
		float: right;
		width: var(--header-float-w, 0px);
		height: 1px;
	}

	.title {
		font-size: 1.125rem;
		font-weight: 700;
		line-height: 1.3;
		margin: 0 0 0.35rem;
	}

	.byline {
		font-size: 0.875rem;
		line-height: 1.45;
		margin: 0 0 0.5rem;
	}

	.badges {
		display: flex;
		flex-wrap: wrap;
		gap: 0.35rem;
		margin: 0 0 0.35rem;
	}

	.queue {
		font-size: 0.75rem;
		margin: 0;
	}

	.lost {
		font-size: 0.875rem;
		margin: 0.75rem 0 0;
		overflow-wrap: anywhere;
	}

	@media (min-width: 601px) {
		.now {
			grid-template-columns: 10rem minmax(0, 1fr);
			gap: 1.5rem;
		}

		.title {
			font-size: 1.25rem;
		}
	}
</style>
