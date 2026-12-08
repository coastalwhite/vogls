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
    | { kind: "drop"; trace: number };

export type PoolReply =
    | { kind: "page"; id: number; page: Page }
    /** The page was never stored, or its trace was dropped. */
    | { kind: "missing"; id: number };
