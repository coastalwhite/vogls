/**
 * The main thread's side of the page buffer pool.
 *
 * Pages live in the pool worker; every view gets them from here. A few pages
 * handed out recently are kept on this side as well, so drawing a frame can
 * read the pages in view without waiting on the worker.
 */
import { Lru } from "./lru.ts";
import type { Page, PageKey, PageKind, PoolReply, PoolRequest } from "./protocol.ts";
import { keyString, traceOfKey } from "./protocol.ts";

/** Pages kept on this side of the pool. */
export const CLIENT_PAGES = 16;

/** A page asked of a trace that has since been dropped, or never stored. */
export class MissingPage extends Error {
    constructor(key: string) {
        super(`page ${key} is not in the pool`);
        this.name = "MissingPage";
    }
}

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
     * Hands a page of a trace to the pool. It is copied, and kept on this side
     * too: a page that just arrived is usually the next one drawn.
     */
    store<K extends PageKind>(key: PageKey & { kind: K }, page: Page<K>) {
        const k = keyString(key);
        this.post({ kind: "store", key: k, page });
        this.cache.set(k, page);
    }

    /** The page, from this side if it is here and from the worker if not. */
    get<K extends PageKind>(key: PageKey & { kind: K }): Promise<Page<K>> {
        const k = keyString(key);
        const hit = this.cache.get(k);
        if (hit !== undefined) return Promise.resolve(hit as Page<K>);
        let pending = this.inflight.get(k);
        if (pending === undefined) {
            const id = this.nextId++;
            pending = new Promise<Page>((resolve, reject) => {
                this.waiting.set(id, { key: k, resolve, reject });
            });
            this.inflight.set(k, pending);
            this.post({ kind: "get", id, key: k });
        }
        return pending as Promise<Page<K>>;
    }

    /**
     * The page if this side has it. If not, it is asked for, and listeners
     * hear when it comes in, so a frame drawn without it can be drawn again.
     */
    peek<K extends PageKind>(key: PageKey & { kind: K }): Page<K> | undefined {
        const k = keyString(key);
        const hit = this.cache.get(k);
        if (hit !== undefined) return hit as Page<K>;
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
    }

    private onReply(reply: PoolReply) {
        const waiter = this.waiting.get(reply.id);
        if (waiter === undefined) return;
        this.waiting.delete(reply.id);
        this.inflight.delete(waiter.key);
        if (reply.kind === "missing") {
            waiter.reject(new MissingPage(waiter.key));
            return;
        }
        // A page of a trace dropped while it was on its way is not kept.
        if (!this.isDropped(waiter.key)) this.cache.set(waiter.key, reply.page);
        waiter.resolve(reply.page);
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
