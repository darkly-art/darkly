import { describe, it, expect } from 'vitest';
import { errorMessage, inStage } from '../errors';

describe('errorMessage', () => {
    it('reads an Error and its cause chain as one line', () => {
        const root = new Error('disk full');
        const e = new Error('writing doc.darkly', { cause: root });
        expect(errorMessage(root)).toBe('disk full');
        expect(errorMessage(new Error('Save failed', { cause: e }))).toBe(
            'Save failed: writing doc.darkly: disk full',
        );
    });

    it('shows a non-Error cause as JSON, and anything else as a string', () => {
        expect(errorMessage(new Error('stage', { cause: { kind: 'x' } }))).toBe('stage: {"kind":"x"}');
        expect(errorMessage('plain')).toBe('plain');
        expect(errorMessage(null)).toBe('null');
    });

    it('survives a cyclic object and a cyclic cause chain', () => {
        const cyclic: Record<string, unknown> = {};
        cyclic.self = cyclic;
        expect(errorMessage(cyclic)).toBe('[object Object]');

        const a = new Error('a');
        const b = new Error('b', { cause: a });
        a.cause = b;
        expect(errorMessage(b)).toBe('b: a');
    });
});

describe('inStage', () => {
    it('passes a value through', async () => {
        await expect(inStage('stage', Promise.resolve(3))).resolves.toBe(3);
    });

    it('names the stage and keeps the original failure as the cause', async () => {
        const root = new Error('boom');
        const e = await inStage('compressing the archive', Promise.reject(root)).catch((x: unknown) => x);
        expect(e).toBeInstanceOf(Error);
        expect((e as Error).message).toBe('compressing the archive');
        expect((e as Error).cause).toBe(root);
    });
});
