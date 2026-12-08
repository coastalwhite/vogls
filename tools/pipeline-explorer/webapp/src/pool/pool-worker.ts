/**
 * The page buffer pool: it keeps every page compressed (see `codec.ts`), and
 * only compressed.
 *
 * A page stored is compressed straight away, and its decoded form is let go
 * once its bytes are ready. A page asked for is decompressed and handed over
 * to the main thread, its arrays transferred, so nothing here holds on to it:
 * keeping decoded pages at hand is the main thread's LRU's job.
 */
import { compressPage, decompressPage, pageBytes } from "./codec.ts";
import type { RegistersPage } from "../types.ts";
import type { Page, PoolReply, PoolRequest } from "./protocol.ts";
import { STATE_INTERVAL_MS, kindOfKey, traceOfKey } from "./protocol.ts";

/** Pages in compressed form, with what they take up decoded. */
const compressed = new Map<string, { bytes: Uint8Array; raw: number }>();
/**
 * Pages stored and not compressed yet. Their decoded form is kept only until
 * their bytes are ready, and a `get` meanwhile is answered with a copy of it.
 */
const compressing = new Map<string, Page>();
/** Pages being decompressed for a `get`, with how many of each. */
const decompressing = new Map<string, number>();

/** Traces dropped. Ids are never reused, so this grows by one per run. */
const dropped = new Set<number>();
const isDropped = (key: string) => dropped.has(traceOfKey(key));

let decompressions = 0;
let compressedBytes = 0;
let compressedRawBytes = 0;

function store(key: string, page: Page) {
    if (isDropped(key)) return;
    const kind = kindOfKey(key);
    compressing.set(key, page);
    compressPage(kind, page).then(
        (bytes) => {
            if (compressing.get(key) !== page) return; // Dropped meanwhile.
            compressing.delete(key);
            const raw = pageBytes(kind, page);
            compressed.set(key, { bytes, raw });
            compressedBytes += bytes.length;
            compressedRawBytes += raw;
            reportState();
        },
        (err) => {
            // Without its bytes the page would be lost, so it stays decoded.
            console.error(`compressing page ${key} failed:`, err);
        },
    );
}

/** The arrays a decoded page is made of, to transfer it. */
function buffers(key: string, page: Page): ArrayBuffer[] {
    const arrays = kindOfKey(key) === "pipeline"
        ? (page as Uint32Array[])
        : [...(page as RegistersPage).changeCycles, ...(page as RegistersPage).values];
    return arrays.map((a) => a.buffer as ArrayBuffer);
}

function get(id: number, key: string) {
    const leaving = compressing.get(key);
    if (leaving !== undefined) {
        // Copied, not transferred: it is still being compressed.
        self.postMessage({ kind: "page", id, page: leaving } satisfies PoolReply);
        return;
    }
    const stored = compressed.get(key);
    if (stored === undefined) {
        self.postMessage({ kind: "missing", id } satisfies PoolReply);
        return;
    }
    decompressions += 1;
    decompressing.set(key, (decompressing.get(key) ?? 0) + 1);
    decompressPage(kindOfKey(key), stored.bytes)
        .then(
            (page) => {
                // Each decompression makes arrays of its own, so they can all go.
                self.postMessage({ kind: "page", id, page } satisfies PoolReply, {
                    transfer: buffers(key, page),
                });
            },
            (err) => {
                console.error(`decompressing page ${key} failed:`, err);
                self.postMessage({ kind: "missing", id } satisfies PoolReply);
            },
        )
        .finally(() => {
            const left = decompressing.get(key)! - 1;
            if (left === 0) decompressing.delete(key);
            else decompressing.set(key, left);
            reportState();
        });
}

function drop(trace: number) {
    dropped.add(trace);
    const ofTrace = (key: string) => traceOfKey(key) === trace;
    for (const [key, { bytes, raw }] of [...compressed]) {
        if (!ofTrace(key)) continue;
        compressed.delete(key);
        compressedBytes -= bytes.length;
        compressedRawBytes -= raw;
    }
    for (const key of [...compressing.keys()]) if (ofTrace(key)) compressing.delete(key);
}

function handle(request: PoolRequest) {
    switch (request.kind) {
        case "store":
            store(request.key, request.page);
            return;
        case "get":
            get(request.id, request.key);
            return;
        case "drop":
            drop(request.trace);
            return;
        case "watch":
            watched = request.on;
            return;
    }
}

/** Whether the visualizer wants `state` replies, and one already queued. */
let watched = false;
let stateTimer: ReturnType<typeof setTimeout> | null = null;

function reportState() {
    if (!watched || stateTimer !== null) return;
    stateTimer = setTimeout(() => {
        stateTimer = null;
        if (!watched) return;
        let compressingBytes = 0;
        for (const [key, page] of compressing) compressingBytes += pageBytes(kindOfKey(key), page);
        self.postMessage({
            kind: "state",
            state: {
                stored: [...compressed.keys(), ...compressing.keys()],
                compressing: [...compressing.keys()],
                decompressing: [...decompressing.keys()],
                decompressions,
                compressedPages: compressed.size,
                compressedBytes,
                compressedRawBytes,
                compressingBytes,
            },
        } satisfies PoolReply);
    }, STATE_INTERVAL_MS);
}

self.onmessage = (e: MessageEvent<PoolRequest>) => {
    handle(e.data);
    reportState();
};
