import { describe, it, expect, beforeEach, vi } from 'vitest';
import { toast } from '../toast.svelte';

describe('toast', () => {
    beforeEach(() => {
        for (const t of [...toast.toasts]) toast.dismiss(t.id);
    });

    it('collapses a repeated message instead of stacking it', () => {
        toast.show('warning', 'cannot paint here');
        toast.show('warning', 'cannot paint here');
        toast.show('warning', 'cannot paint here');

        expect(toast.toasts.map((t) => t.message)).toEqual(['cannot paint here']);
    });

    it('keeps distinct messages side by side', () => {
        toast.show('warning', 'cannot paint here');
        toast.show('warning', 'layer is locked');
        toast.show('error', 'cannot paint here');

        expect(toast.toasts).toHaveLength(3);
    });

    it('logs every error toast, with its cause when given, and nothing else', () => {
        const logged = vi.spyOn(console, 'error').mockImplementation(() => {});
        const cause = new Error('disk full');

        toast.show('error', 'Unsupported file type');
        toast.error('Save failed', cause);
        toast.show('success', 'Saved');
        toast.show('warning', 'careful');

        expect(logged.mock.calls).toEqual([
            ['[toast]', 'Unsupported file type'],
            ['[toast]', 'Save failed: disk full', cause],
        ]);
        expect(toast.toasts.map((t) => t.message)).toContain('Save failed: disk full');
        logged.mockRestore();
    });
});
