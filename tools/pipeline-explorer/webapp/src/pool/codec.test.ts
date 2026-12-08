import { describe, expect, it } from "vitest";

import type { RegistersPage } from "../types.ts";
import {
    compressPage,
    decodePipeline,
    decodeRegisters,
    decompressPage,
    encodePipeline,
    encodeRegisters,
    pageBytes,
} from "./codec.ts";

/** A stage that mostly steps and stalls, with jumps back, idles and extremes. */
function pipelinePage(cycles: number, stages: number): Uint32Array[] {
    return Array.from({ length: stages }, (_, s) => {
        const slots = new Uint32Array(cycles);
        let slot = 1;
        for (let c = 0; c < cycles; c++) {
            const r = (c * 7919 + s * 104729) % 100;
            if (r < 56) slot += 1;
            else if (r < 82) { /* stall */ }
            else if (r < 90) slot = Math.max(1, slot - 1);
            else if (r < 98) slot = 1 + ((c * 31) % 40);
            else slot = 0;
            slots[c] = slot;
        }
        return slots;
    });
}

describe("pipeline pages", () => {
    it("round-trip", () => {
        const page = pipelinePage(4096, 5);
        expect(decodePipeline(encodePipeline(page))).toEqual(page);
    });

    it("round-trip the extremes of a slot", () => {
        const page = [Uint32Array.of(0, 0xffffffff, 0, 0x80000000, 1, 0x7fffffff, 0)];
        expect(decodePipeline(encodePipeline(page))).toEqual(page);
    });

    it("round-trip an empty page", () => {
        expect(decodePipeline(encodePipeline([]))).toEqual([]);
        const noCycles = [new Uint32Array(0), new Uint32Array(0)];
        expect(decodePipeline(encodePipeline(noCycles))).toEqual(noCycles);
    });

    it("refuse stages of different lengths", () => {
        expect(() => encodePipeline([new Uint32Array(3), new Uint32Array(4)])).toThrow();
    });

    it("take a byte a cycle for steps and stalls", () => {
        const steps = new Uint32Array(4096).map((_, c) => 1 + (c >> 1));
        // The stage count (one byte) and cycle count (4096: two), then one
        // byte per cycle.
        expect(encodePipeline([steps]).length).toBe(1 + 2 + 4096);
    });
});

/** Each list starts at `start` with the register's value then. */
function registersPage(start: number, cycles: number): RegistersPage {
    const changeCycles: Uint32Array[] = [];
    const values: Uint32Array[] = [];
    for (let reg = 0; reg < 32; reg++) {
        const at = [start];
        const vals = [reg === 0 ? 0 : 0x1000 * reg];
        for (let c = start + 1; c < start + cycles; c++) {
            // x0 never changes; the rest step by +4, +1, or now and then wrap
            // around or jump anywhere.
            if (reg === 0 || (c + reg) % (reg + 2) !== 0) continue;
            const last = vals[vals.length - 1];
            const next = c % 97 === 0 ? (last - 0x10) >>> 0 : c % 89 === 0 ? (c * 2654435761) >>> 0 : (last + (reg % 2 ? 4 : 1)) >>> 0;
            at.push(c);
            vals.push(next);
        }
        changeCycles.push(Uint32Array.from(at));
        values.push(Uint32Array.from(vals));
    }
    return { changeCycles, values };
}

describe("register pages", () => {
    it("round-trip, with changes to several registers in one cycle", () => {
        const page = registersPage(8192, 4096);
        expect(decodeRegisters(encodeRegisters(page))).toEqual(page);
    });

    it("round-trip values that wrap around", () => {
        const page: RegistersPage = {
            changeCycles: [Uint32Array.of(0, 1, 2, 3), Uint32Array.of(0, 2)],
            values: [Uint32Array.of(0xfffffffe, 1, 0xffffffff, 0), Uint32Array.of(0x80000000, 0x7fffffff)],
        };
        expect(decodeRegisters(encodeRegisters(page))).toEqual(page);
    });

    it("refuse a list that does not start at the page's first cycle", () => {
        const page: RegistersPage = {
            changeCycles: [Uint32Array.of(4096), Uint32Array.of(4097)],
            values: [Uint32Array.of(0), Uint32Array.of(0)],
        };
        expect(() => encodeRegisters(page)).toThrow(/starts at cycle 4097/);
    });

    it("refuse data with bytes left over", () => {
        const bytes = encodeRegisters(registersPage(0, 64));
        const longer = new Uint8Array(bytes.length + 1);
        longer.set(bytes);
        expect(() => decodeRegisters(longer)).toThrow(/left over/);
        expect(() => decodeRegisters(bytes.subarray(0, bytes.length - 1))).toThrow(/ends early/);
    });
});

describe("compressed pages", () => {
    it("come back as they went in", async () => {
        const pipeline = pipelinePage(4096, 3);
        const registers = registersPage(4096, 4096);
        expect(await decompressPage("pipeline", await compressPage("pipeline", pipeline))).toEqual(pipeline);
        expect(await decompressPage("registers", await compressPage("registers", registers))).toEqual(registers);
    });

    it("shrink a stalling, stepping pipeline far below its size", async () => {
        const steps = Array.from({ length: 4 }, (_, s) =>
            new Uint32Array(4096).map((_, c) => 1 + ((c + s) >> 1))
        );
        const packed = await compressPage("pipeline", steps);
        expect(pageBytes("pipeline", steps) / packed.length).toBeGreaterThan(500);
    });

    it("refuse what is not deflate data", async () => {
        await expect(decompressPage("pipeline", Uint8Array.of(0xff, 0xff, 0xff))).rejects.toThrow();
    });
});
