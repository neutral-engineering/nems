// A zip's fingerprint is worked out in the browser (src/lib/fingerprint.ts)
// and again on the server (Fingerprint in src/imports.rs), and the two must
// agree bit for bit or a zip already imported is sent again. The vectors for
// the empty file and "abc" are copied from the Rust test
// fingerprints_are_sha256_of_length_and_tail; the ones around the 1 MiB
// boundary use the byte pattern of only_the_length_and_the_end_count
// ((i % 251) as u8) and were computed with node:crypto, not with the code
// under test.

import { createHash } from 'node:crypto';
import { describe, expect, it } from 'vitest';
import {
	fingerprint,
	fingerprintOf,
	sha256Hex,
	TAIL
} from '#lib/fingerprint.ts';

/** The reference: SHA-256 of the length (8 bytes, little-endian) and the tail. */
function reference(length: number, tail: Uint8Array): string {
	const head = Buffer.alloc(8);
	head.writeBigUInt64LE(BigInt(length));
	return createHash('sha256').update(head).update(tail).digest('hex');
}

/** The byte pattern of only_the_length_and_the_end_count in src/imports.rs. */
function pattern(length: number): Uint8Array<ArrayBuffer> {
	return Uint8Array.from({ length }, (_, i) => i % 251);
}

describe('the vectors of src/imports.rs', () => {
	it('fingerprints an empty file', () => {
		expect(fingerprintOf(0, new Uint8Array())).toBe(
			'af5570f5a1810b7af78caf4bc70a660f0df51e42baf91d4de5b2328de0e83dfc'
		);
	});

	it('fingerprints "abc", a file shorter than the tail', () => {
		const abc = new TextEncoder().encode('abc');
		expect(fingerprintOf(3, abc)).toBe(
			'ce91dc5eec0139adf091900d225971d6ad246a845bad791b5693a9d0d55dd391'
		);
	});

	it('reads a Blob the way of_file reads a file', async () => {
		expect(await fingerprint(new Blob([]))).toBe(
			'af5570f5a1810b7af78caf4bc70a660f0df51e42baf91d4de5b2328de0e83dfc'
		);
		expect(await fingerprint(new Blob(['abc']))).toBe(
			'ce91dc5eec0139adf091900d225971d6ad246a845bad791b5693a9d0d55dd391'
		);
	});

	it('uses the same tail size as imports::TAIL', () => {
		expect(TAIL).toBe(1048576);
	});
});

describe('the tail boundary', () => {
	// Hard-coded so that a change to either the tail size or the hash fails
	// here, not just a disagreement between two helpers.
	const vectors: [number, string][] = [
		[
			TAIL - 1,
			'9710085e80c0dac0505b22c35618d723c11e3e46947eb79664635f4f78ddc6f1'
		],
		[TAIL, '0d3d92c1e5e409fe8b05d7b564014d6e4b7960bb08feebd3d838414e3e2dd099'],
		[
			TAIL + 1,
			'40d8a13c8254e4314a7dc7a57ed0507e907536cfc999c801537f518d9e367cc8'
		],
		[
			TAIL + 4096,
			'caa91ec6065bc20d84589cebb1a1da45c49daa7e4207d1f007883c9747782578'
		]
	];

	for (const [length, expected] of vectors) {
		it('fingerprints a file of ' + length + ' bytes', async () => {
			const bytes = pattern(length);
			const got = await fingerprint(new Blob([bytes]));
			expect(got).toBe(expected);
			expect(got).toBe(
				reference(length, bytes.subarray(Math.max(0, length - TAIL)))
			);
		});
	}

	it('does not read the bytes before the tail', async () => {
		const bytes = pattern(TAIL + 4096);
		const before = await fingerprint(new Blob([bytes]));
		bytes[0] ^= 1;
		expect(await fingerprint(new Blob([bytes]))).toBe(before);
	});

	it('does read the last byte', async () => {
		const bytes = pattern(TAIL + 4096);
		const before = await fingerprint(new Blob([bytes]));
		bytes[bytes.length - 1] ^= 1;
		expect(await fingerprint(new Blob([bytes]))).not.toBe(before);
	});

	it('tells the same end on a longer file apart', async () => {
		const bytes = pattern(TAIL + 4096);
		const longer = new Uint8Array(bytes.length + 1);
		longer.set(bytes, 1);
		expect(await fingerprint(new Blob([longer]))).not.toBe(
			await fingerprint(new Blob([bytes]))
		);
	});
});

describe('the length field', () => {
	it('is eight bytes, little-endian, past 32 bits', () => {
		const tail = new TextEncoder().encode('end of a zip');
		for (const length of [
			255,
			256,
			2 ** 32 - 1,
			2 ** 32,
			2 ** 32 + 5,
			2 ** 40
		]) {
			expect(fingerprintOf(length, tail), String(length)).toBe(
				reference(length, tail)
			);
		}
	});
});

describe('sha256Hex', () => {
	it('matches node:crypto where the padding changes the block count', () => {
		// 55 bytes fit one block with the padding, 56 need a second.
		for (const n of [0, 1, 54, 55, 56, 63, 64, 65, 119, 120, 1000]) {
			const data = pattern(n);
			expect(sha256Hex(data), String(n)).toBe(
				createHash('sha256').update(data).digest('hex')
			);
		}
	});
});
