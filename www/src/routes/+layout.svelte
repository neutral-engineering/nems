<script lang="ts">
	import '../app.css';
	import { onMount } from 'svelte';
	import { page } from '$app/state';
	import AddMusic from '#lib/AddMusic.svelte';
	import { APP_NAME } from '#lib/app.ts';
	import Clock from '#lib/Clock.svelte';
	import { api, errorMessage } from '#lib/api.ts';
	import { live, startLive } from '#lib/live.svelte.ts';
	import { flash, notice, toneClass } from '#lib/notice.svelte.ts';
	import PickList from '#lib/PickList.svelte';
	import InfoPanel from '#lib/InfoPanel.svelte';
	import Sleevenote from '#lib/Sleevenote.svelte';
	import Volume from '#lib/Volume.svelte';

	let { children } = $props();

	let version = $state<string | null>(null);
	let isDarkMode = $state(false);
	let pickerOpen = $state(false);
	let switching = $state<string | null>(null);
	/** How wide the control hanging under the header is; 0 when none. */
	let floatWidth = $state(0);

	const device = $derived(live.device);
	// A string, so effects keyed on it run when the device changes rather than
	// on every snapshot (each one is a fresh object).
	const deviceHost = $derived(device?.host ?? null);
	// Discovery order shifts from run to run; a list you tap every evening
	// shouldn't.
	const devices = $derived(
		[...live.devices].sort((a, b) => a.name.localeCompare(b.name))
	);
	// Offer the picker whenever there is another WiiM to switch to — including
	// when disconnected (e.g. saved device is on another network) and discovery
	// found 1 WiiM here.
	const canPickDevice = $derived(
		devices.length > 1 ||
			(devices.length === 1 && devices[0].host !== deviceHost)
	);
	const deviceItems = $derived(
		devices.map((d) => ({
			key: d.host,
			label: d.name,
			meta: d.host,
			current: d.host === deviceHost
		}))
	);

	const DEVICES_REFRESH_MS = 30_000;

	onMount(() => {
		isDarkMode = document.documentElement.classList.contains('dark');
		const stopLive = startLive();
		loadVersion();

		// Discovery says when it has found another WiiM (the effect below);
		// this is for a page that missed it, e.g. one that was asleep.
		const devicesTimer = setInterval(
			() => live.refreshDevices(),
			DEVICES_REFRESH_MS
		);

		// Follow the OS until the user has picked a side themselves.
		const scheme = matchMedia('(prefers-color-scheme: dark)');
		const onScheme = (e: MediaQueryListEvent) => {
			if (!savedTheme()) applyTheme(e.matches);
		};
		scheme.addEventListener('change', onScheme);

		const onClick = (e: MouseEvent) => {
			if (!(e.target as HTMLElement).closest('.device-zone')) {
				pickerOpen = false;
			}
		};
		const onKey = (e: KeyboardEvent) => {
			if (e.key === 'Escape') pickerOpen = false;
		};
		window.addEventListener('click', onClick);
		window.addEventListener('keydown', onKey);

		return () => {
			stopLive();
			clearInterval(devicesTimer);
			scheme.removeEventListener('change', onScheme);
			window.removeEventListener('click', onClick);
			window.removeEventListener('keydown', onKey);
		};
	});

	// Another device selected, or discovery has seen one come or go.
	$effect(() => {
		void deviceHost;
		void live.discovery;
		live.refreshDevices();
	});

	// The build serving this page. Stays null if the call fails: a footnote in
	// the footer is not worth an error anywhere.
	async function loadVersion() {
		try {
			version = (await api.version()).version;
		} catch {
			version = null;
		}
	}

	function savedTheme(): string | null {
		try {
			return localStorage.getItem('theme');
		} catch {
			return null;
		}
	}

	function applyTheme(dark: boolean) {
		isDarkMode = dark;
		document.documentElement.classList.toggle('dark', dark);
		document
			.querySelector('meta[name="theme-color"]')
			?.setAttribute('content', dark ? '#111111' : '#f5f2eb');
	}

	function toggleTheme() {
		applyTheme(!isDarkMode);
		try {
			localStorage.setItem('theme', isDarkMode ? 'dark' : 'light');
		} catch {}
	}

	function togglePicker() {
		pickerOpen = !pickerOpen;
		if (pickerOpen) live.refreshDevices();
	}

	async function choose(host: string) {
		if (host === deviceHost) {
			pickerOpen = false;
			return;
		}
		switching = host;
		try {
			await api.selectDevice(host);
			pickerOpen = false;
		} catch (e) {
			flash(errorMessage(e));
		} finally {
			switching = null;
		}
	}
</script>

<!-- The icon is declared once in app.html as the static, unhashed
     /favicon.svg, and the title belongs to the page (it names the track).
     The header shows that same file as the brand; the footer shows it
     small beside the name spelled out. -->

<!-- `--header-float-w`: the corner the "+" hangs over at the top of the
     page, kept clear by the first line of the content beneath it. -->
<div
	class="layout-container"
	style:--header-float-w="{floatWidth ? floatWidth + 8 : 0}px"
>
	<header class="header">
		<div class="header-inner">
			<div class="brand">
				<a href="/" class="brand-link" title="{APP_NAME} — n.e. music system">
					<img
						class="brand-icon"
						src="/favicon.svg"
						alt={APP_NAME}
						width="32"
						height="32"
					/>
				</a>
			</div>
			<nav class="nav-links" aria-label="device and display">
				{#if canPickDevice}
					<button
						class="header-control device-zone device-button"
						class:active={pickerOpen}
						onclick={togglePicker}
						aria-expanded={pickerOpen}
						aria-controls="device-picker"
						title="switch device"
					>
						<span class="device-name">{device?.name ?? 'pick a wiim'}</span>
					</button>
				{:else if device}
					<span class="device-label" title={device.host}>{device.name}</span>
				{:else}
					<span class="device-label muted">searching…</span>
				{/if}

				{#if !page.error}
					<Sleevenote onopen={() => (pickerOpen = false)} />
				{/if}

				<!-- The sun is what you press to get light; U+FE0E keeps phones from
				     swapping in a coloured emoji. -->
				<button
					class="header-control header-control-square theme-toggle"
					onclick={toggleTheme}
					aria-label="switch to {isDarkMode ? 'light' : 'dark'} theme"
					aria-pressed={isDarkMode}
				>
					{isDarkMode ? '☀\uFE0E' : '☾\uFE0E'}
				</button>

				<InfoPanel
					suppressed={pickerOpen}
					onopen={() => (pickerOpen = false)}
				/>
			</nav>
		</div>

		{#if pickerOpen}
			<div class="picker device-zone">
				<PickList
					id="device-picker"
					label="devices"
					items={deviceItems}
					busy={switching}
					onpick={choose}
				/>
			</div>
		{/if}

		<!-- Under the theme toggle, on the column's right edge, and sticky
		     with the header: below the device list when that is open. The
		     error page is a dead end, with nothing to add music to. -->
		{#if !page.error}
			<div class="header-float">
				<div class="header-float-inner">
					<div class="header-float-slot" bind:offsetWidth={floatWidth}>
						<AddMusic />
					</div>
				</div>
			</div>
		{/if}
	</header>

	<!-- The right rail: on a wide screen the volume bar and mute sit above
	     the clock. Not on the error page, which has nothing to turn down. -->
	<Clock>
		{#if !page.error}
			<Volume rail />
		{/if}
	</Clock>

	<main class="main-content">
		<div class="content-inner">
			{@render children()}
		</div>
	</main>

	<footer class="footer">
		<!-- Always in the DOM, so a screen reader announces each message. -->
		<div class="notice" aria-live="polite">
			{#if notice.message}
				<p class={toneClass(notice.tone)}>{notice.message}</p>
			{/if}
		</div>
		<div class="footer-inner">
			<div class="footer-left">
				<!-- Decorative here: the word beside it is the name. -->
				<img
					class="footer-icon"
					src="/favicon.svg"
					alt=""
					width="16"
					height="16"
				/>
				<span class="muted">{APP_NAME}</span>
			</div>
			<div class="footer-right">
				{#if version}
					<span class="muted tnum" title="build">{version}</span>
				{/if}
				<span class="muted"><a href="https://neutral.engineering">n.e.</a></span
				>
			</div>
		</div>
	</footer>
</div>

<style>
	.layout-container {
		min-height: 100dvh;
		display: flex;
		flex-direction: column;
	}

	.header {
		position: sticky;
		top: 0;
		z-index: 100;
		background: var(--bg);
		border-bottom: 1px solid var(--border);
		padding: 1rem 1.5rem;
	}

	.header-inner {
		max-width: var(--column);
		margin: 0 auto;
		display: flex;
		justify-content: space-between;
		align-items: center;
		gap: 1rem;
	}

	.brand {
		flex: none;
	}

	.brand-link {
		display: block;
		text-decoration: none;
	}

	/* The height of the header's controls, and one screen pixel per unit of
	   the icon's 32-unit grid at the default font size. */
	.brand-icon {
		display: block;
		width: 2rem;
		height: 2rem;
	}

	.brand-link:hover {
		background: transparent;
	}

	.nav-links {
		display: flex;
		align-items: center;
		justify-content: flex-end;
		gap: 0.85rem;
		font-size: 1rem;
		min-width: 0;
	}

	/* The sun/moon, in the same square as the controls beside it. */
	.theme-toggle {
		/* Room for the border around the glyph. */
		font-size: 1.25rem;
		line-height: 1;
	}

	/* The one control that gives way, so a long name is cut short with an
	   ellipsis instead of pushing the rest off the header. Its type and
	   padding are spelled out here, under `.nav-links`, rather than left to
	   the global button rule or the nav's own size. */
	.nav-links .device-button {
		flex: 0 1 auto;
		min-width: 0;
		padding: 0 0.6rem;
		font-size: 1rem;
		font-weight: 600;
		line-height: 1;
	}

	.device-name,
	.device-label {
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}

	.device-label {
		font-size: 0.875rem;
		font-weight: 600;
	}

	.picker {
		max-width: var(--column);
		margin: 0.75rem auto 0;
		/* Five WiiMs fit; a house with more scrolls inside the header rather
		   than pushing the page off-screen beneath a sticky element. */
		max-height: calc(100dvh - 8rem);
		overflow-y: auto;
	}

	/* Full width under the header, padded like it, so its column lines up
	   with the header's and the content's. Only the slot takes clicks. */
	.header-float {
		position: absolute;
		top: 100%;
		left: 0;
		right: 0;
		padding: 0 1.5rem;
		pointer-events: none;
	}

	.header-float-inner {
		max-width: var(--column);
		margin: 0 auto;
		display: flex;
		justify-content: flex-end;
	}

	.header-float-slot {
		flex: none;
		display: flex;
		margin-top: 0.5rem;
		pointer-events: auto;
	}

	.main-content {
		flex: 1;
		padding: 2rem 1.5rem;
	}

	.content-inner {
		max-width: var(--column);
		margin: 0 auto;
	}

	.footer {
		position: sticky;
		bottom: 0;
		background: var(--bg);
		border-top: 1px solid var(--border);
		padding: 1rem 1.5rem;
		font-size: 0.875rem;
	}

	.notice {
		max-width: var(--column);
		margin: 0 auto;
	}

	.notice p {
		margin: 0 0 0.5rem;
		overflow-wrap: anywhere;
	}

	.footer-inner {
		max-width: var(--column);
		margin: 0 auto;
		display: flex;
		justify-content: space-between;
		align-items: center;
		color: var(--muted);
	}

	.footer-left {
		display: flex;
		gap: 0.5rem;
		align-items: center;
	}

	/* Half the header's: still a whole screen pixel per two icon units. */
	.footer-icon {
		display: block;
		width: 1rem;
		height: 1rem;
	}

	.footer-right {
		display: flex;
		gap: 1rem;
		align-items: center;
	}

	@media (max-width: 600px) {
		.header,
		.footer {
			padding: 0.75rem 1rem;
		}

		.header-float {
			padding: 0 1rem;
		}

		.header-float-slot {
			margin-top: 0.375rem;
		}

		.nav-links {
			gap: 0.5rem;
			font-size: 0.8rem;
		}

		.nav-links .device-button {
			font-size: 0.8rem;
			padding: 0 0.45rem;
		}

		.device-label {
			font-size: 0.8rem;
		}

		.theme-toggle {
			font-size: 1.1rem;
		}

		.main-content {
			padding: 1.25rem 1rem 2rem;
		}
	}
</style>
