<script lang="ts">
	import { APP_NAME } from '#lib/app.ts';
	import Library from '#lib/Library.svelte';
	import NowPlaying from '#lib/NowPlaying.svelte';
	import Playlists from '#lib/Playlists.svelte';
	import Presets from '#lib/Presets.svelte';
	import Transport from '#lib/Transport.svelte';
	import Volume from '#lib/Volume.svelte';
	import { live } from '#lib/live.svelte.ts';

	// The tab says what's playing, which is most of what a desktop tab is for.
	const title = $derived.by(() => {
		const p = live.snapshot?.player;
		if (!live.hasPlayer || !p?.title) return APP_NAME;
		return `${p.title}${p.artist ? ` — ${p.artist}` : ''} · ${APP_NAME}`;
	});
</script>

<svelte:head>
	<title>{title}</title>
</svelte:head>

<NowPlaying />
<Transport />
<Volume />
<!-- Above the library: a 2000-track folder would otherwise bury them. -->
<Presets />
<Playlists />
<Library />
<!-- Add music is the "+" under the header (in the layout): it's reachable
     from anywhere on the page, and so is dropping files. -->
