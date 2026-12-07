/**
 * Phone sessions: multitouch over MS-RDPEI and the `AKTPHONE` dynamic channel to the phone daemon.
 *
 * `phoneSession()` and `phoneMessageCallback()` are builder extensions (`configBuilder().withExtension()`);
 * `touchFrame()` and `phoneSend()` are session extensions (`invokeExtension()`), which throw when the session is
 * not a phone session. Both return `true` once the frame or message is queued, and `false` when their channel is
 * not open yet (nothing is sent): touch waits for the server's RDPEI handshake, `phoneSend()` for `AKTPHONE`.
 * Coordinates are desktop pixels, the same space as `renderCanvas()`.
 *
 * `AKTPHONE` carries whole messages: each `phoneSend()` payload reaches the phone as one message, and each message
 * the phone sends reaches the `phoneMessageCallback()` callback as one `Uint8Array` (the DVC layer fragments and
 * reassembles). This package never looks inside a message. The phone daemon and the host share this format:
 *
 * - bytes 0..4: header length `H`, unsigned 32-bit little-endian, 2 to 65536;
 * - bytes 4..4+H: the header, a UTF-8 JSON object whose `type` string names the message;
 * - bytes 4+H..: the body, raw bytes (empty unless the type carries data, such as an APK chunk).
 *
 * A whole message is at most `MAX_PHONE_MESSAGE_SIZE` bytes.
 */

import { Extension } from '../../../crates/ironrdp-web/pkg/ironrdp_web';

export type TouchState = 'down' | 'move' | 'up' | 'cancel';

export interface TouchContact {
    /** The finger, 0 to 255; one contact per id in a frame. A finger keeps its id from `down` to `up`/`cancel`. */
    id: number;
    /** Rounded to the nearest desktop pixel; signed 16-bit after rounding. */
    x: number;
    y: number;
    state: TouchState;
}

/** Contacts in one touch frame. */
export const MAX_TOUCH_CONTACTS = 10;

/** Largest `phoneSend()` payload, in bytes. */
export const MAX_PHONE_MESSAGE_SIZE = 1024 * 1024;

const TOUCH_STATES: readonly TouchState[] = ['down', 'move', 'up', 'cancel'];
const MAX_CONTACT_ID = 255;
const I16_MIN = -32768;
const I16_MAX = 32767;

function fail(message: string): never {
    throw new Error(message);
}

function coordinate(name: string, value: unknown): number {
    if (typeof value !== 'number' || !Number.isFinite(value)) {
        fail(`${name} must be a finite number`);
    }
    const rounded = Math.round(value);
    if (rounded < I16_MIN || rounded > I16_MAX) {
        fail(`${name} must round to an integer in ${I16_MIN}..${I16_MAX}`);
    }
    return rounded;
}

// --- Builder extensions ---

/** Makes the session a phone session: RDPEI touch input and the `AKTPHONE` channel. */
export function phoneSession(): Extension {
    return new Extension('phone', true);
}

/** Receives every `AKTPHONE` message the phone sends, one call per message, after the session loop ran. */
export function phoneMessageCallback(callback: (message: Uint8Array) => void): Extension {
    if (typeof callback !== 'function') {
        fail('phoneMessageCallback must be a function');
    }
    return new Extension('phone_message_callback', callback as unknown);
}

// --- Session operations (invokeExtension) ---

/** Sends one touch frame: 1 to `MAX_TOUCH_CONTACTS` contacts, each finger once. */
export function touchFrame(contacts: TouchContact[]): Extension {
    if (!Array.isArray(contacts) || contacts.length === 0 || contacts.length > MAX_TOUCH_CONTACTS) {
        fail(`a touch frame holds 1 to ${MAX_TOUCH_CONTACTS} contacts`);
    }
    const seen = new Set<number>();
    const payload = contacts.map((contact) => {
        const { id, state } = contact;
        if (typeof id !== 'number' || !Number.isInteger(id) || id < 0 || id > MAX_CONTACT_ID) {
            fail(`contact id must be an integer in 0..${MAX_CONTACT_ID}`);
        }
        if (seen.has(id)) {
            fail(`contact id ${id} appears twice in one touch frame`);
        }
        seen.add(id);
        if (!TOUCH_STATES.includes(state)) {
            fail(`unknown touch state: ${String(state)}`);
        }
        return { id, x: coordinate('x', contact.x), y: coordinate('y', contact.y), state };
    });
    return new Extension('touch_frame', payload);
}

/** Sends one `AKTPHONE` message of 1 to `MAX_PHONE_MESSAGE_SIZE` bytes. */
export function phoneSend(bytes: Uint8Array): Extension {
    if (!(bytes instanceof Uint8Array) || bytes.length === 0 || bytes.length > MAX_PHONE_MESSAGE_SIZE) {
        fail(`a phone message is a Uint8Array of 1 to ${MAX_PHONE_MESSAGE_SIZE} bytes`);
    }
    return new Extension('phone_send', bytes);
}
