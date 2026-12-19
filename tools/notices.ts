// Generates THIRD-PARTY-NOTICES.md, the license notices for everything that is
// compiled or bundled into a nems release:
//
//   node tools/notices.ts            write THIRD-PARTY-NOTICES.md at the repo root
//   node tools/notices.ts --check    write nothing; exit 1, with one line on
//                                    stderr, when the file on disk is not what
//                                    this would write
//   --file <path>                    use <path> instead of the repo-root file,
//                                    in either mode (how --check is tested)
//
// Exit codes: 0 fine; 1 the file is out of date or missing; 2 it could not be
// generated (a tool or a source tree is missing, a license cannot be found).
//
// Node's built-in type stripping runs this file as it is: node builtins only,
// no npm dependencies, and only syntax that strips (no enums, no namespaces).
//
// The output is a function of Cargo.lock, the crates' sources and
// www/pnpm-lock.yaml alone: sorted, no absolute paths, no dates, so two
// machines write the same bytes and --check means something. Every license
// text is read from the packages' own files; the one text written here is the
// MIT template for a crate that ships no license file.
//
// Needs, beyond node: cargo with the registry sources already fetched (the
// metadata and tree calls are --locked --offline: if cargo complains about a
// download, run cargo fetch --locked first), and for the web half the
// installed www/node_modules (cd www && pnpm install --frozen-lockfile).

import { spawnSync } from 'node:child_process';
import {
	closeSync,
	existsSync,
	openSync,
	readdirSync,
	readFileSync,
	readSync,
	realpathSync,
	statSync,
	writeFileSync
} from 'node:fs';
import { basename, dirname, join, relative, resolve } from 'node:path';

const ROOT = resolve(import.meta.dirname, '..');
const OUT_NAME = 'THIRD-PARTY-NOTICES.md';

// The release image is linux on x86_64 and aarch64 (debian, glibc), and people
// build on macOS too. A crate is listed when any of these four needs it, so a
// crate that only linux or only macOS pulls in is listed for both (a small
// superset), and the hundreds that only windows needs are not.
const TARGETS = [
	'x86_64-unknown-linux-gnu',
	'aarch64-unknown-linux-gnu',
	'x86_64-apple-darwin',
	'aarch64-apple-darwin'
];

// The npm packages whose code is in the built site. Checked against client
// runtime imports by checkNpmRuntimeCoverage below; whoever upgrades svelte
// or kit across a major version should still inspect the minified chunks in
// www/build for any new runtime dependency:
//   svelte, @sveltejs/kit  the client runtime and the router.
//   clsx                   svelte's class-attribute helper, a dependency of svelte.
//   devalue                sveltekit's client payload/transport serializer (kit 3+
//                          imports it from runtime/client/client.js).
//   esm-env                the BROWSER/DEV constants both import.
// Not in the client bundle although svelte or kit depend on them: cookie,
// mrmime, sirv (server only), and the compiler/bundler helpers (build time).
// Everything else in www/package.json builds or tests the site.
// The font is @fontsource/ibm-plex-mono: three woff2 files (see www/src/app.css).
// "via" names the package this is a dependency of, because pnpm links only a
// project's direct dependencies at the top of node_modules.
type NpmWanted = { name: string; via: string | null };
const NPM_PACKAGES: NpmWanted[] = [
	{ name: '@fontsource/ibm-plex-mono', via: null },
	{ name: '@sveltejs/kit', via: null },
	{ name: 'clsx', via: 'svelte' },
	{ name: 'devalue', via: '@sveltejs/kit' },
	{ name: 'esm-env', via: '@sveltejs/kit' },
	{ name: 'svelte', via: null }
];

// Files that carry a license or a notice, by name. What they are called varies:
// LICENSE, LICENSE-MIT, LICENSE.md, COPYING, UNLICENSE, NOTICE, COPYRIGHT,
// license, LICENSE-Apache-2.0_WITH_LLVM-exception, ...
const LICENSE_NAME =
	/^(licen[cs]e|copying|notice|unlicense|copyright|patents)/i;
const CODE_EXT =
	/\.(rs|c|h|s|cc|cpp|go|js|mjs|cjs|ts|py|rb|json|toml|ya?ml|in|lock)$/i;
const SKIP_DIRS = new Set(['.git', 'node_modules', 'target']);

class Fatal extends Error {}
function fail(message: string): never {
	throw new Fatal(message);
}

const cmp = (a: string, b: string): number => (a < b ? -1 : a > b ? 1 : 0);

// 1.10.1 after 1.9.0, without the locale-dependent localeCompare.
function cmpVersion(a: string, b: string): number {
	const pa = a.split(/[.+-]/);
	const pb = b.split(/[.+-]/);
	for (let i = 0; i < Math.max(pa.length, pb.length); i++) {
		const x = pa[i] ?? '';
		const y = pb[i] ?? '';
		const c =
			/^\d+$/.test(x) && /^\d+$/.test(y) ? Number(x) - Number(y) : cmp(x, y);
		if (c !== 0) return c < 0 ? -1 : 1;
	}
	return 0;
}

// ---- reading texts -------------------------------------------------------

const decoder = new TextDecoder('utf-8', { fatal: true });

function readText(path: string): string {
	try {
		return decoder.decode(readFileSync(path));
	} catch {
		return fail(`cannot read ${relative(ROOT, path)} as utf-8 text`);
	}
}

// What is tidied before texts are compared: line endings, trailing whitespace
// and blank lines around the text. (Groups further ignore indentation and
// wrapping; see groupTexts. A different copyright line is a different text.)
function normalise(raw: string): string {
	const lines = raw
		.replace(/^\uFEFF/, '')
		.replace(/\r\n?/g, '\n')
		.split('\n')
		.map((line) => line.replace(/[ \t\f\v]+$/, ''));
	while (lines.length > 0 && lines[0] === '') lines.shift();
	while (lines.length > 0 && lines[lines.length - 1] === '') lines.pop();
	return lines.join('\n');
}

type LicenseFile = { path: string; text: string };

// The license files of a source tree, as paths relative to it. A crate is
// searched whole (ring keeps some under third_party/ and src/, regex-syntax
// and tracing-core in src/); an npm package only at its top, where its own
// node_modules would otherwise be walked.
function findLicenseFiles(dir: string, recursive: boolean): string[] {
	const found: string[] = [];
	const walk = (sub: string): void => {
		for (const entry of readdirSync(join(dir, sub), { withFileTypes: true })) {
			const rel = sub === '' ? entry.name : sub + '/' + entry.name;
			let stat;
			try {
				stat = statSync(join(dir, rel));
			} catch {
				continue; // a dangling symlink
			}
			if (stat.isDirectory()) {
				if (recursive && !SKIP_DIRS.has(entry.name)) walk(rel);
			} else if (
				stat.isFile() &&
				LICENSE_NAME.test(entry.name) &&
				!CODE_EXT.test(entry.name)
			) {
				found.push(rel);
			}
		}
	};
	walk('');
	return found.sort(cmp);
}

function readLicenseFiles(dir: string, rels: string[]): LicenseFile[] {
	return rels.map((path) => ({
		path,
		text: normalise(readText(join(dir, path)))
	}));
}

// ---- processes -----------------------------------------------------------

function run(cmd: string, args: string[]): string {
	const out = spawnSync(cmd, args, {
		cwd: ROOT,
		encoding: 'utf8',
		maxBuffer: 1 << 30,
		env: { ...process.env, CARGO_TERM_COLOR: 'never' }
	});
	if (out.error) return fail(`cannot run ${cmd}: ${out.error.message}`);
	if (out.status !== 0) {
		const why = out.stderr
			.trim()
			.split('\n')
			.filter(Boolean)
			.slice(0, 3)
			.join(' | ');
		return fail(`${cmd} ${args.slice(0, 2).join(' ')} failed: ${why}`);
	}
	return out.stdout;
}

// ---- rust ------------------------------------------------------------------

type CargoPackage = {
	id: string;
	name: string;
	version: string;
	license: string | null;
	license_file: string | null;
	authors: string[];
	repository: string | null;
	manifest_path: string;
};
type CargoMetadata = { packages: CargoPackage[]; workspace_members: string[] };

type Source = {
	// Where it is listed: a rust crate, C code a crate compiles in, or an npm
	// package of the site.
	section: 'crate' | 'c' | 'npm';
	name: string;
	version: string;
	license: string;
	files: LicenseFile[];
	// The crate ships no license file, so its texts are the standard ones, with
	// this as the copyright holder of the MIT text.
	shipsNone: boolean;
	holder: string;
};

// What cargo says is linked. cargo metadata alone can't say: its resolve graph
// lists the optional dependencies of every dependency whether or not a feature
// turns them on (ratatui-termwiz, termwiz and about sixty crates in all are in
// it, and not in the binary). cargo tree runs the feature resolver, and
// "-e normal,no-proc-macro" is what the binary links: no dev- or
// build-dependencies, and no proc-macro crate with the subtree only it needs
// (those run inside the compiler). cargo metadata then supplies the licenses
// and where the sources are. It runs with --filter-platform because without
// it cargo wants the sources of every platform's crates, the windows ones
// too, and --offline fails on a registry that holds only what this host
// builds.
function rustSources(): Source[] {
	const locked = ['--locked', '--offline'];
	const metadata = JSON.parse(
		run('cargo', [
			'metadata',
			'--format-version',
			'1',
			...locked,
			...TARGETS.flatMap((t) => ['--filter-platform', t])
		])
	) as CargoMetadata;

	const byKey = new Map<string, CargoPackage>();
	for (const pkg of metadata.packages) {
		const key = pkg.name + ' ' + pkg.version;
		if (byKey.has(key))
			fail(
				'two crates are called ' +
					key +
					' (the notices are keyed by name and version)'
			);
		byKey.set(key, pkg);
	}
	const members = metadata.packages
		.filter((p) => metadata.workspace_members.includes(p.id))
		.map((p) => p.name + ' ' + p.version);

	const shipped = new Set<string>();
	for (const target of TARGETS) {
		const tree = run('cargo', [
			'tree',
			...locked,
			'-e',
			'normal,no-proc-macro',
			'--target',
			target,
			'--prefix',
			'none',
			'-f',
			'{p}'
		]);
		for (const line of tree.split('\n')) {
			const m = /^(\S+) v(\S+)/.exec(line);
			if (m) shipped.add(m[1] + ' ' + m[2]);
		}
	}
	for (const member of members) shipped.delete(member);
	if (shipped.size === 0) fail('cargo tree listed no dependencies');

	const sources: Source[] = [];
	for (const key of [...shipped].sort(cmpKey)) {
		const pkg = byKey.get(key);
		if (!pkg)
			return fail(
				'cargo tree lists ' + key + ', which cargo metadata does not'
			);
		const dir = dirname(pkg.manifest_path);
		const rels = findLicenseFiles(dir, true);
		if (
			pkg.license_file &&
			!rels.includes(pkg.license_file) &&
			existsSync(join(dir, pkg.license_file))
		) {
			rels.push(pkg.license_file);
			rels.sort(cmp);
		}
		const license =
			pkg.license ??
			(pkg.license_file
				? 'see ' + pkg.license_file
				: fail(key + ' declares no license'));
		const holder =
			pkg.authors.length > 0
				? pkg.authors.join(', ')
				: 'the ' +
					pkg.name +
					' authors' +
					(pkg.repository ? ' (' + pkg.repository + ')' : '');
		sources.push({
			section: 'crate',
			name: pkg.name,
			version: pkg.version,
			license,
			files: readLicenseFiles(dir, rels),
			shipsNone: rels.length === 0,
			holder
		});
	}

	// rusqlite's "bundled" feature compiles the SQLite amalgamation into the
	// binary. SQLite is public domain and says so in the source, so that notice
	// is its "license file".
	const sqlite = [...shipped].find((k) => k.startsWith('libsqlite3-sys '));
	if (sqlite) sources.push(bundledSqlite(byKey.get(sqlite)!));

	fillShipsNone(sources);
	return sources;
}

function cmpKey(a: string, b: string): number {
	const [na, va] = a.split(' ');
	const [nb, vb] = b.split(' ');
	return cmp(na, nb) || cmpVersion(va, vb);
}

function bundledSqlite(pkg: CargoPackage): Source {
	const path = join(dirname(pkg.manifest_path), 'sqlite3', 'sqlite3.c');
	// The version and the notice are both in the first KiB of a file of many MiB.
	const buf = Buffer.alloc(1 << 20);
	const fd = openSync(path, 'r');
	const n = readSync(fd, buf, 0, buf.length, 0);
	closeSync(fd);
	const head = buf.subarray(0, n).toString('utf8');
	const version = /#define SQLITE_VERSION\s+"([^"]+)"/.exec(head)?.[1];
	const lines = head.split('\n');
	const first = lines.findIndex((l) =>
		l.includes('The author disclaims copyright to this source code')
	);
	const last = lines.findIndex((l) =>
		l.includes('never taking more than you give')
	);
	if (!version || first < 0 || last < first) {
		return fail(
			'libsqlite3-sys: sqlite3.c has changed shape; update bundledSqlite in tools/notices.ts'
		);
	}
	const text = normalise(
		lines
			.slice(first, last + 1)
			.map((l) => l.replace(/^\*\* ?/, ''))
			.join('\n')
	);
	return {
		section: 'c',
		name: 'sqlite',
		version,
		license: 'public domain',
		files: [{ path: 'sqlite3/sqlite3.c', text }],
		shipsNone: false,
		holder: ''
	};
}

// The MIT license as SPDX gives it, with the holder filled in from the crate's
// own manifest: the most that can be said for a crate that ships none.
function mitTemplate(holder: string): string {
	return [
		'MIT License',
		'',
		'Copyright (c) ' + holder,
		'',
		'Permission is hereby granted, free of charge, to any person obtaining a copy',
		'of this software and associated documentation files (the "Software"), to deal',
		'in the Software without restriction, including without limitation the rights',
		'to use, copy, modify, merge, publish, distribute, sublicense, and/or sell',
		'copies of the Software, and to permit persons to whom the Software is',
		'furnished to do so, subject to the following conditions:',
		'',
		'The above copyright notice and this permission notice shall be included in all',
		'copies or substantial portions of the Software.',
		'',
		'THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR',
		'IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,',
		'FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE',
		'AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER',
		'LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,',
		'OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE',
		'SOFTWARE.'
	].join('\n');
}

// A crate with no license file gets the standard text of each license in its
// expression. Only the ones nems' dependencies have needed are known: a new
// one stops the generator rather than get a guessed text.
function fillShipsNone(sources: Source[]): void {
	const apache = commonestApache(sources);
	for (const source of sources) {
		if (!source.shipsNone) continue;
		const ids = [
			...new Set(
				source.license.split(/\s+(?:OR|AND|WITH)\s+|\//).map((s) => s.trim())
			)
		].sort(cmp);
		for (const id of ids) {
			if (id === 'MIT') {
				source.files.push({
					path: '(standard text)',
					text: mitTemplate(source.holder)
				});
			} else if (id === 'Apache-2.0') {
				source.files.push({ path: '(standard text)', text: apache });
			} else {
				fail(
					source.name +
						' ' +
						source.version +
						' ships no license file and declares ' +
						id +
						', for which tools/notices.ts has no standard text'
				);
			}
		}
	}
}

// The standard Apache-2.0 text is the one most crates ship, byte for byte.
function commonestApache(sources: Source[]): string {
	const counts = new Map<string, number>();
	for (const s of sources) {
		for (const f of s.files) {
			if (
				kindOf(f.text) === 'apache-2.0' &&
				/END OF TERMS AND CONDITIONS/.test(f.text)
			) {
				counts.set(f.text, (counts.get(f.text) ?? 0) + 1);
			}
		}
	}
	const best = [...counts].sort((a, b) => b[1] - a[1] || cmp(a[0], b[0]))[0];
	if (!best)
		return fail(
			'no crate ships the Apache-2.0 text, which a crate without a license file needs'
		);
	return best[0];
}

// ---- npm -------------------------------------------------------------------

type NpmManifest = {
	name: string;
	version: string;
	license?: string | { type: string };
	dependencies?: Record<string, string>;
};

// pnpm links a package's own dependencies next to it, in the node_modules
// that holds it, so a dependency is found beside the real path of the package
// that has it.
function resolveNpm(from: string, name: string): string {
	let dir = from;
	for (;;) {
		const inside = join(dir, 'node_modules', name);
		const beside = basename(dir) === 'node_modules' ? join(dir, name) : inside;
		for (const candidate of [inside, beside]) {
			if (existsSync(join(candidate, 'package.json')))
				return realpathSync(candidate);
		}
		const up = dirname(dir);
		if (up === dir) {
			return fail(
				name +
					' is not installed under www/node_modules (cd www && pnpm install --frozen-lockfile)'
			);
		}
		dir = up;
	}
}

const escapeRegExp = (s: string): string =>
	s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');

function npmSources(): Source[] {
	const www = join(ROOT, 'www');
	const lockPath = join(www, 'pnpm-lock.yaml');
	if (!existsSync(lockPath)) fail('www/pnpm-lock.yaml is missing');
	const lock = readText(lockPath);
	const real = new Map<string, string>();
	const manifests = new Map<string, NpmManifest>();
	const sources: Source[] = [];
	for (const want of NPM_PACKAGES) {
		const from =
			want.via === null
				? www
				: (real.get(want.via) ?? resolveNpm(www, want.via));
		const dir = resolveNpm(from, want.name);
		real.set(want.name, dir);
		const manifest = JSON.parse(
			readText(join(dir, 'package.json'))
		) as NpmManifest;
		manifests.set(want.name, manifest);
		// What is installed must be what the lockfile says, or this file would
		// differ between a fresh clone and a stale checkout.
		const named = new RegExp(
			"^  '?" +
				escapeRegExp(want.name) +
				'@' +
				escapeRegExp(manifest.version) +
				"'?:",
			'm'
		);
		if (!named.test(lock)) {
			fail(
				'www/node_modules has ' +
					want.name +
					' ' +
					manifest.version +
					', which www/pnpm-lock.yaml does not name (pnpm install --frozen-lockfile)'
			);
		}
		const rels = findLicenseFiles(dir, false);
		if (rels.length === 0) fail(want.name + ' ships no license file');
		const license =
			typeof manifest.license === 'string'
				? manifest.license
				: (manifest.license?.type ?? fail(want.name + ' declares no license'));
		sources.push({
			section: 'npm',
			name: want.name,
			version: manifest.version,
			license,
			files: readLicenseFiles(dir, rels),
			shipsNone: false,
			holder: ''
		});
	}
	checkNpmRuntimeCoverage(www, real, manifests);
	return sources;
}

// Guard against a svelte, kit or site upgrade silently pulling a new npm
// package into the client bundle without listing it in NPM_PACKAGES.
function checkNpmRuntimeCoverage(
	www: string,
	real: Map<string, string>,
	manifests: Map<string, NpmManifest>
): void {
	const listed = new Set(NPM_PACKAGES.map((p) => p.name));
	const walkFiles = (dir: string, exts: string[]): string[] => {
		const out: string[] = [];
		for (const entry of readdirSync(dir, { withFileTypes: true })) {
			const full = join(dir, entry.name);
			if (entry.isDirectory()) out.push(...walkFiles(full, exts));
			else if (exts.some((ext) => entry.name.endsWith(ext))) out.push(full);
		}
		return out;
	};
	const pkgName = (spec: string): string =>
		spec.startsWith('@')
			? spec.split('/').slice(0, 2).join('/')
			: spec.split('/')[0];
	const isExternal = (spec: string): boolean =>
		spec !== '' &&
		!spec.startsWith('.') &&
		!spec.startsWith('/') &&
		!spec.startsWith('$') &&
		!spec.startsWith('#') &&
		!spec.startsWith('<') &&
		!/^[a-z][a-z0-9+.-]*:/i.test(spec);
	// Remove comments while leaving quoted strings (such as `'**/*.js'`) intact.
	const stripComments = (src: string): string =>
		src.replace(
			/('(?:\\.|[^'\\\n])*'|"(?:\\.|[^"\\\n])*")|\/\*[\s\S]*?\*\/|\/\/[^\n]*/g,
			(_, str: string | undefined) => str ?? ''
		);

	const kitDir = real.get('@sveltejs/kit');
	const svelteDir = real.get('svelte');
	if (!kitDir || !svelteDir)
		fail('checkNpmRuntimeCoverage expects @sveltejs/kit and svelte');

	const kitClientDir = join(kitDir, 'src', 'runtime', 'client');
	const kitAppDir = join(kitDir, 'src', 'runtime', 'app');
	const svelteClientDir = join(svelteDir, 'src', 'internal', 'client');
	const svelteSharedDir = join(svelteDir, 'src', 'internal', 'shared');
	for (const required of [
		kitClientDir,
		kitAppDir,
		svelteClientDir,
		svelteSharedDir
	]) {
		if (!existsSync(required)) {
			fail(
				'expected runtime directory missing (' +
					relative(ROOT, required) +
					'); update checkNpmRuntimeCoverage in tools/notices.ts'
			);
		}
	}

	const scanList = [
		...walkFiles(join(www, 'src'), ['.ts', '.js', '.svelte', '.css']),
		...walkFiles(kitClientDir, ['.js']),
		...walkFiles(kitAppDir, ['.js']).filter(
			(f) => !relative(kitAppDir, f).includes('server')
		),
		join(kitDir, 'src', 'runtime', 'shared.js'),
		...walkFiles(svelteClientDir, ['.js']),
		...walkFiles(svelteSharedDir, ['.js'])
	].filter(existsSync);

	const missing = new Map<string, string>();
	for (const file of scanList) {
		const src = stripComments(readText(file));
		const specs: string[] = [];
		if (file.endsWith('.css')) {
			for (const m of src.matchAll(
				/@import\s+['"]([^'"]+)['"]|url\(\s*['"]?([^'")\s]+)['"]?\s*\)/g
			)) {
				specs.push(m[1] ?? m[2]);
			}
		} else {
			for (const m of src.matchAll(
				/(?:^|[\n;])\s*(?:import|export)\s+(?!type\b)(?:[^;\n{}]*(?:\{[^}]*\})?[^;\n]*?\bfrom\s*)?['"]([^'"]+)['"]/g
			)) {
				specs.push(m[1]);
			}
		}
		for (const spec of specs) {
			if (!isExternal(spec)) continue;
			const pkg = pkgName(spec);
			if (!listed.has(pkg) && !missing.has(pkg)) {
				missing.set(pkg, relative(ROOT, file));
			}
		}
	}

	// Non-framework runtime packages ship whole, so any dependency they declare
	// also belongs in NPM_PACKAGES.
	for (const [name, manifest] of manifests) {
		if (name === '@sveltejs/kit' || name === 'svelte') continue;
		for (const dep of Object.keys(manifest.dependencies ?? {})) {
			if (!listed.has(dep) && !missing.has(dep)) {
				missing.set(dep, name + ' package.json');
			}
		}
	}

	if (missing.size > 0) {
		const detail = [...missing]
			.sort((a, b) => cmp(a[0], b[0]))
			.map(([pkg, where]) => pkg + ' (from ' + where + ')')
			.join(', ');
		fail(
			'client runtime imports npm package(s) missing from NPM_PACKAGES in tools/notices.ts: ' +
				detail
		);
	}
}

// ---- grouping texts ----------------------------------------------------------

// What a text is, for ordering and a heading only: the text shown is always
// the file's own, so a wrong guess here costs a misleading label at worst.
const MIT_GRANT =
	/Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files/i;
const MIT_CONDITION =
	/The above copyright notice and this permission notice shall be included/i;
const ISC_GRANT =
	/Permission to use, copy, modify, and\/or distribute this software for any purpose with or without fee is hereby granted/;
const LLVM_EXCEPTION = /LLVM Exceptions to the Apache 2\.0 License/;
const MARKERS: [string, (flat: string) => boolean][] = [
	[
		'apache-2.0',
		(f) => /Apache License Version 2\.0/.test(f) && !LLVM_EXCEPTION.test(f)
	],
	[
		'apache-2.0 with llvm exception',
		(f) => /Apache License Version 2\.0/.test(f) && LLVM_EXCEPTION.test(f)
	],
	['mit', (f) => MIT_GRANT.test(f) && MIT_CONDITION.test(f)],
	['mit-0', (f) => MIT_GRANT.test(f) && !MIT_CONDITION.test(f)],
	[
		'bsd-3-clause',
		(f) =>
			/Redistribution and use in source and binary forms/.test(f) &&
			/Neither the name/.test(f)
	],
	[
		'bsd-2-clause',
		(f) =>
			/Redistribution and use in source and binary forms/.test(f) &&
			!/Neither the name/.test(f)
	],
	['isc', (f) => ISC_GRANT.test(f) && /granted, provided that/.test(f)],
	['0bsd', (f) => ISC_GRANT.test(f) && !/granted, provided that/.test(f)],
	[
		'zlib',
		(f) =>
			/This software is provided 'as-is', without any express or implied warranty/.test(
				f
			)
	],
	['unicode', (f) => /UNICODE.{0,12}LICENSE/i.test(f)],
	['boost', (f) => /Boost Software License/.test(f)],
	[
		'unlicense',
		(f) =>
			/This is free and unencumbered software released into the public domain/.test(
				f
			)
	],
	['cc0-1.0', (f) => /CC0 1\.0 Universal/.test(f)],
	['ofl-1.1', (f) => /SIL OPEN FONT LICENSE Version 1\.1/i.test(f)],
	[
		'public domain',
		(f) => /The author disclaims copyright to this source code/.test(f)
	]
];
const KIND_ORDER = [...MARKERS.map(([k]) => k), 'several', 'other'];

function kindOf(text: string): string {
	// Some files comment every line out ("// Copyright ..."), as untrusted's does.
	const flat = text.replace(/^\s*\/\/ ?/gm, '').replace(/\s+/g, ' ');
	const hits = MARKERS.filter(([, test]) => test(flat)).map(([k]) => k);
	return hits.length === 1 ? hits[0] : hits.length === 0 ? 'other' : 'several';
}

// The first copyright line, to tell the many MIT texts apart in a heading.
function copyrightOf(text: string): string {
	for (const line of text.split('\n').slice(0, 12)) {
		const t = line.trim();
		if (/^(copyright\b(?!\s+and\b)|\(c\)|©)/i.test(t)) {
			const sentence = /^.*?\ball rights reserved\b\.?/i.exec(t)?.[0] ?? t;
			return sentence.length > 100 ? sentence.slice(0, 99) + '…' : sentence;
		}
	}
	return '';
}

// The Apache-2.0 text ends its terms at "END OF TERMS AND CONDITIONS" and then
// carries an appendix, instructions for applying the license to one's own
// work, which most projects leave as it is and some fill in with their own
// copyright line. The instructions aren't terms, so a file whose appendix is
// the standard one is reduced to its terms, and the filled-in copyright line,
// if there is one, is kept as the file's notice. Any other appendix (extra
// exceptions, other notices) leaves the file whole, so nothing is dropped.
const APACHE_END = 'END OF TERMS AND CONDITIONS';
const APACHE_APPENDIX =
	/^APPENDIX: How to apply the Apache License to your work\. To apply the Apache License to your work, attach the following boilerplate notice, with the fields enclosed by brackets "[\[{][\]}]" replaced with your own identifying information\. \(Don't include the brackets!\) The text should be enclosed in the appropriate comment syntax for the file format\. We also recommend that a file or class name and description of purpose be included on the same "printed page" as the copyright notice for easier identification within third-party archives\.(?: (Copyright .*?))? Licensed under the Apache License, Version 2\.0 \(the "License"\); you may not use this file except in compliance with the License\. You may obtain a copy of the License at https?:\/\/www\.apache\.org\/licenses\/LICENSE-2\.0 Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied\. See the License for the specific language governing permissions and limitations under the License\.$/;
const APACHE_BLANK_COPYRIGHT =
	/^Copyright [\[{]yyyy[\]}] [\[{]name of copyright owner[\]}]$/;

function splitApache(text: string): { terms: string; notice: string } {
	const at = text.indexOf(APACHE_END);
	if (at < 0 || kindOf(text) !== 'apache-2.0')
		return { terms: text, notice: '' };
	const end = at + APACHE_END.length;
	const appendix = text.slice(end).replace(/\s+/g, ' ').trim();
	if (appendix === '') return { terms: text.slice(0, end), notice: '' };
	const m = APACHE_APPENDIX.exec(appendix);
	if (!m) return { terms: text, notice: '' };
	const notice = m[1] ?? '';
	return {
		terms: text.slice(0, end),
		notice: APACHE_BLANK_COPYRIGHT.test(notice) ? '' : notice
	};
}

type Group = {
	id: number;
	text: string;
	kind: string;
	label: string;
	users: Source[];
	// A copyright line a user filled into the appendix of its Apache text.
	notices: Map<Source, string[]>;
};

function groupTexts(sources: Source[]): {
	groups: Group[];
	textsOf: Map<Source, number[]>;
} {
	// Texts that differ only in whitespace (a centred heading indented by 30
	// columns or 33, a line wrapped elsewhere) are the same license, so they
	// share a group; the group shows the variant most packages ship, the
	// smallest on a tie.
	const squash = (text: string): string => text.replace(/\s+/g, ' ').trim();
	type Draft = {
		variants: Map<string, number>;
		users: Source[];
		notices: Map<Source, string[]>;
	};
	const byKey = new Map<string, Draft>();
	for (const source of sources) {
		for (const file of source.files) {
			const { terms, notice } = splitApache(file.text);
			const key = squash(terms);
			let draft = byKey.get(key);
			if (!draft) {
				draft = { variants: new Map(), users: [], notices: new Map() };
				byKey.set(key, draft);
			}
			draft.variants.set(terms, (draft.variants.get(terms) ?? 0) + 1);
			if (!draft.users.includes(source)) draft.users.push(source);
			if (notice !== '')
				draft.notices.set(source, [
					...(draft.notices.get(source) ?? []),
					notice
				]);
		}
	}
	const groups: Group[] = [];
	for (const draft of byKey.values()) {
		const text = [...draft.variants].sort(
			(a, b) => b[1] - a[1] || cmp(a[0], b[0])
		)[0][0];
		const kind = kindOf(text);
		const copyright = kind === 'apache-2.0' ? '' : copyrightOf(text);
		const firstLine =
			text
				.split('\n')
				.find((l) => l.trim() !== '')
				?.trim() ?? '';
		const label =
			copyright !== ''
				? kind + ': ' + copyright
				: kind === 'other'
					? firstLine.slice(0, 80)
					: kind === 'several'
						? 'several licenses in one text'
						: kind;
		groups.push({
			id: 0,
			text,
			kind,
			label,
			users: draft.users,
			notices: draft.notices
		});
	}
	const first = (g: Group): Source => [...g.users].sort(cmpSource)[0];
	groups.sort(
		(a, b) =>
			KIND_ORDER.indexOf(a.kind) - KIND_ORDER.indexOf(b.kind) ||
			cmp(a.label, b.label) ||
			cmpSource(first(a), first(b)) ||
			cmp(a.text, b.text)
	);
	groups.forEach((g, i) => (g.id = i + 1));
	const textsOf = new Map<Source, number[]>();
	for (const g of groups) {
		for (const u of g.users) textsOf.set(u, [...(textsOf.get(u) ?? []), g.id]);
	}
	return { groups, textsOf };
}

function cmpSource(a: Source, b: Source): number {
	return (
		cmp(a.section, b.section) ||
		cmp(a.name, b.name) ||
		cmpVersion(a.version, b.version)
	);
}

// ---- the document ----------------------------------------------------------

// Inline code that can hold anything (a copyright line may have <addresses> or
// [links] in it, which markdown would otherwise act on): delimited by one
// backtick more than the longest run inside.
function code(text: string): string {
	const longest = Math.max(
		0,
		...(text.match(/`+/g) ?? []).map((r) => r.length)
	);
	const tick = '`'.repeat(longest + 1);
	const pad = text.startsWith('`') || text.endsWith('`') ? ' ' : '';
	return tick + pad + text + pad + tick;
}

// A code fence longer than any run of backticks in the text, so the text
// can't end it.
function fenced(text: string): string[] {
	const longest = Math.max(
		2,
		...(text.match(/`+/g) ?? []).map((r) => r.length)
	);
	const fence = '`'.repeat(longest + 1);
	return [fence + 'text', text, fence];
}

function table(
	rows: Source[],
	textsOf: Map<Source, number[]>,
	head: string
): string[] {
	const out = [
		'| ' + head + ' | version | license | text |',
		'| --- | --- | --- | --- |'
	];
	for (const s of rows) {
		const links = (textsOf.get(s) ?? [])
			.map((n) => '[' + n + '](#text-' + n + ')')
			.join(', ');
		out.push(
			'| `' +
				s.name +
				'` | ' +
				s.version +
				' | ' +
				s.license +
				' | ' +
				links +
				' |'
		);
	}
	return out;
}

function render(sources: Source[]): string {
	const { groups, textsOf } = groupTexts(sources);
	const crates = sources.filter((s) => s.section === 'crate').sort(cmpSource);
	const c = sources.filter((s) => s.section === 'c').sort(cmpSource);
	const npm = sources.filter((s) => s.section === 'npm').sort(cmpSource);
	const none = crates.filter((s) => s.shipsNone);
	const lines: string[] = [];
	const add = (...l: string[]) => lines.push(...l);

	add(
		'# third-party notices',
		'',
		'nems is free software under the gnu general public license, version 3 or (at your option) any later version (`GPL-3.0-or-later`; see [`LICENSE`](LICENSE)). it is built from the third-party software listed here, which keeps its own licenses. this file reproduces them, as they ask.',
		'',
		'it is generated by `node tools/notices.ts` from `Cargo.lock`, the sources of the crates, `www/pnpm-lock.yaml` and the installed `www/node_modules`, and checked by `node tools/notices.ts --check`. it holds no paths or dates, so every machine writes the same file. do not edit it by hand: change a dependency, then regenerate it.',
		'',
		'each license text appears once, under a number, with everything that uses exactly that text listed above it (texts that differ only in indentation or wrapping count as the same). the tables say which numbers belong to which package. the apache-2.0 text is given up to its terms: the appendix on applying the license to your own work is left out, and a copyright line a package filled into it is listed with the package instead.',
		'',
		'## rust crates',
		'',
		'the ' +
			crates.length +
			' crates below are linked into the nems binary: the normal dependencies of nems, with the features it enables, as `cargo tree -e normal,no-proc-macro` reports them for linux and macos on x86_64 and aarch64 (the release image is linux; people build on macos). a crate that only one of those needs is listed anyway; one that only windows needs is not. procedural macros and what only they depend on, build scripts and tests run at build time and are not in the binary, so they are not listed.'
	);
	if (none.length > 0) {
		const names = none.map((s) => s.name + ' ' + s.version).join(', ');
		add(
			'',
			(none.length === 1 ? 'one crate ships' : none.length + ' crates ship') +
				' no license file (' +
				names +
				'). for ' +
				(none.length === 1 ? 'it' : 'them') +
				", the standard text of each license in its declared expression is reproduced, and the copyright holder of the mit text is taken from the crate's manifest."
		);
	}
	add('', ...table(crates, textsOf, 'crate'));

	if (c.length > 0) {
		add(
			'',
			'## c code compiled in',
			'',
			'rusqlite is built with its `bundled` feature, which compiles the sqlite amalgamation (from the libsqlite3-sys crate above) into the binary. sqlite is in the public domain; the notice its source carries is reproduced as the text below. ring also compiles c and assembly from boringssl, under the licenses in its own files, listed with ring above.',
			'',
			...table(c, textsOf, 'component')
		);
	}

	add(
		'',
		'## web interface',
		'',
		'the web remote embedded in the binary is a sveltekit site (`www/`). the packages whose code is in the built site, and the font it serves, are listed here; the tools that build and test the site are not shipped. the font is ibm plex mono, from the npm package @fontsource/ibm-plex-mono, under the sil open font license 1.1: its copyright notice is the start of its text below.',
		'',
		...table(npm, textsOf, 'package')
	);

	add('', '## license texts');
	for (const g of groups) {
		const users = [...g.users]
			.sort(cmpSource)
			.map((u) => {
				const notices = [...new Set(g.notices.get(u) ?? [])].map(code);
				const remarks = [
					...(u.shipsNone ? ['standard text; the crate ships none'] : []),
					...(notices.length > 0 ? ['its copy says ' + notices.join(', ')] : [])
				];
				return (
					code(u.name + ' ' + u.version) +
					(remarks.length > 0 ? ' (' + remarks.join('; ') + ')' : '')
				);
			})
			.join(', ');
		add(
			'',
			'### text ' + g.id,
			'',
			code(g.label),
			'',
			'used by: ' + users,
			'',
			...fenced(g.text)
		);
	}
	return lines.join('\n') + '\n';
}

// ---- main ------------------------------------------------------------------

function main(argv: string[]): number {
	let check = false;
	let file = join(ROOT, OUT_NAME);
	for (let i = 0; i < argv.length; i++) {
		if (argv[i] === '--check') check = true;
		else if (argv[i] === '--file' && i + 1 < argv.length)
			file = resolve(argv[++i]);
		else
			fail(
				'usage: node tools/notices.ts [--check] [--file <path>] (got ' +
					argv[i] +
					')'
			);
	}

	const sources = [...rustSources(), ...npmSources()];
	const next = render(sources);

	const shown = relative(process.cwd(), file) || file;
	if (check) {
		if (!existsSync(file)) {
			process.stderr.write(
				shown + ' does not exist; run: node tools/notices.ts\n'
			);
			return 1;
		}
		const have = readFileSync(file, 'utf8');
		if (have !== next) {
			const a = have.split('\n');
			const b = next.split('\n');
			let n = 0;
			while (n < a.length && n < b.length && a[n] === b[n]) n++;
			process.stderr.write(
				shown +
					' is out of date (first difference at line ' +
					(n + 1) +
					'); run: node tools/notices.ts\n'
			);
			return 1;
		}
		process.stdout.write(shown + ' is up to date\n');
		return 0;
	}
	if (!existsSync(file) || readFileSync(file, 'utf8') !== next)
		writeFileSync(file, next);
	process.stdout.write(
		'wrote ' +
			shown +
			': ' +
			sources.length +
			' packages, ' +
			Math.round(Buffer.byteLength(next) / 1024) +
			' KiB\n'
	);
	return 0;
}

try {
	process.exitCode = main(process.argv.slice(2));
} catch (e) {
	if (!(e instanceof Fatal)) throw e;
	process.stderr.write('notices: ' + e.message + '\n');
	process.exitCode = 2;
}
