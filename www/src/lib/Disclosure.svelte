<script lang="ts">
	/**
	 * A section that opens and closes, and remembers which across visits.
	 *
	 * A heading holding a button rather than `<details>`: a `<summary>` is a
	 * button, whose children are presentational, so an `<h2>` inside it is no
	 * heading to a screen reader and the section drops out of heading
	 * navigation.
	 *
	 * Closed unless told otherwise: `defaultOpen` is what a visit with nothing
	 * remembered (or with storage blocked) starts as. A remembered choice
	 * always wins over it.
	 */
	import type { Snippet } from 'svelte';
	import Triangles from './Triangles.svelte';

	let {
		id,
		title,
		storageKey,
		open = $bindable(false),
		defaultOpen = false,
		children
	}: {
		/** Prefix for the heading's and the body's ids. */
		id: string;
		title: string;
		/** localStorage key for open/closed. */
		storageKey: string;
		open?: boolean;
		defaultOpen?: boolean;
		children: Snippet;
	} = $props();

	function remembered(): boolean {
		try {
			const v = localStorage.getItem(storageKey);
			return v === null ? defaultOpen : v === '1';
		} catch {
			// Storage blocked: nothing is remembered.
			return defaultOpen;
		}
	}

	open = remembered();

	$effect(() => {
		try {
			localStorage.setItem(storageKey, open ? '1' : '0');
		} catch {}
	});
</script>

<section class="disclosure" aria-labelledby="{id}-head">
	<h2 class="head">
		<button
			type="button"
			id="{id}-head"
			class="toggle"
			aria-expanded={open}
			aria-controls="{id}-body"
			title={open ? 'hide' : 'show'}
			onclick={() => (open = !open)}
		>
			<span>{title}</span>
			<!-- The state is aria-expanded's to say; this is for the eye: down
			     when there is something to unfold, up when it can be put away. -->
			<span class="mark" class:open aria-hidden="true"><Triangles /></span>
		</button>
	</h2>
	<div id="{id}-body" hidden={!open}>
		{#if open}{@render children()}{/if}
	</div>
</section>

<style>
	.disclosure {
		margin-top: 2rem;
	}

	.head {
		margin: 0;
	}

	/* The heading's own look, the whole row a thumb-sized target. */
	.toggle {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 1rem;
		width: 100%;
		min-height: var(--touch);
		padding: 0;
		border: 0;
		background: transparent;
		color: var(--fg);
		font-size: inherit;
		font-weight: inherit;
		line-height: inherit;
		text-align: left;
		user-select: none;
		-webkit-user-select: none;
	}

	/* A square, so the yellow it takes when pressed is one too, turned to
	   point the triangles down (closed) or up (open). */
	.mark {
		flex: none;
		display: inline-flex;
		align-items: center;
		justify-content: center;
		width: 2rem;
		height: 2rem;
		/* The triangles, 1.125rem across once turned, sit in the middle:
		   pull the square out so the mark itself ends on the column's edge,
		   under the other right-hand controls. */
		margin-right: -0.4375rem;
		transform: rotate(90deg);
	}

	.mark.open {
		transform: rotate(-90deg);
	}

	@media (hover: hover) {
		.toggle:hover:not(:disabled) {
			background: transparent;
			color: var(--fg);
		}

		.toggle:hover .mark {
			background: var(--yellow);
			color: #111111;
			--tip: #111111;
		}
	}

	.toggle:active:not(:disabled) {
		background: transparent;
		color: var(--fg);
	}

	.toggle:active .mark {
		background: var(--yellow);
		color: #111111;
		--tip: #111111;
	}
</style>
