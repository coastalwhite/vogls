/**
 * The main thread's side of the page buffer pool.
 *
 * Pages live in the pool worker, compressed; every view gets them from here.
 * The pages handed out recently are kept here decoded, and this is the only
 * place they are: the worker hands a page over and keeps none itself. A page
 * that leaves this LRU is simply let go, as the worker has it compressed.
 */
import { Lru } from "./lru.ts";
import type {
    Page,
    PageKey,
    PageKind,
    PoolReply,
    PoolRequest,
    PoolWorkerState,
} from "./protocol.ts";
import { keyString, kindOfKey, traceOfKey } from "./protocol.ts";
import { pageBytes } from "./codec.ts";

/** Decoded pages kept, at most. */
export const CLIENT_PAGES = 16;

/** A page asked of a trace that has since been dropped, or never stored. */
export class MissingPage extends Error {
    constructor(key: string) {
        super(`page ${key} is not in the pool`);
        this.name = "MissingPage";
    }
}

/** Both sides of the pool, for the visualizer. */
export type PoolState = {
    /** `null` until the worker has first reported. */
    worker: PoolWorkerState | null;
    /** Keys of the pages on this side, least recently used first. */
    client: string[];
    clientCapacity: number;
    /** Keys asked of the worker and not answered yet. */
    inflight: string[];
    /** Reads answered from this side, and those that were not. */
    clientHits: number;
    clientMisses: number;
    /** What the decoded pages on this side take up. */
    clientBytes: number;
};

export class PagePool {
    private readonly worker: Worker;
    private readonly cache = new Lru<string, Page>(CLIENT_PAGES);
    /** Requests sent to the worker, by key, so each page is asked for once. */
    private readonly inflight = new Map<string, Promise<Page>>();
    private readonly waiting = new Map<
        number,
        { key: string; resolve: (page: Page) => void; reject: (err: Error) => void }
    >();
    private nextId = 0;
    private readonly listeners = new Set<() => void>();
    /** Pages `peek` asked for; their arrival is announced to listeners. */
    private readonly peeked = new Set<string>();

    /** Who is watching the pool's state; the worker only reports meanwhile. */
    private readonly observers = new Set<() => void>();
    private workerState: PoolWorkerState | null = null;
    private clientHits = 0;
    private clientMisses = 0;

    constructor(worker: Worker) {
        this.worker = worker;
        worker.onmessage = (e: MessageEvent<PoolReply>) => this.onReply(e.data);
        worker.onerror = (e) => {
            e.preventDefault();
            this.failAll(new Error(`the page pool stopped: ${e.message || "unknown error"}`));
        };
    }

    private post(request: PoolRequest) {
        this.worker.postMessage(request);
    }

    /**
     * Hands a page of a trace to the pool. The worker gets a copy to compress,
     * and this side keeps it decoded: a page that just arrived is usually the
     * next one drawn.
     */
    store<K extends PageKind>(key: PageKey & { kind: K }, page: Page<K>) {
        const k = keyString(key);
        this.post({ kind: "store", key: k, page });
        this.cache.set(k, page);
        this.changed();
    }

    /** The page, from this side if it is here and from the worker if not. */
    get<K extends PageKind>(key: PageKey & { kind: K }): Promise<Page<K>> {
        const k = keyString(key);
        const hit = this.cache.get(k);
        if (hit !== undefined) {
            this.clientHits += 1;
            this.changed();
            return Promise.resolve(hit as Page<K>);
        }
        this.clientMisses += 1;
        let pending = this.inflight.get(k);
        if (pending === undefined) {
            const id = this.nextId++;
            pending = new Promise<Page>((resolve, reject) => {
                this.waiting.set(id, { key: k, resolve, reject });
            });
            this.inflight.set(k, pending);
            this.post({ kind: "get", id, key: k });
        }
        this.changed();
        return pending as Promise<Page<K>>;
    }

    /**
     * The page if this side has it. If not, it is asked for, and listeners
     * hear when it comes in, so a frame drawn without it can be drawn again.
     */
    peek<K extends PageKind>(key: PageKey & { kind: K }): Page<K> | undefined {
        const k = keyString(key);
        const hit = this.cache.get(k);
        if (hit !== undefined) {
            this.clientHits += 1;
            this.changed();
            return hit as Page<K>;
        }
        if (!this.peeked.has(k)) {
            this.peeked.add(k);
            // A page that cannot be had is not waited for; whoever peeked
            // will not see it and will not be told.
            this.get(key).catch(() => this.peeked.delete(k));
        }
        return undefined;
    }

    /** Called whenever a page someone peeked at comes in. */
    subscribe(listener: () => void): () => void {
        this.listeners.add(listener);
        return () => this.listeners.delete(listener);
    }

    /**
     * Forgets every page of `trace`, on both sides, for good: pages of it
     * still on their way are handed to whoever asked but not kept.
     */
    drop(trace: number) {
        this.dropped.add(trace);
        this.post({ kind: "drop", trace });
        this.cache.retain((k) => traceOfKey(k) !== trace);
        for (const k of [...this.peeked]) {
            if (traceOfKey(k) === trace) this.peeked.delete(k);
        }
        this.changed();
    }

    /**
     * Calls `observer` whenever the pool's `state()` may have changed, which
     * can be many times a frame: read it when it is drawn, not on each call.
     * While anyone observes, the worker reports its side as well.
     */
    observe(observer: () => void): () => void {
        this.observers.add(observer);
        if (this.observers.size === 1) this.post({ kind: "watch", on: true });
        observer();
        return () => {
            if (!this.observers.delete(observer)) return;
            if (this.observers.size === 0) {
                this.post({ kind: "watch", on: false });
                this.workerState = null;
            }
        };
    }

    /** What both sides of the pool hold now. */
    state(): PoolState {
        return {
            worker: this.workerState,
            client: this.cache.keys(),
            clientCapacity: this.cache.capacity,
            inflight: [...this.inflight.keys()],
            clientHits: this.clientHits,
            clientMisses: this.clientMisses,
            clientBytes: this.cache.keys().reduce(
                // Peeked at, so as not to count as a use and reorder the LRU.
                (sum, key) => sum + pageBytes(kindOfKey(key), this.cache.peek(key)!),
                0,
            ),
        };
    }

    private changed() {
        for (const observer of this.observers) observer();
    }

    private onReply(reply: PoolReply) {
        if (reply.kind === "state") {
            if (this.observers.size === 0) return;
            this.workerState = reply.state;
            this.changed();
            return;
        }
        const waiter = this.waiting.get(reply.id);
        if (waiter === undefined) return;
        this.waiting.delete(reply.id);
        this.inflight.delete(waiter.key);
        if (reply.kind === "missing") {
            waiter.reject(new MissingPage(waiter.key));
            this.changed();
            return;
        }
        // A page of a trace dropped while it was on its way is not kept.
        if (!this.isDropped(waiter.key)) this.cache.set(waiter.key, reply.page);
        waiter.resolve(reply.page);
        this.changed();
        if (this.peeked.delete(waiter.key)) {
            for (const listener of this.listeners) listener();
        }
    }

    /** Traces dropped. A trace id is never reused, so this only grows, by
     *  one number per run. */
    private readonly dropped = new Set<number>();
    private isDropped(key: string): boolean {
        return this.dropped.has(traceOfKey(key));
    }

    private failAll(err: Error) {
        for (const waiter of this.waiting.values()) waiter.reject(err);
        this.waiting.clear();
        this.inflight.clear();
    }
}

/** The pool every view reads pages from. */
export const pagePool = new PagePool(
    new Worker(new URL("./pool-worker.ts", import.meta.url), { type: "module" }),
);
