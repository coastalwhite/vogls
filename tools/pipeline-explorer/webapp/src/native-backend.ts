import { Channel, invoke, isTauri } from "@tauri-apps/api/core";
import type { DataPage, TraceHeader } from "./types.ts";
import type { WorkerReply, WorkerRequest } from "./wasm/trace-worker.ts";

export { isTauri };

/** What the `trace` command streams ahead of its result. */
type TraceEvent =
    | { kind: "header"; header: any }
    | { kind: "page"; page: any }
    | { kind: "done"; cycles: number }
    | { kind: "error"; error: string };

const u32 = (a: number[]) => Uint32Array.from(a);

/** The arrays the wasm worker sends as typed arrays come through as plain ones. */
function toHeader(header: any): TraceHeader {
    for (const d of header.data) {
        if (d.kind === "symbols") {
            d.addresses = u32(d.addresses);
            d.globals = u32(d.globals);
        }
    }
    return header;
}

function toPage(page: any): DataPage {
    for (const d of page.data) {
        switch (d.kind) {
            case "pipeline":
                d.traces = d.traces.map(u32);
                break;
            case "registers":
                d.changeCycles = d.changeCycles.map(u32);
                d.values = d.values.map(u32);
                break;
        }
    }
    return page;
}

function errorMessage(err: unknown): string {
    return err instanceof Error ? err.message : String(err);
}

/**
 * Stands in for the wasm worker in the desktop app: the same requests and
 * replies, answered by the native simulator in the Tauri process.
 */
export class NativeBackend {
    onmessage: ((e: MessageEvent<WorkerReply>) => void) | null = null;
    onerror: ((e: ErrorEvent) => void) | null = null;

    /** Answered one at a time and in order, as the worker does. */
    private queue: Promise<void> = Promise.resolve();

    postMessage(request: WorkerRequest) {
        this.queue = this.queue.then(async () => {
            this.reply(await this.handle(request));
        });
    }

    private reply(data: WorkerReply) {
        this.onmessage?.({ data } as MessageEvent<WorkerReply>);
    }

    private async handle(request: WorkerRequest): Promise<WorkerReply> {
        switch (request.kind) {
            case "trace": {
                const { numCycles } = request;
                // The run ends with its last event, which comes after every
                // page; the command itself can return before that.
                return new Promise((resolve) => {
                    const onEvent = new Channel<TraceEvent>();
                    onEvent.onmessage = (event) => {
                        switch (event.kind) {
                            case "header":
                                this.reply({ kind: "traceHeader", header: toHeader(event.header), numCycles });
                                break;
                            case "page":
                                this.reply({ kind: "tracePage", page: toPage(event.page) });
                                break;
                            case "done":
                                resolve({ kind: "trace", cycles: event.cycles });
                                break;
                            case "error":
                                resolve({ kind: "trace", error: event.error });
                                break;
                        }
                    };
                    invoke("trace", {
                        proc: request.proc,
                        program: request.program,
                        config: request.config,
                        numCycles,
                        dataPoints: request.dataPoints,
                        onEvent,
                    }).catch((err) => resolve({ kind: "trace", error: errorMessage(err) }));
                });
            }
            case "disassemble": {
                const { name } = request;
                try {
                    const assembly = await invoke<string>("disassemble", {
                        // A typed array would not come through as JSON.
                        elf: Array.from(request.elf),
                        proc: request.proc,
                        config: request.config,
                    });
                    return { kind: "disassemble", assembly, name };
                } catch (err) {
                    return { kind: "disassemble", error: errorMessage(err), name };
                }
            }
        }
    }
}
