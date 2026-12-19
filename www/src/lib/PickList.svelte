<script module lang="ts">
	export interface PickItem {
		key: string;
		label: string;
		meta?: string;
		current: boolean;
	}
</script>

<script lang="ts">
	// One row per choice, each a full thumb-height button: used for the
	// device and media-server pickers, which on a phone are lists you tap, not
	// dropdowns you aim at.
	let {
		items,
		busy = null,
		busyLabel = 'switching…',
		onpick,
		id,
		label
	}: {
		items: PickItem[];
		/** Key being switched to; disables the list until it settles. */
		busy?: string | null;
		busyLabel?: string;
		onpick: (key: string) => void;
		id?: string;
		label: string;
	} = $props();
</script>

<ul class="picklist" {id} aria-label={label}>
	{#each items as item}
		<li>
			<button
				class="row"
				disabled={busy !== null}
				aria-current={item.current ? 'true' : undefined}
				onclick={() => onpick(item.key)}
			>
				<span class="label">
					{#if item.current}<mark>{item.label}</mark>{:else}{item.label}{/if}
				</span>
				<span class="meta muted tnum">
					{busy === item.key ? busyLabel : (item.meta ?? '')}
				</span>
			</button>
		</li>
	{/each}
</ul>

<style>
	.picklist {
		list-style: none;
		margin: 0;
		padding: 0;
		border-top: 1px solid var(--border);
	}

	li {
		border-bottom: 1px solid var(--border);
	}

	.row {
		justify-content: space-between;
		font-size: 0.875rem;
	}

	.label {
		min-width: 0;
		overflow-wrap: anywhere;
	}

	.meta {
		flex: none;
		font-size: 0.75rem;
	}
</style>
