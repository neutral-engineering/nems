// fingerprintOf in dev/mock.ts is a third copy of the fingerprint rule (after
// src/imports.rs and src/lib/fingerprint.ts) and is not exported. The mock
// is driven over HTTP instead: a zip is uploaded, and the route that reports
// an import by fingerprint is asked for the value the Rust vectors give. If
// the mock worked out another fingerprint, it would answer "not imported".
// The expected values are those of fingerprint.test.ts: the first two are
// copied from the Rust test fingerprints_are_sha256_of_length_and_tail, the
// others come from only_the_length_and_the_end_count's byte pattern.

import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { startMock, type MockServer } from './mock-server';

const TAIL = 1 << 20;

/** The byte pattern of only_the_length_and_the_end_count in src/imports.rs. */
function pattern(length: number): Uint8Array<ArrayBuffer> {
	return Uint8Array.from({ length }, (_, i) => i % 251);
}

interface Vector {
	why: string;
	/** Distinct per vector: the mock forgets a zip whose album is replaced. */
	filename: string;
	body: Uint8Array<ArrayBuffer>;
	fingerprint: string;
}

const vectors: Vector[] = [
	{
		why: 'an empty file',
		filename: 'no-bytes.zip',
		body: new Uint8Array(),
		fingerprint:
			'af5570f5a1810b7af78caf4bc70a660f0df51e42baf91d4de5b2328de0e83dfc'
	},
	{
		why: '"abc", a file shorter than the tail',
		filename: 'abc.zip',
		body: new TextEncoder().encode('abc'),
		fingerprint:
			'ce91dc5eec0139adf091900d225971d6ad246a845bad791b5693a9d0d55dd391'
	},
	{
		why: 'a file of one byte over the tail',
		filename: 'tail-plus-one.zip',
		body: pattern(TAIL + 1),
		fingerprint:
			'40d8a13c8254e4314a7dc7a57ed0507e907536cfc999c801537f518d9e367cc8'
	},
	{
		why: 'a file of 4096 bytes over the tail',
		filename: 'tail-plus-4096.zip',
		body: pattern(TAIL + 4096),
		fingerprint:
			'caa91ec6065bc20d84589cebb1a1da45c49daa7e4207d1f007883c9747782578'
	},
	{
		// The mock reads a body in chunks and drops those that fall wholly
		// before the tail; this file drops many of them, one after another,
		// where the files above drop a few.
		why: 'a file of three tails and a bit, whose first chunks must be dropped',
		filename: 'three-tails.zip',
		body: pattern(3 * TAIL + 12345),
		// The same rule computed apart from the mock: sha256 of the length
		// (8 bytes, little-endian) and the last TAIL bytes of the pattern.
		fingerprint:
			'52e65f055ca040dd4cc83d45f17b6fc2387fe48a849e62ce5ee86d97942e89b3'
	}
];

describe('the mock fingerprints an upload as src/imports.rs does', () => {
	let mock: MockServer;

	beforeAll(async () => {
		mock = await startMock();
	}, 20_000);

	afterAll(async () => {
		await mock?.stop();
	});

	for (const v of vectors) {
		it(
			'knows the import of ' + v.why + ' by the reference value',
			async () => {
				const up = await fetch(
					mock.base +
						'/api/library/upload?filename=' +
						encodeURIComponent(v.filename),
					{
						method: 'POST',
						headers: { 'content-type': 'application/zip' },
						body: v.body
					}
				);
				expect(up.status).toBe(201);
				await up.arrayBuffer();
				const res = await fetch(
					mock.base + '/api/library/imports/' + v.fingerprint
				);
				expect(res.status).toBe(200);
				const body = (await res.json()) as {
					imported: { filename: string } | null;
				};
				expect(body.imported?.filename).toBe(v.filename);
			},
			20_000
		);
	}
});
