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
 * changes after it, across all registers in cycle order, are written as
 * columns: the cycle gaps between changes, the register indices, and how each
 * new value is had from the register file as it stood just before:
 *
 *   - a small step from the register's own previous value (+4 for pointers,
 *     +1 for counters), as a byte;
 *   - else `a op b` over two registers (add, sub, xor, and, or, mul, sll,
 *     srl), as the two register indices;
 *   - else a register shifted by a constant, as the index and the amount;
 *   - else the step from its previous value, as four bytes.
 *
 * Which of these a change used is a column of its own, and each kind of
 * operand another. A value worked out by the core from other registers (the
 * bulk of the changes in code that computes rather than counts) is so
 * written as the same few operands every time round a loop, which deflate
 * shrinks to almost nothing, where its step from the last value looks random.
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

    byte(value: number) {
        this.reserve(1);
        this.bytes[this.length++] = value & 0xff;
    }

    /** What another writer holds, after what this one does. */
    append(other: Writer) {
        const bytes = other.view();
        this.reserve(bytes.length);
        this.bytes.set(bytes, this.length);
        this.length += bytes.length;
    }

    private view(): Uint8Array {
        return this.bytes.subarray(0, this.length);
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

    byte(): number {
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

/** How a change's value is written; see the top of the file. */
const STEP = 0;
/** `BINARY + i` is `BINARY_OPS[i]`. */
const BINARY = 1;
const BINARY_OPS: ((a: number, b: number) => number)[] = [
    (a, b) => (a + b) >>> 0,
    (a, b) => (a - b) >>> 0,
    (a, b) => (a ^ b) >>> 0,
    (a, b) => (a & b) >>> 0,
    (a, b) => (a | b) >>> 0,
    (a, b) => Math.imul(a, b) >>> 0,
    (a, b) => (a << (b & 31)) >>> 0,
    (a, b) => (a >>> (b & 31)) >>> 0,
];
const [ADD, SUB, XOR] = [BINARY, BINARY + 1, BINARY + 2];
/** `SHIFT_LEFT + i` is `SHIFTS[i]`: left, right, arithmetic right, by a
 *  constant amount, 1 to 31. */
const SHIFT_LEFT = BINARY + BINARY_OPS.length;
const WIDE = SHIFT_LEFT + 3;

const SHIFTS: ((a: number, k: number) => number)[] = [
    (a, k) => (a << k) >>> 0,
    (a, k) => a >>> k,
    (a, k) => (a >> k) >>> 0,
];

const zigzag = (value: number) => ((value << 1) ^ (value >> 31)) >>> 0;
const unzigzag = (z: number) => ((z >>> 1) ^ -(z & 1)) >>> 0;

/** The lowest register whose low five bits are each shift amount. */
const byAmount = new Int32Array(32);

/** What `describeValue` found. One object, reused, as it runs for nearly
 *  every register change and must not leave garbage behind. */
const found = { kind: 0, a: 0, b: 0 };

function result(kind: number, a: number, b: number): typeof found {
    found.kind = kind;
    found.a = a;
    found.b = b;
    return found;
}

/** The lowest register holding `value`, or -1. */
function holderOf(file: Uint32Array, value: number): number {
    for (let r = 0; r < file.length; r++) if (file[r] === value) return r;
    return -1;
}

/**
 * How to write `value`, the new value of register `reg`, given the register
 * file `file` just before. The search order is fixed, so a loop that computes
 * the same way each time round is written the same way each time.
 *
 * A value read from memory is derived from nothing, and the search tries
 * every op on it before giving up, so each op narrows its candidates first.
 * The result is overwritten by the next call.
 */
function describeValue(file: Uint32Array, reg: number, value: number): typeof found {
    const step = zigzag((value - file[reg]) | 0);
    if (step < 0x100) return result(STEP, step, 0);
    const n = file.length;

    // add, sub and xor undo: look the other operand up.
    for (let i = 0; i < n; i++) {
        const add = holderOf(file, (value - file[i]) >>> 0);
        if (add >= 0) return result(ADD, i, add);
        const sub = holderOf(file, (file[i] - value) >>> 0);
        if (sub >= 0) return result(SUB, i, sub);
        const xor = holderOf(file, (file[i] ^ value) >>> 0);
        if (xor >= 0) return result(XOR, i, xor);
    }
    // and: both operands have every bit the value has.
    for (let i = 0; i < n; i++) {
        if ((file[i] & value) >>> 0 !== value) continue;
        for (let j = 0; j < n; j++) {
            if ((file[i] & file[j]) >>> 0 === value) return result(BINARY + 3, i, j);
        }
    }
    // or: neither operand has a bit the value lacks.
    for (let i = 0; i < n; i++) {
        if ((file[i] | value) >>> 0 !== value) continue;
        for (let j = 0; j < n; j++) {
            if ((file[i] | file[j]) >>> 0 === value) return result(BINARY + 4, i, j);
        }
    }
    for (let i = 0; i < n; i++) {
        for (let j = 0; j < n; j++) {
            if (Math.imul(file[i], file[j]) >>> 0 === value) return result(BINARY + 5, i, j);
        }
    }
    // Shifts by a register: by the amount in its low five bits.
    byAmount.fill(-1);
    for (let r = n - 1; r >= 0; r--) byAmount[file[r] & 31] = r;
    for (let i = 0; i < n; i++) {
        for (let k = 0; k < 32; k++) {
            if (byAmount[k] >= 0 && (file[i] << k) >>> 0 === value) return result(BINARY + 6, i, byAmount[k]);
        }
    }
    for (let i = 0; i < n; i++) {
        for (let k = 0; k < 32; k++) {
            if (byAmount[k] >= 0 && file[i] >>> k === value) return result(BINARY + 7, i, byAmount[k]);
        }
    }
    // Shifts by a constant.
    for (let i = 0; i < n; i++) {
        for (let k = 1; k < 32; k++) if ((file[i] << k) >>> 0 === value) return result(SHIFT_LEFT, i, k);
    }
    for (let i = 0; i < n; i++) {
        for (let k = 1; k < 32; k++) if (file[i] >>> k === value) return result(SHIFT_LEFT + 1, i, k);
    }
    for (let i = 0; i < n; i++) {
        for (let k = 1; k < 32; k++) if ((file[i] >> k) >>> 0 === value) return result(SHIFT_LEFT + 2, i, k);
    }
    return result(WIDE, step, 0);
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
    const file = new Uint32Array(registers);
    for (let reg = 0; reg < registers; reg++) {
        file[reg] = page.values[reg][0] ?? 0;
        out.u32(file[reg]);
    }
    let cycle = start;
    for (const change of changes) {
        out.varint(change.cycle - cycle);
        cycle = change.cycle;
    }
    for (const change of changes) out.varint(change.reg);

    const steps = new Writer();
    const operands = new Writer();
    const wide: number[] = [];
    for (const change of changes) {
        const { kind, a, b } = describeValue(file, change.reg, change.value >>> 0);
        out.byte(kind);
        if (kind === STEP) steps.byte(a);
        else if (kind === WIDE) wide.push(a);
        else {
            operands.varint(a);
            operands.varint(b);
        }
        file[change.reg] = change.value;
    }
    out.append(steps);
    out.append(operands);
    // Byte by byte across the wide steps, so their high bytes, mostly alike,
    // sit together.
    for (let shift = 0; shift < 32; shift += 8) {
        for (const step of wide) out.byte(step >>> shift);
    }
    return out.finish();
}

export function decodeRegisters(bytes: Uint8Array): RegistersPage {
    const input = new Reader(bytes);
    const start = input.varint();
    const registers = input.varint();
    const count = input.varint();

    const file = new Uint32Array(registers);
    for (let reg = 0; reg < registers; reg++) file[reg] = input.u32();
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
    const kinds = new Uint8Array(count);
    let stepCount = 0;
    let wideCount = 0;
    for (let i = 0; i < count; i++) {
        const kind = input.byte();
        if (kind > WIDE) throw new Error(`unknown value kind ${kind} in page data`);
        kinds[i] = kind;
        if (kind === STEP) stepCount++;
        else if (kind === WIDE) wideCount++;
    }
    const steps = new Uint8Array(stepCount);
    for (let i = 0; i < stepCount; i++) steps[i] = input.byte();
    const operands = new Uint32Array(2 * (count - stepCount - wideCount));
    for (let i = 0, o = 0; i < count; i++) {
        const kind = kinds[i];
        if (kind === STEP || kind === WIDE) continue;
        const a = input.varint();
        const b = input.varint();
        const bound = kind >= SHIFT_LEFT ? 32 : registers;
        if (a >= registers || b >= bound || (kind >= SHIFT_LEFT && b === 0)) {
            throw new Error(`operands ${a}, ${b} out of range in page data`);
        }
        operands[o++] = a;
        operands[o++] = b;
    }
    const wide = new Uint32Array(wideCount);
    for (let shift = 0; shift < 32; shift += 8) {
        for (let i = 0; i < wideCount; i++) wide[i] = (wide[i] | (input.byte() << shift)) >>> 0;
    }
    input.end();

    // Each list holds its snapshot, then its changes.
    const changeCycles = Array.from({ length: registers }, (_, r) => new Uint32Array(perRegister[r] + 1));
    const values = Array.from({ length: registers }, (_, r) => new Uint32Array(perRegister[r] + 1));
    const filled = new Uint32Array(registers).fill(1);
    for (let reg = 0; reg < registers; reg++) {
        changeCycles[reg][0] = start;
        values[reg][0] = file[reg];
    }
    let nextStep = 0;
    let nextOperand = 0;
    let nextWide = 0;
    for (let i = 0; i < count; i++) {
        const reg = regs[i];
        const kind = kinds[i];
        let value: number;
        if (kind === STEP) {
            value = (file[reg] + unzigzag(steps[nextStep++])) >>> 0;
        } else if (kind === WIDE) {
            value = (file[reg] + unzigzag(wide[nextWide++])) >>> 0;
        } else {
            const a = file[operands[nextOperand++]];
            const b = operands[nextOperand++];
            value = kind >= SHIFT_LEFT ? SHIFTS[kind - SHIFT_LEFT](a, b) : BINARY_OPS[kind - BINARY](a, file[b]);
        }
        file[reg] = value;
        const at = filled[reg]++;
        changeCycles[reg][at] = cycles[i];
        values[reg][at] = value;
    }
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

/** `bytes` compressed with raw deflate. */
export function deflate(bytes: Uint8Array): Promise<Uint8Array> {
    return pipe(bytes, new CompressionStream("deflate-raw"));
}

/** What `deflate` made of some bytes, back as they were. */
export function inflate(bytes: Uint8Array): Promise<Uint8Array> {
    return pipe(bytes, new DecompressionStream("deflate-raw"));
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
