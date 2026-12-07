import { describe, it, expect, vi } from 'vitest';
import type { TouchContact, TouchState } from './phone';

// The real Extension class lives in the WASM module; a plain stand-in keeps these tests WASM-free.
vi.mock('../../../crates/ironrdp-web/pkg/ironrdp_web', () => ({
    Extension: class {
        constructor(
            public ident: string,
            public value: unknown,
        ) {}
    },
}));

const phone = await import('./phone');

function parts(extension: unknown): { ident: string; value: unknown } {
    return extension as { ident: string; value: unknown };
}

function finger(id: number, state: TouchState = 'down'): TouchContact {
    return { id, x: 10, y: 20, state };
}

describe('phone extensions', () => {
    it('phoneSession turns the phone on', () => {
        expect(parts(phone.phoneSession())).toEqual({ ident: 'phone', value: true });
    });

    it('phoneMessageCallback carries the function and refuses anything else', () => {
        const callback = vi.fn();
        expect(parts(phone.phoneMessageCallback(callback))).toEqual({
            ident: 'phone_message_callback',
            value: callback,
        });
        expect(() => phone.phoneMessageCallback('nope' as unknown as () => void)).toThrow(/function/);
    });

    it('touchFrame sends every contact with rounded coordinates', () => {
        expect(
            parts(
                phone.touchFrame([
                    { id: 0, x: 100.4, y: 199.6, state: 'down' },
                    { id: 1, x: -3, y: 1599, state: 'move' },
                    { id: 2, x: 0, y: 0, state: 'up' },
                    { id: 3, x: 5, y: 5, state: 'cancel' },
                ]),
            ),
        ).toEqual({
            ident: 'touch_frame',
            value: [
                { id: 0, x: 100, y: 200, state: 'down' },
                { id: 1, x: -3, y: 1599, state: 'move' },
                { id: 2, x: 0, y: 0, state: 'up' },
                { id: 3, x: 5, y: 5, state: 'cancel' },
            ],
        });
    });

    it('touchFrame refuses invalid frames', () => {
        expect(() => phone.touchFrame([])).toThrow(/1 to 10 contacts/);
        const eleven = Array.from({ length: 11 }, (_, id) => finger(id));
        expect(() => phone.touchFrame(eleven)).toThrow(/1 to 10 contacts/);
        expect(() => phone.touchFrame([finger(256)])).toThrow(/contact id/);
        expect(() => phone.touchFrame([finger(-1)])).toThrow(/contact id/);
        expect(() => phone.touchFrame([finger(1.5)])).toThrow(/contact id/);
        expect(() => phone.touchFrame([finger(4), finger(4, 'move')])).toThrow(/twice/);
        expect(() => phone.touchFrame([finger(0, 'hover' as TouchState)])).toThrow(/touch state/);
        expect(() => phone.touchFrame([{ id: 0, x: Number.NaN, y: 0, state: 'down' }])).toThrow(/x/);
        expect(() => phone.touchFrame([{ id: 0, x: 0, y: 40000, state: 'down' }])).toThrow(/y/);
        expect(() => phone.touchFrame('nope' as unknown as TouchContact[])).toThrow(/contacts/);
    });

    it('phoneSend carries the bytes as they are', () => {
        const bytes = new Uint8Array([3, 0, 0, 0, 123, 125, 0]);
        expect(parts(phone.phoneSend(bytes))).toEqual({ ident: 'phone_send', value: bytes });
        expect(parts(phone.phoneSend(new Uint8Array(phone.MAX_PHONE_MESSAGE_SIZE))).ident).toBe('phone_send');
    });

    it('phoneSend refuses empty, oversized and non-byte payloads', () => {
        expect(() => phone.phoneSend(new Uint8Array())).toThrow(/Uint8Array/);
        expect(() => phone.phoneSend(new Uint8Array(phone.MAX_PHONE_MESSAGE_SIZE + 1))).toThrow(/Uint8Array/);
        expect(() => phone.phoneSend([1, 2] as unknown as Uint8Array)).toThrow(/Uint8Array/);
    });
});
