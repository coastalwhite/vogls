/**
 * The page buffer pool.
 *
 * Every page of the traces in use is kept here in its stored form, and the
 * pages handed out recently are kept decoded in an LRU cache, so a page asked
 * for again is not decoded again. The stored form is the decoded one for now:
 * decoding does nothing until pages are compressed.
 */
import { Lru } from "./lru.ts";
import type { Page, PoolReply, PoolRequest } from "./protocol.ts";
import { STATE_INTERVAL_MS, traceOfKey } from "./protocol.ts";

/** Decoded pages kept ready to hand out. */
export const POOL_PAGES = 16;

/** Every page, in the form it is stored in. */
const stored = new Map<string, Page>();
const decoded = new Lru<string, Page>(POOL_PAGES);

let hits = 0;
let misses = 0;

/** Whether the visualizer wants `state` replies, and one already queued. */
let watched = false;
let stateTimer: ReturnType<typeof setTimeout> | null = null;

function reportState() {
    if (!watched || stateTimer !== null) return;
    stateTimer = setTimeout(() => {
        stateTimer = null;
        if (!watched) return;
        self.postMessage({
            kind: "state",
            state: {
                stored: [...stored.keys()],
                decoded: decoded.keys(),
                capacity: POOL_PAGES,
                hits,
                misses,
            },
        } satisfies PoolReply);
    }, STATE_INTERVAL_MS);
}

/** The page in the form the views read. */
function decode(page: Page): Page {
    return page;
}

function handle(request: PoolRequest): PoolReply | null {
    switch (request.kind) {
        case "store":
            stored.set(request.key, request.page);
            return null;
        case "drop":
            for (const key of [...stored.keys()]) {
                if (traceOfKey(key) === request.trace) stored.delete(key);
            }
            decoded.retain((key) => traceOfKey(key) !== request.trace);
            return null;
        case "watch":
            watched = request.on;
            reportState();
            return null;
        case "get": {
            let page = decoded.get(request.key);
            if (page === undefined) {
                const raw = stored.get(request.key);
                if (raw === undefined) return { kind: "missing", id: request.id };
                misses += 1;
                page = decode(raw);
                decoded.set(request.key, page);
            } else {
                hits += 1;
            }
            // Copied, not transferred: the cache keeps its own.
            return { kind: "page", id: request.id, page };
        }
    }
}

self.onmessage = (e: MessageEvent<PoolRequest>) => {
    const reply = handle(e.data);
    if (reply !== null) self.postMessage(reply);
    reportState();
};
