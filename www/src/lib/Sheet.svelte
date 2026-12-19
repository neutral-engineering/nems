<script lang="ts">
	/**
	 * A pop-up over the page: a modal `<dialog>`, so the browser does the
	 * focus trap, Escape, the inert page behind and the return of focus to
	 * whatever opened it. Closing only hides it: what's inside stays
	 * mounted, so work in it (an upload) carries on and is there to come
	 * back to.
	 *
	 * - `full`: a page of its own on a phone; a panel under the header on a
	 *   wider screen.
	 * - `compact`: a short list to tap, rising from the bottom on a phone,
	 *   where the thumb is.
	 */
	import type { Snippet } from 'svelte';

	type Variant = 'full' | 'compact';

	let {
		id,
		title,
		open = $bindable(false),
		variant = 'full',
		ondragover,
		ondragleave,
		ondrop,
		children
	}: {
		/** Prefix for the dialog's and its heading's ids. */
		id: string;
		title: string;
		open?: boolean;
		variant?: Variant;
		ondragover?: (e: DragEvent) => void;
		ondragleave?: (e: DragEvent) => void;
		ondrop?: (e: DragEvent) => void;
		children: Snippet;
	} = $props();

	let dialog: HTMLDialogElement | undefined = $state();
	/** The press began on the backdrop, not in the panel. */
	let pressedOutside = false;

	$effect(() => {
		const d = dialog;
		if (!d) return;
		if (open && !d.open) {
			d.showModal();
			// The browser would focus the first control, which is "close";
			// a sheet can name a better one.
			d.querySelector<HTMLElement>('[data-initial-focus]')?.focus();
		} else if (!open && d.open) {
			d.close();
		}
	});

	// A click on the backdrop lands on the dialog itself: the panel inside
	// fills it edge to edge. Pressed in the panel and let go outside (a text
	// selection overshooting) is not a click outside.
	function pointerDown(e: PointerEvent) {
		pressedOutside = e.target === dialog;
	}

	function click(e: MouseEvent) {
		if (pressedOutside && e.target === dialog) open = false;
		pressedOutside = false;
	}
</script>

<dialog
	bind:this={dialog}
	id="{id}-dialog"
	class="sheet {variant}"
	aria-labelledby="{id}-title"
	onclose={() => (open = false)}
	onpointerdown={pointerDown}
	onclick={click}
	{ondragover}
	{ondragleave}
	{ondrop}
>
	<div class="panel">
		<div class="head">
			<h2 id="{id}-title">{title}</h2>
			<button
				type="button"
				class="btn-secondary btn-small close"
				onclick={() => (open = false)}>close</button
			>
		</div>
		<div class="body">
			{@render children()}
		</div>
	</div>
</dialog>

<style>
	/* The UA's modal box (centred, auto-sized, capped short of the edges)
	   is undone property by property; what's left is ours. */
	.sheet {
		box-sizing: border-box;
		width: min(var(--column), calc(100% - 3rem));
		max-width: none;
		max-height: calc(100dvh - 6rem);
		margin: 4.5rem auto auto;
		padding: 0;
		border: 1px solid var(--fg);
		background: var(--bg);
		color: var(--fg);
		overscroll-behavior: contain;
	}

	.sheet::backdrop {
		background: rgba(17, 17, 17, 0.55);
	}

	/* Open, it's a column: the head stays put, the body scrolls. */
	.sheet[open] {
		display: flex;
		flex-direction: column;
	}

	.panel {
		display: flex;
		flex-direction: column;
		min-height: 0;
		flex: 1;
	}

	.head {
		flex: none;
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 1rem;
		padding: 0.75rem 1.25rem;
		border-bottom: 1px solid var(--border);
	}

	.head h2 {
		margin: 0;
		min-width: 0;
		overflow-wrap: anywhere;
	}

	.close {
		flex: none;
		min-height: var(--touch);
		min-width: var(--touch);
	}

	.body {
		flex: 1;
		min-height: 0;
		overflow-y: auto;
		overscroll-behavior: contain;
		padding: 0.75rem 1.25rem 1.25rem;
	}

	@media (max-width: 600px) {
		.sheet.full {
			width: 100%;
			height: 100dvh;
			max-height: 100dvh;
			margin: 0;
			border: 0;
		}

		.sheet.compact {
			width: 100%;
			max-height: 85dvh;
			margin: auto 0 0;
			border-width: 1px 0 0;
		}

		.head {
			padding: 0.5rem 1rem;
		}

		.body {
			padding: 0.75rem 1rem 1.25rem;
		}
	}
</style>
