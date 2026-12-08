/**
 * How the pool stores a page it is not holding decoded: an encoding that
 * makes neighbouring cycles look alike, then deflate over the whole page.
 *
 * Pipeline pages. Each stage's slots, one per cycle, are written as the
 * zigzag varint of their difference from the slot the same stage held the
 * cycle before (0 before the first). A stage mostly stalls (0) or moves to
 * the next instruction (+1), so the stream is mostly one or two byte values,
 * which deflate shrinks to almost nothing.
 *
 * Register pages. Every register's change list starts at the page's first
 * cycle with the value it held then: those values are the snapshot. The
 * changes after it, across all registers in cycle order, are written as three
 * columns: the cycle gaps between changes, the register indices, and each
 * value as the zigzag varint of its difference from that register's previous
 * value. Most changes are small steps (+4 for pointers, +1 for counters), so
 * the value column deflates as well as the other two.
 */
import type { RegistersPage } from "../types.ts";
import type { Page, PageKind } from "./protocol.ts";

/** Grows as bytes are written to it. */
class Writer {
    private bytes = new Uint8Array(256);
    private length = 0;

    private reserve(n: number) {
        if (this.length + n <= this.bytes.length) return;
        let size = this.bytes.length * 2;
        while (size < this.length + n) size *= 2;
        const grown = new Uint8Array(size);
        grown.set(this.bytes.subarray(0, this.length));
        this.bytes = grown;
    }

    /** An unsigned LEB128 varint of a 32-bit value. */
    varint(value: number) {
        this.reserve(5);
        let v = value >>> 0;
        while (v >= 0x80) {
            this.bytes[this.length++] = (v & 0x7f) | 0x80;
            v >>>= 7;
        }
        this.bytes[this.length++] = v;
    }

    /** A signed 32-bit value as a zigzag varint, so small magnitudes of
     *  either sign take one byte. */
    zigzag(value: number) {
        this.varint(((value << 1) ^ (value >> 31)) >>> 0);
    }

    u32(value: number) {
        this.reserve(4);
        const v = value >>> 0;
        this.bytes[this.length++] = v & 0xff;
        this.bytes[this.length++] = (v >>> 8) & 0xff;
        this.bytes[this.length++] = (v >>> 16) & 0xff;
        this.bytes[this.length++] = v >>> 24;
    }

    finish(): Uint8Array {
        return this.bytes.slice(0, this.length);
    }
}

class Reader {
    private offset = 0;
    private readonly bytes: Uint8Array;

    constructor(bytes: Uint8Array) {
        this.bytes = bytes;
    }

    private byte(): number {
        if (this.offset >= this.bytes.length) throw new Error("page data ends early");
        return this.bytes[this.offset++];
    }

    varint(): number {
        let value = 0;
        for (let shift = 0; shift < 35; shift += 7) {
            const b = this.byte();
            value += (b & 0x7f) * 2 ** shift;
            if (b < 0x80) return value >>> 0;
        }
        throw new Error("varint too long in page data");
    }

    zigzag(): number {
        const z = this.varint();
        return (z >>> 1) ^ -(z & 1);
    }

    u32(): number {
        const b = [this.byte(), this.byte(), this.byte(), this.byte()];
        return (b[0] | (b[1] << 8) | (b[2] << 16) | (b[3] << 24)) >>> 0;
    }

    /** Fails unless every byte was read, which catches a wrong format. */
    end() {
        if (this.offset !== this.bytes.length) {
            throw new Error(`${this.bytes.length - this.offset} bytes left over in page data`);
        }
    }
}

/** One array per stage, one slot per cycle of the page. */
export function encodePipeline(stages: Uint32Array[]): Uint8Array {
    const out = new Writer();
    const cycles = stages[0]?.length ?? 0;
    out.varint(stages.length);
    out.varint(cycles);
    for (const slots of stages) {
        if (slots.length !== cycles) throw new Error("pipeline stages differ in length");
        let previous = 0;
        for (let c = 0; c < cycles; c++) {
            out.zigzag((slots[c] - previous) | 0);
            previous = slots[c];
        }
    }
    return out.finish();
}

export function decodePipeline(bytes: Uint8Array): Uint32Array[] {
    const input = new Reader(bytes);
    const count = input.varint();
    const cycles = input.varint();
    const stages: Uint32Array[] = [];
    for (let s = 0; s < count; s++) {
        const slots = new Uint32Array(cycles);
        let previous = 0;
        for (let c = 0; c < cycles; c++) {
            previous = (previous + input.zigzag()) >>> 0;
            slots[c] = previous;
        }
        stages.push(slots);
    }
    input.end();
    return stages;
}

/**
 * A register page. Each register's change list must start at the page's
 * first cycle, as the simulator writes them; a register with no entries at
 * all comes back as holding 0 from the first cycle, which reads the same.
 */
export function encodeRegisters(page: RegistersPage): Uint8Array {
    const registers = page.changeCycles.length;
    let start = Infinity;
    for (const at of page.changeCycles) if (at.length > 0) start = Math.min(start, at[0]);
    if (start === Infinity) start = 0;

    // Every change after each register's first entry, in cycle order and, in
    // one cycle, register order.
    const changes: { cycle: number; reg: number; value: number }[] = [];
    for (let reg = 0; reg < registers; reg++) {
        const at = page.changeCycles[reg];
        const values = page.values[reg];
        if (at.length !== values.length) throw new Error(`register ${reg}: cycles and values differ in length`);
        if (at.length > 0 && at[0] !== start) {
            throw new Error(`register ${reg} starts at cycle ${at[0]}, not the page's first, ${start}`);
        }
        for (let i = 1; i < at.length; i++) changes.push({ cycle: at[i], reg, value: values[i] });
    }
    changes.sort((a, b) => a.cycle - b.cycle || a.reg - b.reg);

    const out = new Writer();
    out.varint(start);
    out.varint(registers);
    out.varint(changes.length);
    const last = new Uint32Array(registers);
    for (let reg = 0; reg < registers; reg++) {
        last[reg] = page.values[reg][0] ?? 0;
        out.u32(last[reg]);
    }
    let cycle = start;
    for (const change of changes) {
        out.varint(change.cycle - cycle);
        cycle = change.cycle;
    }
    for (const change of changes) out.varint(change.reg);
    for (const change of changes) {
        out.zigzag((change.value - last[change.reg]) | 0);
        last[change.reg] = change.value;
    }
    return out.finish();
}

export function decodeRegisters(bytes: Uint8Array): RegistersPage {
    const input = new Reader(bytes);
    const start = input.varint();
    const registers = input.varint();
    const count = input.varint();

    const last = new Uint32Array(registers);
    for (let reg = 0; reg < registers; reg++) last[reg] = input.u32();
    const cycles = new Uint32Array(count);
    let cycle = start;
    for (let i = 0; i < count; i++) {
        cycle += input.varint();
        cycles[i] = cycle;
    }
    const regs = new Uint32Array(count);
    const perRegister = new Uint32Array(registers);
    for (let i = 0; i < count; i++) {
        const reg = input.varint();
        if (reg >= registers) throw new Error(`register ${reg} out of range in page data`);
        regs[i] = reg;
        perRegister[reg] += 1;
    }

    // Each list holds its snapshot, then its changes.
    const changeCycles = Array.from({ length: registers }, (_, r) => new Uint32Array(perRegister[r] + 1));
    const values = Array.from({ length: registers }, (_, r) => new Uint32Array(perRegister[r] + 1));
    const filled = new Uint32Array(registers).fill(1);
    for (let reg = 0; reg < registers; reg++) {
        changeCycles[reg][0] = start;
        values[reg][0] = last[reg];
    }
    for (let i = 0; i < count; i++) {
        const reg = regs[i];
        last[reg] = (last[reg] + input.zigzag()) >>> 0;
        const at = filled[reg]++;
        changeCycles[reg][at] = cycles[i];
        values[reg][at] = last[reg];
    }
    input.end();
    return { changeCycles, values };
}

/** `bytes` through a (de)compression stream. */
async function pipe(
    bytes: Uint8Array,
    stream: CompressionStream | DecompressionStream,
): Promise<Uint8Array> {
    const writer = stream.writable.getWriter();
    // Written while the output is read, not before: with nobody reading, a
    // write larger than the stream buffers never finishes.
    const [, out] = await Promise.all([
        writer.write(bytes as Uint8Array<ArrayBuffer>).then(() => writer.close()),
        new Response(stream.readable).arrayBuffer(),
    ]);
    return new Uint8Array(out);
}

/** A page encoded and deflated. */
export function compressPage(kind: PageKind, page: Page): Promise<Uint8Array> {
    const encoded = kind === "pipeline"
        ? encodePipeline(page as Uint32Array[])
        : encodeRegisters(page as RegistersPage);
    return pipe(encoded, new CompressionStream("deflate-raw"));
}

/** A page from what `compressPage` made of it. */
export async function decompressPage(kind: PageKind, bytes: Uint8Array): Promise<Page> {
    const encoded = await pipe(bytes, new DecompressionStream("deflate-raw"));
    return kind === "pipeline" ? decodePipeline(encoded) : decodeRegisters(encoded);
}

/** The bytes a page takes up decoded. */
export function pageBytes(kind: PageKind, page: Page): number {
    const arrays = kind === "pipeline"
        ? (page as Uint32Array[])
        : [...(page as RegistersPage).changeCycles, ...(page as RegistersPage).values];
    return arrays.reduce((sum, a) => sum + a.byteLength, 0);
}
