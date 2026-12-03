/**
 * Turning a caught value into words an artist can read, without losing the
 * detail a developer needs.
 *
 * A failure that crosses several layers (an engine readback, a PNG encode, a
 * compression worker, a file write) is most useful as "which step failed" plus
 * "what went wrong there". {@link inStage} records the first as an `Error` whose
 * `cause` is the original failure, stack intact; {@link errorMessage} reads the
 * whole chain back out as one line.
 */

/** One line describing `e`: an `Error`'s message followed by its `cause`
 *  chain, joined with `": "`. A non-Error object is shown as JSON, anything
 *  else as a string. */
export function errorMessage(e: unknown): string {
    const parts: string[] = [];
    const seen = new Set<unknown>();
    let cur: unknown = e;
    while (cur !== undefined && !seen.has(cur)) {
        seen.add(cur);
        if (cur instanceof Error) {
            if (cur.message) parts.push(cur.message);
            cur = cur.cause;
        } else {
            parts.push(describe(cur));
            break;
        }
    }
    return parts.join(': ') || 'unknown error';
}

function describe(value: unknown): string {
    if (value !== null && typeof value === 'object') {
        try {
            return JSON.stringify(value);
        } catch {
            // Cyclic or otherwise unserializable: fall back to the tag.
        }
    }
    return String(value);
}

/** Await `work`, rethrowing any failure as an `Error` naming `stage` (for
 *  example `'compressing the archive'`) with the original failure as its
 *  `cause`. */
export async function inStage<T>(stage: string, work: Promise<T>): Promise<T> {
    try {
        return await work;
    } catch (e) {
        throw new Error(stage, { cause: e });
    }
}
