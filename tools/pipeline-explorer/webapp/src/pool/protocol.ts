import type { RegistersPage } from "../types.ts";

/** The kinds of data that come in pages. */
export type PageKind = "pipeline" | "registers";

/** A page as the views read it. */
export type Page<K extends PageKind = PageKind> = K extends "pipeline"
    /** One array per stage, one slot per cycle of the page. */
    ? Uint32Array[]
    : RegistersPage;

/** Names one page: page `index` of the `kind` data of trace `trace`. */
export type PageKey = { trace: number; kind: PageKind; index: number };

/** The key as a string, which is how both sides index their maps. */
export function keyString(key: PageKey): string {
    return `${key.trace}/${key.kind}/${key.index}`;
}

/** The trace a key string belongs to. */
export function traceOfKey(key: string): number {
    return Number(key.slice(0, key.indexOf("/")));
}

export type PoolRequest =
    /** Keep a page of a trace. It is sent before anyone asks for it. */
    | { kind: "store"; key: string; page: Page }
    /** Asks for a page; answered with a `page` or `missing` of the same `id`. */
    | { kind: "get"; id: number; key: string }
    /** Forgets every page of a trace. */
    | { kind: "drop"; trace: number }
    /** Starts or stops `state` replies, which describe the pool for the
     *  visualizer. */
    | { kind: "watch"; on: boolean };

/** What the pool worker holds, for the visualizer. */
export type PoolWorkerState = {
    /** Keys of every page stored. */
    stored: string[];
    /** Keys of the decoded pages, least recently used first. */
    decoded: string[];
    capacity: number;
    /** `get`s answered from the decoded pages, and those that decoded. */
    hits: number;
    misses: number;
};

export type PoolReply =
    | { kind: "page"; id: number; page: Page }
    /** The page was never stored, or its trace was dropped. */
    | { kind: "missing"; id: number }
    /** Sent after changes, at most every `STATE_INTERVAL_MS`, while watched. */
    | { kind: "state"; state: PoolWorkerState };

/** How often a watched pool worker reports its state, at most. */
export const STATE_INTERVAL_MS = 100;
