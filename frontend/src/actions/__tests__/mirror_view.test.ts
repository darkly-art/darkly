import { describe, it, expect, vi, beforeAll, afterEach } from 'vitest';

vi.mock('../../../wasm/pkg/darkly_wasm', async () => ({
    compute_view_matrices: (await import('../../canvas/__tests__/fake_view_matrices')).fakeComputeViewMatrices,
}));

import { registerActions } from '../index';
import { actions } from '../registry';
import { CENTER, fakeCanvas, planeUnder, zoomedInInstance } from '../../canvas/__tests__/view_fixture';

beforeAll(() => {
    registerActions();
});
afterEach(() => {
    vi.unstubAllGlobals();
});

describe('mirrorViewH', () => {
    it('flips the view about the viewport center, not the offscreen canvas center', () => {
        const el = fakeCanvas();
        const inst = zoomedInInstance(el);
        const before = planeUnder(CENTER, el);

        actions.dispatch('mirrorViewH');

        expect(inst.mirrorH).toBe(true);
        const after = planeUnder(CENTER, el);
        expect(after.x).toBeCloseTo(before.x, 2);
        expect(after.y).toBeCloseTo(before.y, 2);
    });
});
