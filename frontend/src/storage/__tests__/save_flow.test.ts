import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

// jsdom isn't available in this project, so we stub the few browser globals the
// save flow touches (`showSaveFilePicker`) and mock the modules that reach for
// the GPU / OPFS (`exportComposite`, `downloadBlob`, recovery). That's enough
// to pin the behaviour that matters, including the regression that Firefox
// (no File System Access API) can now save at all.

vi.mock('../../lib/rgba', () => ({
    rgbaToBlob: vi.fn(),
    rgbaToCanvas: vi.fn(() => ({ convertToBlob: vi.fn() })),
}));
vi.mock('../exportComposite', () => ({
    exportComposite: vi.fn(),
}));
vi.mock('../recovery', () => ({
    removeSnapshot: vi.fn(async () => {}),
}));
vi.mock('../index', async (importOriginal) => ({
    ...(await importOriginal<typeof import('../index')>()),
    downloadBlob: vi.fn(),
}));
vi.mock('../../recording/recorder.svelte', () => ({
    processRecording: { collectZipEntries: vi.fn(async () => []) },
}));
// Capture what reaches fflate's worker-backed `zip` and answer with a dummy
// archive; the real `zip` spawns Web Workers, which this environment lacks.
const zipCalls: Array<Record<string, unknown>> = [];
vi.mock('fflate', async (importOriginal) => ({
    ...(await importOriginal<typeof import('fflate')>()),
    zip: vi.fn((data: Record<string, unknown>, _opts: unknown, cb: (e: null, out: Uint8Array) => void) => {
        zipCalls.push(data);
        cb(null, new Uint8Array([0x50, 0x4b]));
    }),
}));

import {
    formatFromName,
    saveViaDownload,
    saveDocument,
    produceDarklyBytes,
    type Format,
} from '../saveDocument';
import { pickFileHandle, writeToHandle, hasFilePicker, type SaveAccept } from '../fileHandle';
import { exportComposite } from '../exportComposite';
import { downloadBlob } from '../index';
import { removeSnapshot } from '../recovery';
import { rgbaToBlob } from '../../lib/rgba';
import { withApi } from '../../engine/testApi';
import { toast } from '../../state/toast.svelte';
import { saveModal } from '../../state/saveModal.svelte';
import { setActiveInstance } from '../../state/app.svelte';

afterEach(() => {
    vi.clearAllMocks();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    setActiveInstance(null);
    zipCalls.length = 0;
    for (const t of [...toast.toasts]) toast.dismiss(t.id);
});

/** A `poll_save_result` payload packed the way the engine packs it: manifest,
 *  composite RGBA and every blob concatenated into one buffer. */
function packedSaveResult(blobs: Array<{ path: string; bytes: Uint8Array }>, revision = 7) {
    const manifest = new TextEncoder().encode('{"format":"darkly"}');
    const composite = new Uint8Array(2 * 2 * 4).fill(9);
    const parts = [manifest, composite, ...blobs.map((b) => b.bytes)];
    const bytes = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
    let off = 0;
    for (const p of parts) {
        bytes.set(p, off);
        off += p.length;
    }
    return {
        manifestLen: manifest.length,
        compositeWidth: 2,
        compositeHeight: 2,
        compositeLen: composite.length,
        blobs: blobs.map((b) => ({ path: b.path, len: b.bytes.length })),
        revision,
        bytes,
    };
}

/** A tab whose engine answers a save with `result`, driving the readback
 *  immediately instead of from a frame loop. */
function savingInstance(result: ReturnType<typeof packedSaveResult>, extra: object = {}) {
    const send = vi.fn(async (kind: string) => (kind === 'poll_save_result' ? result : null));
    const engine = withApi({ send });
    return {
        send,
        instance: {
            engine,
            recoveryId: 'rec',
            fileHandle: null,
            awaitReadback: (_slot: string, poll: () => Promise<unknown>) => poll(),
            ...extra,
        },
    };
}

/** Stand-ins for the browser image encoders the zip's PNG entries need. */
function stubImageEncoders() {
    vi.mocked(rgbaToBlob).mockResolvedValue(new Blob([new Uint8Array([1])]));
    vi.stubGlobal(
        'OffscreenCanvas',
        class {
            getContext() {
                return { drawImage() {} };
            }
            async convertToBlob() {
                return new Blob([new Uint8Array([2])]);
            }
        },
    );
}

describe('regression: zip entries own exactly their bytes', () => {
    it('no entry handed to fflate is a view into the packed save buffer', async () => {
        // Structured clone ships a view's whole backing buffer, so a view into
        // the packed bundle sent every compression worker a copy of the entire
        // save (31 x 315 MB for the reported document).
        stubImageEncoders();
        const blobs = [
            { path: 'layers/1.pixels', bytes: new Uint8Array(200_000).fill(1) },
            { path: 'layers/2.pixels', bytes: new Uint8Array(1000).fill(2) },
            { path: 'selection.pixels', bytes: new Uint8Array(300_000).fill(3) },
        ];
        const { instance } = savingInstance(packedSaveResult(blobs));

        await produceDarklyBytes(instance as never, 'snapshot');

        expect(zipCalls).toHaveLength(1);
        const entries = zipCalls[0];
        for (const { path, bytes } of blobs) {
            const v = entries[path];
            const entry = (Array.isArray(v) ? v[0] : v) as Uint8Array;
            expect(entry.buffer.byteLength, path).toBe(entry.byteLength);
            expect(entry, path).toEqual(bytes);
        }
        const manifest = entries['manifest.json'] as Uint8Array | [Uint8Array, object];
        const m = Array.isArray(manifest) ? manifest[0] : manifest;
        expect(m.buffer.byteLength).toBe(m.byteLength);
    });
});

describe('regression: a .darkly save is confirmed only once the file is written', () => {
    function cachedHandle(write: () => Promise<void>) {
        return {
            name: 'doc.darkly',
            createWritable: vi.fn(async () => ({ write: vi.fn(write), close: vi.fn(async () => {}) })),
        };
    }

    it('a failed write is logged with its cause, toasts its stage, and never marks the document saved', async () => {
        stubImageEncoders();
        const diskFull = new Error('disk full');
        const { instance, send } = savingInstance(packedSaveResult([]), {
            fileHandle: cachedHandle(async () => {
                throw diskFull;
            }),
        });
        setActiveInstance(instance as never);
        const logged = vi.spyOn(console, 'error').mockImplementation(() => {});

        await saveDocument();

        expect(send).not.toHaveBeenCalledWith('mark_saved', expect.anything());
        expect(removeSnapshot).not.toHaveBeenCalled();
        const causes = logged.mock.calls.flat().filter((a): a is Error => a instanceof Error);
        expect(causes.some((e) => e.cause === diskFull)).toBe(true);
        expect(toast.toasts.map((t) => t.message)).toContain('Save failed: writing doc.darkly: disk full');
    });

    it('a successful write marks the captured revision saved, after the write', async () => {
        stubImageEncoders();
        const order: string[] = [];
        const { instance, send } = savingInstance(packedSaveResult([], 7), {
            fileHandle: cachedHandle(async () => {
                order.push('write');
            }),
        });
        send.mockImplementation(async (kind: string) => {
            if (kind === 'mark_saved') order.push('mark_saved');
            return kind === 'poll_save_result' ? packedSaveResult([], 7) : null;
        });
        setActiveInstance(instance as never);

        await saveDocument();

        expect(send).toHaveBeenCalledWith('mark_saved', { revision: 7 });
        expect(order).toEqual(['write', 'mark_saved']);
        expect(removeSnapshot).toHaveBeenCalledOnce();
    });
});

describe('formatFromName', () => {
    it('maps known extensions to formats, unknown/missing → darkly', () => {
        expect(formatFromName('a.darkly')).toBe('darkly');
        expect(formatFromName('a.png')).toBe('png');
        expect(formatFromName('photo.JPG')).toBe('jpeg');
        expect(formatFromName('photo.jpeg')).toBe('jpeg');
        expect(formatFromName('a.webp')).toBe('webp');
        // Unknown or extensionless names fall back to a true `.darkly` save.
        expect(formatFromName('a.weird')).toBe('darkly');
        expect(formatFromName('noext')).toBe('darkly');
    });
});

describe('pickFileHandle', () => {
    const accept: SaveAccept = {
        description: 'Darkly Document',
        accept: { 'application/x-darkly': ['.darkly'] },
    };

    it('passes suggestedName / types / id to showSaveFilePicker and returns the handle', async () => {
        const handle = { name: 'doc.darkly' };
        const picker = vi.fn(async () => handle);
        vi.stubGlobal('showSaveFilePicker', picker);

        const result = await pickFileHandle('doc.darkly', [accept], 'darkly-file');

        expect(result).toBe(handle);
        expect(picker).toHaveBeenCalledWith({
            suggestedName: 'doc.darkly',
            types: [accept],
            id: 'darkly-file',
        });
    });

    it('returns null when the artist cancels (AbortError)', async () => {
        vi.stubGlobal(
            'showSaveFilePicker',
            vi.fn(async () => {
                throw Object.assign(new Error('cancelled'), { name: 'AbortError' });
            }),
        );
        expect(await pickFileHandle('doc.darkly', [accept], 'darkly-file')).toBeNull();
    });

    it('rethrows non-abort errors', async () => {
        vi.stubGlobal(
            'showSaveFilePicker',
            vi.fn(async () => {
                throw new Error('permission denied');
            }),
        );
        await expect(pickFileHandle('doc.darkly', [accept], 'darkly-file')).rejects.toThrow(
            'permission denied',
        );
    });
});

describe('writeToHandle', () => {
    function fakeHandle() {
        const write = vi.fn(async () => {});
        const close = vi.fn(async () => {});
        return {
            handle: { createWritable: vi.fn(async () => ({ write, close })) } as unknown as FileSystemFileHandle,
            write,
            close,
        };
    }

    it('writes Uint8Array bytes then closes', async () => {
        const { handle, write, close } = fakeHandle();
        const bytes = new Uint8Array([1, 2, 3]);
        await writeToHandle(handle, bytes);
        expect(write).toHaveBeenCalledWith(bytes);
        expect(close).toHaveBeenCalledOnce();
    });

    it('writes a Blob unchanged then closes', async () => {
        const { handle, write, close } = fakeHandle();
        const blob = new Blob([new Uint8Array([9])]);
        await writeToHandle(handle, blob);
        expect(write).toHaveBeenCalledWith(blob);
        expect(close).toHaveBeenCalledOnce();
    });
});

describe('saveViaDownload (Firefox/Safari download path)', () => {
    it('produces bytes, hands a correctly-named Blob to downloadBlob', async () => {
        const fakeBlob = new Blob([new Uint8Array([1, 2, 3])], { type: 'image/png' });
        vi.mocked(exportComposite).mockResolvedValue(fakeBlob);

        await saveViaDownload({} as never, 'png', 'My Pic');

        expect(downloadBlob).toHaveBeenCalledTimes(1);
        const [blob, name] = vi.mocked(downloadBlob).mock.calls[0];
        expect(name).toBe('My Pic.png');
        expect(blob).toBe(fakeBlob);
    });

    it('an image export does NOT drop the recovery snapshot (doc stays dirty)', async () => {
        vi.mocked(exportComposite).mockResolvedValue(new Blob([new Uint8Array([1])]));
        await saveViaDownload({} as never, 'webp', 'pic');
        expect(removeSnapshot).not.toHaveBeenCalled();
    });
});

describe('regression: save works without the File System Access API', () => {
    it('hasFilePicker is false in this (Firefox-like) environment', () => {
        // The node test env has no `showSaveFilePicker`: exactly Firefox/Safari.
        expect(hasFilePicker).toBe(false);
    });

    it('Ctrl+S routes to the download Save modal instead of dead-ending', async () => {
        // Pre-fix, `saveDocument` hit `if (!canSave) { toast error; return }` and
        // produced nothing. Now it must open the download-backed Save modal.
        const instance = {
            engine: { api: { documentName: async () => 'MyDoc' } },
            fileHandle: null,
        };
        setActiveInstance(instance as never);
        expect(saveModal.open).toBe(false);

        const pending = saveDocument({ forceAs: false });
        await vi.waitFor(() => expect(saveModal.open).toBe(true));
        expect(saveModal.suggestedName).toBe('MyDoc');

        // Resolve the awaited modal so the flow (and this test) completes.
        saveModal.finish();
        await pending;
        expect(saveModal.open).toBe(false);
    });
});
