import { describe, it, expect } from 'vitest';
import { Engine } from '../protocol';
import { parseLoadErrorMessage } from '../../state/loadError.svelte';

/** An {@link Engine} over a fake wasm handle whose every drained request fails
 *  with `error`, the `{ kind, message }` envelope the bridge marshals. */
function failingEngine(error: { kind: string; message: string }): Engine {
    const ids: number[] = [];
    const handle = {
        enqueue: (id: number) => ids.push(id),
        drain: () => ({ busy: false, results: ids.splice(0).map((id) => ({ id, error })) }),
    };
    return new Engine(handle as never);
}

describe('engine rejections', () => {
    it('reject with an Error carrying the engine message', async () => {
        const engine = failingEngine({ kind: 'engine_error', message: 'a save is already in flight' });

        const e = await engine.api.isDirty().catch((err: unknown) => err);

        expect(e).toBeInstanceOf(Error);
        expect((e as Error).message).toBe('a save is already in flight');
        expect(e).toMatchObject({ kind: 'engine_error', request: 'is_dirty' });
    });

    it('regression: a refused open reaches the load-error dialog as its structured payload', async () => {
        const refusal = { kind: 'containerTooNew', found: 9, supported: 1, message: 'too new' };
        const engine = failingEngine({ kind: 'engine_error', message: JSON.stringify(refusal) });

        const e = await engine.api.openDocument(new Uint8Array()).catch((err: unknown) => err);

        expect(parseLoadErrorMessage(e)).toEqual(refusal);
    });
});
