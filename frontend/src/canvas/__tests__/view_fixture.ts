import { vi } from 'vitest';
import { DarklyInstance, setActiveInstance } from '../../state/app.svelte';
import { screenToCanvas } from '../coordinates';

export const DPR = 2;
export const VIEW_W = 800;
export const VIEW_H = 600;

/** A canvas element at a non-zero page offset, `VIEW_W`x`VIEW_H` CSS. */
export function fakeCanvas(): HTMLCanvasElement {
    return {
        getBoundingClientRect: () => ({ left: 40, top: 30, width: VIEW_W, height: VIEW_H }),
    } as unknown as HTMLCanvasElement;
}

/** The viewport center of {@link fakeCanvas}, in client CSS px. */
export const CENTER = { x: 40 + VIEW_W / 2, y: 30 + VIEW_H / 2 };

/** An active instance zoomed in on a cropped document and panned so its
 *  canvas center sits far outside the viewport, as it does while working on a
 *  detail near the edge of a large canvas. */
export function zoomedInInstance(el: HTMLCanvasElement): DarklyInstance {
    vi.stubGlobal('window', { devicePixelRatio: DPR });
    const inst = new DarklyInstance();
    inst.requestFrame = vi.fn();
    inst.engine = {} as DarklyInstance['engine'];
    inst.canvasEl = el;
    inst.viewportW = VIEW_W * DPR;
    inst.viewportH = VIEW_H * DPR;
    inst.docW = 3000;
    inst.docH = 2000;
    inst.canvasOriginX = 120;
    inst.canvasOriginY = -80;
    inst.zoom = 8;
    inst.rotation = 0.3;
    inst.panX = 1500;
    inst.panY = -1200;
    setActiveInstance(inst);
    return inst;
}

/** The plane point under client point `p`. */
export function planeUnder(p: { x: number; y: number }, el: HTMLCanvasElement) {
    return screenToCanvas(p.x, p.y, el);
}
