// Import-free so a `vi.mock` factory for the wasm bridge can load it without
// pulling in the modules that import the bridge.

/**
 * The tests' model of the engine's view parameterization
 * (`ViewTransform::from_pan_zoom_rotate`): the canvas center is mirrored,
 * scaled by zoom, rotated, then placed at viewport center + pan. Stands in for
 * the wasm `compute_view_matrices` (same signature and packing, `[screen→plane
 * (6), plane→screen (6)]` row-major) because vitest has no wasm. Pivoting about
 * the canvas center is the point: a model that pivoted on the viewport center
 * would hide every pivot bug.
 */
export function fakeComputeViewMatrices(
    panX: number, panY: number,
    zoom: number, rotation: number, mirrorH: boolean,
    screenW: number, screenH: number,
    originX: number, originY: number,
    canvasW: number, canvasH: number,
): Float32Array {
    const c = Math.cos(rotation);
    const s = Math.sin(rotation);
    const m = mirrorH ? -1 : 1;
    // plane→screen linear part: R(-rotation) · zoom · diag(m, 1).
    const a = c * zoom * m, b = s * zoom;
    const cc = -s * zoom * m, d = c * zoom;
    const px = originX + canvasW / 2;
    const py = originY + canvasH / 2;
    const tx = screenW / 2 + panX - (a * px + b * py);
    const ty = screenH / 2 + panY - (cc * px + d * py);
    const det = a * d - b * cc;
    const ia = d / det, ib = -b / det, ic = -cc / det, id = a / det;
    return new Float32Array([
        ia, ib, -(ia * tx + ib * ty), ic, id, -(ic * tx + id * ty),
        a, b, tx, cc, d, ty,
    ]);
}
