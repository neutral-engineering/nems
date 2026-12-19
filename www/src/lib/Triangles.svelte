<!--
	The mark of three triangles, pointing right: two stacked, and a yellow
	tip leading them. Whoever holds it turns it (a transform on a wrapper)
	and sets its size and tip colour through `--icon` and `--tip`, since a
	scoped rule cannot reach into another component. Drawn rather than
	typed: the Unicode triangles turn into coloured emoji on phones and fall
	out of the monospace font elsewhere.
-->
<svg viewBox="0 0 21 24" aria-hidden="true">
	<path d="M0 0 10.4 6 0 12ZM0 12 10.4 18 0 24Z" />
	<path class="tip" d="M10.4 6 20.8 12 10.4 18Z" />
</svg>

<style>
	svg {
		display: block;
		height: var(--icon, 1.125rem);
		width: auto;
		fill: currentColor;
	}

	/* On a yellow ground it would vanish: there the holder sets `--tip` to
	   the ink of the other two. */
	.tip {
		fill: var(--tip, var(--yellow));
	}
</style>
