/**
 * Save orchestration. Consumes the Rust-side `SaveBundle`, PNG-encodes
 * composite + thumbnail via the browser's native `OffscreenCanvas`
 * (off-WASM-thread), assembles the zip via `fflate`, and writes through
 * the file handle abstraction.
 *
 * Rust never writes the zip in production: keeping PNG encoders off
 * the WASM main thread matches the architectural call in
 * [`crates/darkly/src/format/zip_io.rs`]. The kitchen-sink integration
 * test exercises the equivalent path on the Rust side.
 */

import { rgbaToBlob, rgbaToCanvas } from '../lib/rgba';
import { inStage } from '../lib/errors';
import { getActiveInstance, type DarklyInstance } from '../state/app.svelte';
import { toast } from '../state/toast.svelte';
import { hasFilePicker, pickFileHandle, writeToHandle, type SaveAccept } from './fileHandle';
import { downloadBlob, sanitizeFilename } from './index';
import { exportComposite } from './exportComposite';
import { saveModal } from '../state/saveModal.svelte';
import { removeSnapshot } from './recovery';
import { sessionId } from '../state/recoverySession';
import { processRecording } from '../recording/recorder.svelte';
import { zipEntries, type ZipEntry } from './zip';

/** Why a `.darkly` save is being produced. A `'file'` save embeds the process
 *  recording; a `'snapshot'` autosave leaves it out. */
export type SavePurpose = 'file' | 'snapshot';

/** Wire shape reconstructed from the `poll_save_result` request (the engine
 *  packs it; {@link unpackSaveBundle} slices it back out). Mirrors
 *  `crates/darkly/src/format/manifest.rs::SaveBundle`. */
export interface SaveBundle {
    manifestJson: Uint8Array;
    compositeWidth: number;
    compositeHeight: number;
    compositeRgba: Uint8Array;
    blobs: Array<{ path: string; bytes: Uint8Array }>;
    /** The document revision the bundle captures, confirmed with
     *  `mark_saved` once its bytes reach the artist's file. */
    revision: number;
}

/** Packed `poll_save_result` payload: every byte blob concatenated into one
 *  `bytes` buffer, with the lengths needed to slice them back out. */
interface PackedSaveResult {
    manifestLen: number;
    compositeWidth: number;
    compositeHeight: number;
    compositeLen: number;
    blobs: Array<{ path: string; len: number }>;
    revision: number;
    bytes: Uint8Array;
}

/** Reconstruct a {@link SaveBundle} from the packed protocol result
 *  (manifest ++ composite ++ blob0 ++ blob1 ++ ... in `bytes`). */
function unpackSaveBundle(p: PackedSaveResult): SaveBundle {
    let off = 0;
    const manifestJson = p.bytes.subarray(off, off + p.manifestLen);
    off += p.manifestLen;
    const compositeRgba = p.bytes.subarray(off, off + p.compositeLen);
    off += p.compositeLen;
    const blobs = p.blobs.map((b) => {
        const bytes = p.bytes.subarray(off, off + b.len);
        off += b.len;
        return { path: b.path, bytes };
    });
    return {
        manifestJson,
        compositeWidth: p.compositeWidth,
        compositeHeight: p.compositeHeight,
        compositeRgba,
        blobs,
        revision: p.revision,
    };
}

const THUMBNAIL_MAX_DIM = 256;
const COMPOSITE_PATH = 'composite.png';
const THUMBNAIL_PATH = 'thumbnail.png';
const MANIFEST_PATH = 'manifest.json';

/** A save destination format. `.darkly` is a true document save; the image
 *  formats are behind-the-scenes exports of the current canvas composite. */
export type Format = 'darkly' | 'png' | 'jpeg' | 'webp';

/** What a {@link SaveFormat} produced: the bytes to write, and what to do once
 *  they are written. */
interface SaveOutput {
    data: Uint8Array | Blob;
    /** Post-write bookkeeping. Run only once `data` reached its destination:
     *  a `.darkly` save confirms the document saved here, never earlier. */
    commit(): Promise<void>;
}

/** One row of the save format table. Each format owns everything about
 *  itself; consumers call `produce()` and read `isDocument`, never
 *  `switch(format)` (type-owned dispatch). */
interface SaveFormat {
    /** Filename extension (no dot). */
    ext: string;
    mime: string;
    /** File-picker filter entry. */
    accept: SaveAccept;
    /** True for a real `.darkly` document save; false for an export. */
    isDocument: boolean;
    /** Produce the bytes to write for this format. */
    produce(instance: DarklyInstance): Promise<SaveOutput>;
}

/** The single source of truth for what Darkly can save/export to. */
export const SAVE_FORMATS: Record<Format, SaveFormat> = {
    darkly: {
        ext: 'darkly',
        mime: 'application/x-darkly',
        accept: { description: 'Darkly Document', accept: { 'application/x-darkly': ['.darkly'] } },
        isDocument: true,
        produce: async (i) => {
            const { bytes, revision } = await produceDarklyBytes(i, 'file');
            return { data: bytes, commit: () => commitDocumentSave(i, revision) };
        },
    },
    png: {
        ext: 'png',
        mime: 'image/png',
        accept: { description: 'PNG Image', accept: { 'image/png': ['.png'] } },
        isDocument: false,
        produce: async (i) => ({ data: await exportComposite(i, 'png'), commit: commitExport }),
    },
    jpeg: {
        ext: 'jpg',
        mime: 'image/jpeg',
        accept: { description: 'JPEG Image', accept: { 'image/jpeg': ['.jpg', '.jpeg'] } },
        isDocument: false,
        produce: async (i) => ({ data: await exportComposite(i, 'jpeg'), commit: commitExport }),
    },
    webp: {
        ext: 'webp',
        mime: 'image/webp',
        accept: { description: 'WebP Image', accept: { 'image/webp': ['.webp'] } },
        isDocument: false,
        produce: async (i) => ({ data: await exportComposite(i, 'webp'), commit: commitExport }),
    },
};

/** Format order for the native picker's "Save as type" dropdown and the
 *  fallback modal, `.darkly` first so it's the default. */
export const SAVE_FORMAT_ORDER: Format[] = ['darkly', 'png', 'jpeg', 'webp'];

/** Picker type list, in `SAVE_FORMAT_ORDER`. */
const SAVE_ACCEPTS: SaveAccept[] = SAVE_FORMAT_ORDER.map((f) => SAVE_FORMATS[f].accept);

const EXT_TO_FORMAT: Record<string, Format> = {
    darkly: 'darkly',
    png: 'png',
    jpg: 'jpeg',
    jpeg: 'jpeg',
    webp: 'webp',
};

/** Map a picker-chosen filename to a save format. Unknown or missing
 *  extensions fall back to a true `.darkly` save (the default). */
export function formatFromName(name: string): Format {
    const ext = name.slice(name.lastIndexOf('.') + 1).toLowerCase();
    return EXT_TO_FORMAT[ext] ?? 'darkly';
}

/** Shared `showSaveFilePicker` id: one id across save and export so the
 *  picker reopens in the same last-used directory. */
const PICKER_ID = 'darkly-file';

/**
 * Save the current document. One flow for `.darkly` saves and canvas exports:
 *   - Cached handle + not `forceAs` → silent re-save to the same `.darkly`.
 *   - Native picker present (Chromium) → multi-type picker; the chosen file
 *     type decides `.darkly` save vs image export; write to the handle.
 *   - No picker (Firefox/Safari) → the in-app Save modal drives the download.
 *
 * `forceAs` skips the cached handle and always prompts (Ctrl+Shift+S). The
 * returned promise resolves only once the save is fully done (including the
 * async fallback modal), so `closeGuard` can await it.
 */
export async function saveDocument({ forceAs = false }: { forceAs?: boolean } = {}): Promise<void> {
    const instance = getActiveInstance();
    if (!instance?.engine) return;

    // Silent re-save to the cached handle (Chromium, after a first Save As or
    // opening a `.darkly`).
    if (!forceAs && instance.fileHandle) {
        const handle = instance.fileHandle;
        try {
            const out = await SAVE_FORMATS.darkly.produce(instance);
            await inStage(`writing ${handle.name}`, writeToHandle(handle, out.data));
            await out.commit();
        } catch (e: unknown) {
            toast.error('Save failed', e);
        }
        return;
    }

    const suggested =
        sanitizeFilename(await instance.engine.api.documentName()) || 'darkly-document';

    // Firefox / Safari: no native picker; route to the in-app Save modal,
    // which drives produce + download and resolves when the artist is done.
    if (!hasFilePicker) {
        await saveModal.request(suggested);
        return;
    }

    // Chromium: native multi-type picker (activation required here; bytes are
    // produced *after* so the picker isn't blocked). Only the picker needs
    // transient activation; `writeToHandle` on the returned handle does not.
    try {
        const handle = await pickFileHandle(`${suggested}.darkly`, SAVE_ACCEPTS, PICKER_ID);
        if (!handle) return; // artist cancelled
        const format = formatFromName(handle.name);
        const out = await SAVE_FORMATS[format].produce(instance);
        await inStage(`writing ${handle.name}`, writeToHandle(handle, out.data));
        if (SAVE_FORMATS[format].isDocument) {
            // A true save adopts this file: cache the handle for silent Ctrl+S
            // re-saves and reflect the chosen filename in the doc name.
            instance.fileHandle = handle;
            const baseName = handle.name.replace(/\.[^./]+$/, '');
            if (baseName) instance.engine.api.setDocumentName({ name: baseName });
        }
        await out.commit();
    } catch (e: unknown) {
        toast.error('Save failed', e);
    }
}

/**
 * Produce `format` bytes for `instance` and save them via a browser download
 * (the Firefox/Safari path), shared with the fallback Save modal so the format
 * table and encode live in exactly one place.
 */
export async function saveViaDownload(
    instance: DarklyInstance,
    format: Format,
    baseName: string,
): Promise<void> {
    const fmt = SAVE_FORMATS[format];
    const { data, commit } = await fmt.produce(instance);
    const blob =
        data instanceof Blob
            ? data
            : new Blob([data as Uint8Array<ArrayBuffer>], { type: fmt.mime });
    downloadBlob(blob, `${sanitizeFilename(baseName) || 'darkly-document'}.${fmt.ext}`);
    await commit();
}

/**
 * Bookkeeping once a `.darkly` save's bytes reached the artist's file: tell the
 * document which revision is now on disk (it stays dirty if it changed since),
 * drop the crash-recovery snapshot, and toast "Saved". The snapshot goes on
 * every successful write: autosave snapshots only on its own ticks, so one kept
 * past a save would usually predate the edits made during it, and a still-dirty
 * document is captured again on the next tick.
 */
async function commitDocumentSave(instance: DarklyInstance, revision: number): Promise<void> {
    await instance.engine?.api.markSaved({ revision });
    await removeSnapshot(sessionId, instance.recoveryId).catch((e: unknown) =>
        console.warn('[save] could not remove the recovery snapshot', e),
    );
    toast.show('success', 'Saved');
}

/** Bookkeeping once an image export is written. The document stays dirty, so
 *  its recovery snapshot must survive a later crash. */
async function commitExport(): Promise<void> {
    toast.show('success', 'Exported');
}

/**
 * Drive a `.darkly` save for `instance` to completion and return the
 * assembled zip bytes with the document revision they capture, the
 * destination-agnostic core shared by file-save
 * (above) and autosave snapshots. It kicks `start_save_document` over the
 * async transport and awaits the `poll_save_result` readback, which the
 * instance's render loop drives to completion (the readback keeps that
 * loop alive even for a backgrounded tab; the Rust `poll_save_result`
 * drains the readback scheduler itself).
 *
 * Rejects if a save is already in flight on the engine
 * (`SaveError::InProgress`); autosave catches this and skips the tick so
 * a manual Ctrl+S always wins the single save slot.
 */
export async function produceDarklyBytes(
    instance: DarklyInstance,
    purpose: SavePurpose,
): Promise<{ bytes: Uint8Array; revision: number }> {
    const bundle = await inStage('reading the document from the engine', runSaveBundle(instance));
    // The process recording is embedded in real file saves only. Autosave
    // snapshots skip it: the OPFS scratch is already crash-safe on its own,
    // so re-embedding it per snapshot would be pure write amplification.
    const recording =
        purpose === 'file'
            ? await inStage('collecting the process recording', processRecording.collectZipEntries(instance))
            : [];
    return { bytes: await assembleZip(bundle, recording), revision: bundle.revision };
}

/** Kick `start_save_document` on `instance` and await the packed
 *  `poll_save_result` payload. The instance's render loop drives the poll
 *  until the bundle lands, and keeps itself alive meanwhile even for a
 *  backgrounded tab. */
async function runSaveBundle(instance: DarklyInstance): Promise<SaveBundle> {
    const engine = instance.engine;
    if (!engine) throw new Error('no engine handle');
    // Await the start: it rejects on error (a save already in flight), and
    // surfacing that is the difference between a reported failure and a
    // readback that never lands.
    await engine.api.startSaveDocument();
    return unpackSaveBundle(await instance.awaitReadback('save', () => engine.api.pollSaveResult()));
}

/** Build the .darkly zip bytes from a SaveBundle, plus any embedded
 *  process-recording entries (already-compressed video, stored raw). */
async function assembleZip(
    bundle: SaveBundle,
    recording: Array<{ path: string; bytes: Uint8Array }> = [],
): Promise<Uint8Array> {
    const { compositeRgba, compositeWidth, compositeHeight } = bundle;
    const composite = await inStage(
        'encoding the composite',
        encodeRgbaPng(compositeRgba, compositeWidth, compositeHeight),
    );
    const thumbnail = await inStage(
        'encoding the thumbnail',
        encodeThumbnailPng(compositeRgba, compositeWidth, compositeHeight),
    );

    const entries: Record<string, ZipEntry> = {
        [MANIFEST_PATH]: bundle.manifestJson,
        [COMPOSITE_PATH]: composite,
        [THUMBNAIL_PATH]: thumbnail,
    };
    for (const blob of bundle.blobs) {
        entries[blob.path] = blob.bytes;
    }
    for (const entry of recording) {
        // Encoded video doesn't deflate, so don't burn CPU trying.
        entries[entry.path] = entry.path.endsWith('.bin')
            ? [entry.bytes, { level: 0 }]
            : entry.bytes;
    }

    return inStage('compressing the archive', zipEntries(entries, { level: 6 }));
}

/** PNG-encode RGBA8 bytes for the zip's internal `composite.png`, sharing the
 *  same `OffscreenCanvas` encode core as `export-image` (`rgbaToBlob`). */
async function encodeRgbaPng(
    rgba: Uint8Array,
    width: number,
    height: number,
): Promise<Uint8Array> {
    const blob = await rgbaToBlob(rgba, width, height, 'image/png');
    return new Uint8Array(await blob.arrayBuffer());
}

/** Downsample the composite to a ≤256px thumbnail and PNG-encode.
 *  Aspect-preserving: fits within a 256×256 square, never stretches. */
async function encodeThumbnailPng(
    rgba: Uint8Array,
    width: number,
    height: number,
): Promise<Uint8Array> {
    const scale = Math.min(1, THUMBNAIL_MAX_DIM / Math.max(width, height));
    const thumbW = Math.max(1, Math.round(width * scale));
    const thumbH = Math.max(1, Math.round(height * scale));

    const src = rgbaToCanvas(rgba, width, height);

    const dst = new OffscreenCanvas(thumbW, thumbH);
    const dstCtx = dst.getContext('2d');
    if (!dstCtx) throw new Error('2d context unavailable');
    dstCtx.imageSmoothingEnabled = true;
    dstCtx.imageSmoothingQuality = 'high';
    dstCtx.drawImage(src, 0, 0, thumbW, thumbH);

    const blob = await dst.convertToBlob({ type: 'image/png' });
    return new Uint8Array(await blob.arrayBuffer());
}
