import { describe, expect, it } from 'vitest';
import { APP_NAME, storageKey } from '../src/lib/app';

describe('the name of the app', () => {
	it('is nems, and prefixes every storage key with it', () => {
		expect(APP_NAME).toBe('nems');
		expect(storageKey('library')).toBe('nems:library');
		expect(storageKey('playlists-open')).toBe('nems:playlists-open');
	});
});
