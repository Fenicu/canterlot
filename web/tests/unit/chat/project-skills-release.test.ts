import { describe, expect, it } from 'vitest';
import { PROJECT_SKILLS_CATALOG_ENABLED } from '#lib/release.js';

describe('release gates', () => {
	it('keeps the project skills catalog off in the released PWA', () => {
		expect(PROJECT_SKILLS_CATALOG_ENABLED).toBe(false);
	});
});
