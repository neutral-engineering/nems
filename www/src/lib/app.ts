/** What this program is called, for every string a person or the browser keeps. */
export const APP_NAME = 'nems';

/**
 * A `localStorage` key of ours. Prefixed so that two apps served from one
 * origin (a dev proxy, say) never read each other's settings.
 */
export function storageKey(name: string): string {
	return `${APP_NAME}:${name}`;
}
