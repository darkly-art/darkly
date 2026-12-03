/**
 * Zip archives through fflate's worker-backed `zip`, the one place the app
 * hands bytes to it.
 *
 * fflate deflates every large entry in its own Web Worker, posting the entry's
 * bytes there. Posting a typed-array *view* structured-clones its entire backing
 * `ArrayBuffer`, not just the view's window, so entries sliced out of one large
 * buffer would each ship a copy of all of it: a `.darkly` save of a document
 * with 31 layers sent its 31 workers 315 MB apiece and ran out of memory. Here a
 * view is copied into a buffer of its own, which is then transferred to its
 * worker (`consume`) rather than cloned.
 */
import { zip, type AsyncZipOptions, type AsyncZippable } from 'fflate';

/** One archive entry: its bytes, or its bytes with per-entry options (e.g.
 *  `{ level: 0 }` to store already-compressed data as is). */
export type ZipEntry = Uint8Array | [Uint8Array, AsyncZipOptions];

/** Zip `entries` (archive path to entry) with `opts`, resolving with the
 *  archive bytes. An entry that already owns its whole buffer is passed through
 *  and never detached; a view into a larger buffer is copied, and the copy is
 *  transferred to its worker. */
export function zipEntries(
    entries: Record<string, ZipEntry>,
    opts: AsyncZipOptions,
): Promise<Uint8Array> {
    const data: AsyncZippable = {};
    for (const [path, entry] of Object.entries(entries)) {
        const [bytes, entryOpts] = Array.isArray(entry) ? entry : [entry, undefined];
        data[path] = ownsBuffer(bytes) ? entry : [bytes.slice(), { ...entryOpts, consume: true }];
    }
    return new Promise((resolve, reject) => {
        zip(data, opts, (err, out) => {
            if (err) reject(err);
            else resolve(out);
        });
    });
}

function ownsBuffer(bytes: Uint8Array): boolean {
    return bytes.byteOffset === 0 && bytes.byteLength === bytes.buffer.byteLength;
}
