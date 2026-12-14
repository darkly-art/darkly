import { app } from '../state/app.svelte';
import { config } from '../config/store.svelte';
import {
    snapAngleToGrid,
    detentAngle,
    CARDINAL_ANGLE_RAD,
    CARDINAL_TOL_RAD,
} from '../lib/angle';
import { panPinning, screenToCanvas, viewportCenter } from './coordinates';

type NavMode = 'none' | 'pan' | 'rotate' | 'zoom';

// 24x24 rotate cursor (circular arrows), white stroke with dark outline for visibility
const ROTATE_SVG = `<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none"><path d="M21 2v6h-6M3 22v-6h6M21 8A9 9 0 0 0 6 3.3L3 6M3 16a9 9 0 0 0 15 4.7l3-2.7" stroke="#000" stroke-width="3" stroke-linecap="round" stroke-linejoin="round"/><path d="M21 2v6h-6M3 22v-6h6M21 8A9 9 0 0 0 6 3.3L3 6M3 16a9 9 0 0 0 15 4.7l3-2.7" stroke="#fff" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>`;
const ROTATE_CURSOR = `url("data:image/svg+xml,${encodeURIComponent(ROTATE_SVG)}") 12 12, auto`;

/** Map modifier name to the corresponding PointerEvent/WheelEvent flag. */
function hasModifier(e: PointerEvent | WheelEvent, mod: string): boolean {
    if (mod === 'Shift') return e.shiftKey;
    if (mod === 'Ctrl') return e.ctrlKey;
    return e.altKey;
}

type Point = { x: number; y: number };

/** A plane point and the client point it stays under while the view changes
 *  (Krita's `KoViewTransformStillPoint`). Every zoom, rotation and mirror
 *  change pivots on one, so none of them depends on where the transform's own
 *  pivot (the canvas center) happens to be on screen. */
export interface StillPoint { plane: Point; screen: Point }

/** The still point for whatever plane point is under client point `screen`. */
export function stillAt(screen: Point, el: HTMLCanvasElement): StillPoint {
    return { plane: screenToCanvas(screen.x, screen.y, el), screen };
}

/** Re-pan so `sp.plane` sits under client point `screen` (by default the
 *  point it was taken at). Call after changing zoom, rotation or mirror. */
export function pin(sp: StillPoint, el: HTMLCanvasElement, screen: Point = sp.screen) {
    const pan = panPinning(sp.plane, screen, el);
    app.panX = pan.x;
    app.panY = pan.y;
}

class NavigationState {
    mode = $state<NavMode>('none');
    private startX = 0;
    private startY = 0;
    private startPanX = 0;
    private startPanY = 0;
    private startRotation = 0;
    private startZoom = 0;
    private startAngle = 0;
    /** Pivot of the drag rotate or drag zoom in flight: the viewport center. */
    private still: StillPoint | null = null;

    /** Track whether the navigation trigger key is held */
    spaceHeld = $state(false);

    /** Map a raw (unsnapped) absolute rotation to the displayed rotation.
     *  discrete (Alt) → hard 15° grid; else cardinal detent when enabled; else raw. */
    private snapCanvasRotation(raw: number, discrete: boolean): number {
        if (discrete) return snapAngleToGrid(raw);
        if (config.get('nav.rotateDetent') as boolean)
            return detentAngle(raw, CARDINAL_ANGLE_RAD, CARDINAL_TOL_RAD);
        return raw;
    }

    get isNavigating(): boolean {
        return this.mode !== 'none';
    }

    get cursor(): string {
        switch (this.mode) {
            case 'pan': return 'grabbing';
            case 'zoom': return 'zoom-in';
            case 'rotate': return ROTATE_CURSOR;
            default: return this.spaceHeld ? 'grab' : 'crosshair';
        }
    }

    /** The cursor the canvas should display. While the artist is navigating
     *  (trigger key held) nav owns the cursor outright: otherwise a tool that
     *  hides the native cursor (e.g. the brush's `'none'`, drawing its own ring)
     *  would shadow the grab/rotate cursor and the drag gesture would show
     *  nothing. Off the nav path, the active tool's cursor wins, falling back to
     *  nav's idle cursor. */
    get canvasCursor(): string {
        if (this.spaceHeld) return this.cursor;
        return app.toolCursor ?? this.cursor;
    }

    onKeyDown(e: KeyboardEvent) {
        if (e.code === config.get('hotkeys.nav.trigger') && !e.repeat) {
            e.preventDefault();
            this.spaceHeld = true;
        }
    }

    onKeyUp(e: KeyboardEvent) {
        if (e.code === config.get('hotkeys.nav.trigger')) {
            this.spaceHeld = false;
            this.mode = 'none';
        }
    }

    onPointerDown(e: PointerEvent, canvasEl: HTMLCanvasElement): boolean {
        if (!this.spaceHeld) return false;

        const zoom = config.get('hotkeys.nav.zoom') as string;
        const rotate = config.get('hotkeys.nav.rotate') as string;

        if (hasModifier(e, zoom)) {
            this.mode = 'zoom';
        } else if (hasModifier(e, rotate)) {
            this.mode = 'rotate';
        } else {
            this.mode = 'pan';
        }

        this.startX = e.clientX;
        this.startY = e.clientY;
        this.startPanX = app.panX;
        this.startPanY = app.panY;
        this.startRotation = app.rotation;
        this.startZoom = app.zoom;

        // Drag rotate and drag zoom pivot on the viewport center (Krita
        // `KisRotateCanvasAction`, GIMP `gimp_display_shell_rotate_drag`), and
        // rotation measures the cursor's sweep around that same point.
        if (this.mode === 'rotate' || this.mode === 'zoom') {
            this.still = stillAt(viewportCenter(canvasEl), canvasEl);
            this.startAngle = Math.atan2(
                e.clientY - this.still.screen.y,
                e.clientX - this.still.screen.x,
            );
        }

        return true; // consumed: don't dispatch to tool
    }

    onPointerMove(e: PointerEvent, canvasEl: HTMLCanvasElement) {
        if (this.mode === 'none') return;

        const dx = e.clientX - this.startX;
        const dy = e.clientY - this.startY;

        switch (this.mode) {
            case 'pan':
                app.panX = this.startPanX + dx;
                app.panY = this.startPanY + dy;
                break;
            case 'rotate': {
                const still = this.still!;
                const curAngle = Math.atan2(
                    e.clientY - still.screen.y,
                    e.clientX - still.screen.x,
                );
                const raw = this.startRotation - (curAngle - this.startAngle);
                app.rotation = this.snapCanvasRotation(
                    raw,
                    hasModifier(e, config.get('hotkeys.nav.rotateSnap') as string),
                );
                pin(still, canvasEl);
                break;
            }
            case 'zoom':
                // Drag down = zoom in, drag up = zoom out. Exponential scaling.
                app.zoom = this.startZoom * Math.pow(2, -dy / 150);
                pin(this.still!, canvasEl);
                break;
        }
    }

    onPointerUp() {
        this.mode = 'none';
    }

    // --- Touch gesture handling ---

    /** Active touch pointers for multi-finger gesture detection. */
    private touches = new Map<number, { x: number; y: number }>();

    /** Set when 2+ fingers are detected; stays true until all fingers lift. */
    private touchGestureOccurred = false;

    /** Unsnapped absolute rotation accumulated over a two-finger gesture.
     *  Driving `app.rotation` from this raw truth (not the snapped previous
     *  value) is what stops small in-zone deltas being swallowed by the
     *  cardinal dead-zone. Touch-only: the pointer path never touches it. */
    private rawRotation = 0;

    /** Latched while two fingers have been seen this gesture; survives a
     *  transient drop to one finger so `rawRotation` keeps accumulating. */
    private twoFingerActive = false;

    /** Whether a multi-finger touch gesture is in progress. */
    get isTouchGesture(): boolean {
        return this.touchGestureOccurred;
    }

    /**
     * Track a touch pointer down. Returns true if the touch is consumed
     * by navigation (two-finger gesture, or single-finger pan when finger
     * painting is disabled).
     */
    onTouchPointerDown(e: PointerEvent): boolean {
        this.touches.set(e.pointerId, { x: e.clientX, y: e.clientY });
        if (this.touches.size >= 2) {
            this.touchGestureOccurred = true;
            // First time we reach two fingers this gesture, seed the raw
            // rotation accumulator from the current canvas rotation. The latch
            // stays set across a transient drop to one finger, so a returning
            // finger does NOT re-seed (which would jump the canvas).
            if (!this.twoFingerActive) {
                this.rawRotation = app.rotation;
                this.twoFingerActive = true;
            }
        } else if (!(config.get('input.fingerPainting') as boolean)) {
            // Single-finger touch → navigate (pan) instead of draw
            this.touchGestureOccurred = true;
        }
        return this.touchGestureOccurred;
    }

    /**
     * Update a touch pointer position and, if two fingers are active,
     * apply the incremental pan/zoom/rotation gesture.
     */
    onTouchPointerMove(e: PointerEvent, canvasEl: HTMLCanvasElement) {
        if (!this.touches.has(e.pointerId)) return;

        if (this.touches.size < 2) {
            const prev = this.touches.get(e.pointerId)!;
            // Single-finger touch pan when finger painting is disabled
            if (this.touchGestureOccurred) {
                app.panX += e.clientX - prev.x;
                app.panY += e.clientY - prev.y;
            }
            this.touches.set(e.pointerId, { x: e.clientX, y: e.clientY });
            return;
        }

        // Snapshot previous two-finger state
        const entries = [...this.touches.entries()];
        const [id1, prev1] = entries[0];
        const [, prev2] = entries[1];
        const prevCx = (prev1.x + prev2.x) / 2;
        const prevCy = (prev1.y + prev2.y) / 2;
        const prevDist = Math.hypot(prev2.x - prev1.x, prev2.y - prev1.y);
        const prevAngle = Math.atan2(prev2.y - prev1.y, prev2.x - prev1.x);

        // Update the moved pointer
        this.touches.set(e.pointerId, { x: e.clientX, y: e.clientY });

        // Compute current two-finger state
        const cur1 = this.touches.get(id1)!;
        const cur2 = this.touches.get(entries[1][0])!;
        const curCx = (cur1.x + cur2.x) / 2;
        const curCy = (cur1.y + cur2.y) / 2;
        const curDist = Math.hypot(cur2.x - cur1.x, cur2.y - cur1.y);
        const curAngle = Math.atan2(cur2.y - cur1.y, cur2.x - cur1.x);

        // Pan, zoom and rotate all pivot on the gesture midpoint: the plane
        // point between the fingers before the move ends up between them after.
        const still = stillAt({ x: prevCx, y: prevCy }, canvasEl);
        if (prevDist > 1) {
            app.zoom = Math.max(0.01, Math.min(100, app.zoom * curDist / prevDist));
        }

        // Rotation: accumulate the angular delta on the unsnapped raw, then
        // snap for display. No Alt on touch: cardinal detent only.
        this.rawRotation -= curAngle - prevAngle;
        app.rotation = this.snapCanvasRotation(this.rawRotation, false);

        pin(still, canvasEl, { x: curCx, y: curCy });
    }

    onTouchPointerUp(e: PointerEvent) {
        this.touches.delete(e.pointerId);
        if (this.touches.size === 0) {
            this.touchGestureOccurred = false;
            this.twoFingerActive = false;
        }
    }

    // --- Wheel handling (scroll + zoom) ---

    onWheel(e: WheelEvent, canvasEl: HTMLCanvasElement) {
        e.preventDefault();

        // Normalize for different deltaMode values (lines vs pixels)
        const scale = e.deltaMode === 1 ? 16 : 1;
        const deltaX = e.deltaX * scale;
        const deltaY = e.deltaY * scale;

        if (hasModifier(e, config.get('hotkeys.nav.zoom') as string)) {
            // Zoom (Ctrl+scroll, or trackpad pinch which fires ctrlKey=true)
            const factor = Math.pow(1.001, -deltaY);
            const newZoom = Math.max(0.01, Math.min(100, app.zoom * factor));

            // Zoom centered on cursor: keep the point under the cursor fixed.
            const still = stillAt({ x: e.clientX, y: e.clientY }, canvasEl);
            app.zoom = newZoom;
            pin(still, canvasEl);
        } else {
            // Pan (two-finger scroll on trackpad, or mouse scroll wheel)
            const sens = config.number('nav.panSensitivity', 0.5);
            app.panX -= deltaX * sens;
            app.panY -= deltaY * sens;
        }
    }
}

export const nav = new NavigationState();
