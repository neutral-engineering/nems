<script lang="ts">
	// The Rust server answers every unknown path with index.html, so it's this
	// component, not the server, that turns a stray URL into a "not found".
	import { page } from '$app/state';
	import { APP_NAME } from '#lib/app.ts';

	const notFound = $derived(page.status === 404);
</script>

<svelte:head>
	<title>{notFound ? 'not found' : 'error'} · {APP_NAME}</title>
</svelte:head>

<div class="error-page">
	{#if notFound}
		<h1>nothing at <mark>{page.url.pathname}</mark></h1>
		<p class="muted">the remote lives on one page.</p>
	{:else}
		<h1>something went wrong</h1>
		<p class="muted">{page.error?.message ?? 'an unexpected error occurred'}</p>
	{/if}
	<p><a href="/">back to the remote</a></p>
</div>

<style>
	.error-page h1 {
		margin-top: 0;
		overflow-wrap: anywhere;
	}
</style>
