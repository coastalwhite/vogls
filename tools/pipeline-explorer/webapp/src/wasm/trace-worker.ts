import type { DataPage, TraceHeader } from "../types.ts";
import init, {
    elf_to_js_assembly,
    get_js_ibex_trace,
    get_js_neorv32_trace,
    get_js_hazard3_trace,
    get_js_kianv_trace,
    get_js_trace,
} from "./pipeline_explorer.js";

const ready = init();

const tracers: Record<string, (
        program: string,
        config: object,
        numCycles: number,
        dataPoints: number,
        onHeader: (header: TraceHeader) => void,
        onPage: (page: DataPage) => void,
    ) => number> = {
    picorv32: get_js_trace,
    ibex: get_js_ibex_trace,
    neorv32: get_js_neorv32_trace,
    hazard3: get_js_hazard3_trace,
    kianv: get_js_kianv_trace,
};

/**
 * Requests, answered in order with a message of the same `kind`: either the
 * result (`trace` or `assembly`) or an `error`.
 *
 * A trace streams in ahead of its reply: a `traceHeader`, then a
 * `tracePage` for every `PAGE_CYCLES` cycles run. The `trace` reply ends
 * it, with the cycle count on success. After an error the pages so far are
 * not a whole run; a trace that failed before its design was built sends no
 * header at all.
 */
export type WorkerRequest =
    | {
          kind: "trace";
          proc: string;
          program: string;
          config: object;
          numCycles: number;
          dataPoints: number;
      }
    | { kind: "disassemble"; proc: string; config: object; elf: Uint8Array; name: string };

export type WorkerReply =
    /** `numCycles` is what the request asked for. */
    | { kind: "traceHeader"; header: TraceHeader; numCycles: number }
    | { kind: "tracePage"; page: DataPage }
    | { kind: "trace"; cycles: number }
    | { kind: "trace"; error: string }
    | { kind: "disassemble"; assembly: string; name: string }
    | { kind: "disassemble"; error: string; name: string };

function errorMessage(err: unknown): string {
    return err instanceof Error ? err.message : String(err);
}

function handle(request: WorkerRequest): WorkerReply {
    switch (request.kind) {
        case "trace": {
            const tracer = tracers[request.proc];
            if (!tracer) return { kind: "trace", error: `unknown core '${request.proc}'` };
            try {
                // Posted as the run goes; the reply follows at the end.
                const cycles = tracer(
                    request.program,
                    request.config,
                    request.numCycles,
                    request.dataPoints,
                    (header) =>
                        post({ kind: "traceHeader", header, numCycles: request.numCycles }),
                    (page) => post({ kind: "tracePage", page }),
                );
                return { kind: "trace", cycles };
            } catch (err) {
                return { kind: "trace", error: errorMessage(err) };
            }
        }
        case "disassemble": {
            const { name } = request;
            try {
                const assembly = elf_to_js_assembly(request.elf, request.proc, request.config);
                return { kind: "disassemble", assembly, name };
            } catch (err) {
                return { kind: "disassemble", error: errorMessage(err), name };
            }
        }
    }
}

function transferables(reply: WorkerReply): ArrayBuffer[] {
    const buffers = new Set<ArrayBuffer>();
    const seen = new Set<object>();

    const walk = (value: unknown): void => {
        if (value === null || typeof value !== "object") return;
        // Rust hands over plain objects and arrays, but a cycle would hang.
        if (seen.has(value)) return;
        seen.add(value);

        if (ArrayBuffer.isView(value)) {
            // A `SharedArrayBuffer` cannot be transferred, and fails this test.
            if (value.buffer instanceof ArrayBuffer) buffers.add(value.buffer);
            return;
        }
        if (Array.isArray(value)) {
            for (const item of value) walk(item);
            return;
        }
        for (const item of Object.values(value as Record<string, unknown>)) {
            walk(item);
        }
    };

    walk(reply);
    // A buffer listed twice makes `postMessage` throw, hence the set.
    return [...buffers];
}

function post(reply: WorkerReply) {
    self.postMessage(reply, { transfer: transferables(reply) });
}

function failure(request: WorkerRequest, error: string): WorkerReply {
    return request.kind === "trace"
        ? { kind: "trace", error }
        : { kind: "disassemble", error, name: request.name };
}

self.onmessage = async (e: MessageEvent<WorkerRequest>) => {
    const request = e.data;
    try {
        await ready;
        post(handle(request));
    } catch (err) {
        self.postMessage(failure(request, errorMessage(err)));
    }
};
