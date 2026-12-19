import adapter from '@sveltejs/adapter-static';
import { sveltekit } from '@sveltejs/kit/vite';
import { defineConfig } from 'vite';

// `nems serve`, or `pnpm run mock` when the backend isn't to hand.
const api = process.env.NEMS_API || 'http://127.0.0.1:7373';

export default defineConfig({
	server: {
		proxy: {
			'/api': {
				target: api,
				changeOrigin: true,
				// changeOrigin rewrites Host but not Origin, and the upload
				// endpoint refuses an Origin that doesn't match its Host.
				configure: (proxy) => {
					proxy.on('proxyReq', (req) => {
						if (req.getHeader('origin')) req.setHeader('origin', api);
					});
				}
			}
		}
	},
	plugins: [
		sveltekit({
			compilerOptions: {
				// Force runes mode for the project, except for libraries. Can be removed in svelte 6.
				runes: ({ filename }) =>
					filename.split(/[/\\]/).includes('node_modules') ? undefined : true
			},

			// A static SPA: the Rust server answers every non-/api path with
			// `index.html` and the client takes it from there.
			adapter: adapter({
				pages: 'build',
				assets: 'build',
				fallback: 'index.html',
				precompress: false,
				strict: true
			})
		})
	]
});
