import { describe, it, expect, vi, afterEach } from 'vitest';

// Capture what reaches fflate's worker-backed `zip`; the real one spawns Web
// Workers, which this environment lacks.
const calls: Array<{ data: Record<string, unknown>; opts: unknown }> = [];
vi.mock('fflate', async (importOriginal) => ({
    ...(await importOriginal<typeof import('fflate')>()),
    zip: vi.fn((data: Record<string, unknown>, opts: unknown, cb: (e: null, out: Uint8Array) => void) => {
        calls.push({ data, opts });
        cb(null, new Uint8Array([7]));
    }),
}));

import { zipEntries } from '../zip';

afterEach(() => {
    calls.length = 0;
});

describe('zipEntries', () => {
    it('copies a view into an owned buffer and transfers only the copy', async () => {
        const packed = new Uint8Array(100).map((_, i) => i);
        const view = packed.subarray(10, 20);

        await expect(zipEntries({ 'a.bin': view }, { level: 6 })).resolves.toEqual(new Uint8Array([7]));

        const [bytes, opts] = calls[0].data['a.bin'] as [Uint8Array, { consume?: boolean }];
        expect(bytes.buffer.byteLength).toBe(10);
        expect(bytes).toEqual(view);
        expect(opts.consume).toBe(true);
        expect(calls[0].opts).toEqual({ level: 6 });
        expect(view.byteLength).toBe(10); // the caller's view is not detached
    });

    it('passes an entry that owns its buffer through untouched', async () => {
        const own = new Uint8Array([1, 2, 3]);
        const stored: [Uint8Array, { level: 0 }] = [new Uint8Array([4]), { level: 0 }];

        await zipEntries({ own, stored }, { level: 6 });

        expect(calls[0].data.own).toBe(own);
        expect(calls[0].data.stored).toBe(stored);
    });

    it('keeps per-entry options on a copied view', async () => {
        const view = new Uint8Array(8).subarray(2, 4);

        await zipEntries({ v: [view, { level: 0 }] }, { level: 6 });

        expect((calls[0].data.v as unknown[])[1]).toEqual({ level: 0, consume: true });
    });
});
