import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

// View changes keep the plane point under their pivot (viewport center, cursor,
// or finger midpoint) where it is on screen. These run the real `app` view
// state and its `viewMatrices` derivation over a model of the engine transform.
vi.mock('../../../wasm/pkg/darkly_wasm', async () => ({
    compute_view_matrices: (await import('./fake_view_matrices')).fakeComputeViewMatrices,
}));

import { config } from '../../config/store.svelte';
import { nav } from '../navigation.svelte';
import type { DarklyInstance } from '../../state/app.svelte';
import { CENTER, fakeCanvas, planeUnder, zoomedInInstance } from './view_fixture';

const DEG = Math.PI / 180;
const HOTKEYS: Record<string, unknown> = {
    'hotkeys.nav.rotate': 'Shift',
    'hotkeys.nav.zoom': 'Ctrl',
    'hotkeys.nav.rotateSnap': 'Alt',
    'nav.rotateDetent': true,
    'input.fingerPainting': true,
};

function ptr(x: number, y: number, mods: Partial<PointerEvent> = {}, id = 1): PointerEvent {
    return {
        pointerId: id, clientX: x, clientY: y,
        shiftKey: false, ctrlKey: false, altKey: false, ...mods,
    } as PointerEvent;
}

function expectSamePoint(got: { x: number; y: number }, want: { x: number; y: number }) {
    expect(got.x).toBeCloseTo(want.x, 2);
    expect(got.y).toBeCloseTo(want.y, 2);
}

let el: HTMLCanvasElement;
let inst: DarklyInstance;
beforeEach(() => {
    vi.spyOn(config, 'get').mockImplementation((key: string) => HOTKEYS[key]);
    el = fakeCanvas();
    inst = zoomedInInstance(el);
    nav.spaceHeld = false;
    nav.mode = 'none';
    nav.onTouchPointerUp(ptr(0, 0, {}, 1));
    nav.onTouchPointerUp(ptr(0, 0, {}, 2));
});
afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
});

describe('view rotation pivot', () => {
    it('drag rotate turns about the viewport center, not the offscreen canvas center', () => {
        const before = planeUnder(CENTER, el);
        nav.spaceHeld = true;
        nav.onPointerDown(ptr(CENTER.x + 200, CENTER.y, { shiftKey: true }), el);
        nav.onPointerMove(ptr(CENTER.x, CENTER.y + 200, { shiftKey: true }), el);

        // A quarter turn clockwise about the viewport center.
        expect(inst.rotation).toBeCloseTo(0.3 - 90 * DEG, 6);
        expectSamePoint(planeUnder(CENTER, el), before);
    });

    it('two-finger rotate keeps the plane point between the fingers under them', () => {
        const f1 = { x: 300, y: 300 };
        nav.onTouchPointerDown(ptr(f1.x, f1.y, {}, 1));
        nav.onTouchPointerDown(ptr(500, 300, {}, 2));
        const before = planeUnder({ x: 400, y: 300 }, el);

        // Finger 2 swings 20° and spreads out: zoom and rotate in one move.
        const f2 = { x: f1.x + 250 * Math.cos(-20 * DEG), y: f1.y + 250 * Math.sin(-20 * DEG) };
        nav.onTouchPointerMove(ptr(f2.x, f2.y, {}, 2), el);

        expect(inst.rotation).toBeCloseTo(0.3 + 20 * DEG, 6);
        expectSamePoint(planeUnder({ x: (f1.x + f2.x) / 2, y: (f1.y + f2.y) / 2 }, el), before);
    });
});

describe('view zoom pivot', () => {
    it('wheel zoom keeps the plane point under the cursor fixed', () => {
        const cursor = { x: 600, y: 200 };
        const before = planeUnder(cursor, el);
        nav.onWheel({
            clientX: cursor.x, clientY: cursor.y, deltaX: 0, deltaY: -200, deltaMode: 0,
            ctrlKey: true, shiftKey: false, altKey: false, preventDefault: () => {},
        } as unknown as WheelEvent, el);

        expect(inst.zoom).toBeGreaterThan(8);
        expectSamePoint(planeUnder(cursor, el), before);
    });

    it('drag zoom keeps the plane point under the viewport center fixed', () => {
        const before = planeUnder(CENTER, el);
        nav.spaceHeld = true;
        nav.onPointerDown(ptr(CENTER.x, CENTER.y, { ctrlKey: true }), el);
        nav.onPointerMove(ptr(CENTER.x, CENTER.y - 100, { ctrlKey: true }), el);

        expect(inst.zoom).toBeGreaterThan(8);
        expectSamePoint(planeUnder(CENTER, el), before);
    });
});
