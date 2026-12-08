/**
 * A debugging overlay, fixed to the top right of the window, showing which
 * pages the buffer pool holds and where. Typing `visualizeBufferPool` in the
 * browser console shows it, and typing it again hides it.
 */
import "./visualizer.css";
import type { PagePool, PoolState } from "./pool.ts";
import { PAGE_CYCLES } from "../types.ts";

/** Redraws at most this often; the pool can change many times a frame. */
const REDRAW_MS = 100;
/** Pages per row of a grid. */
const COLUMNS = 48;

/** Where a page is, from most to least at hand. Colours are in the CSS. */
const STATES = {
    client: "decoded (main LRU)",
    inflight: "requested",
    compressing: "compressing",
    stored: "compressed only",
} as const;
type CellState = keyof typeof STATES;

function el<K extends keyof HTMLElementTagNameMap>(
    tag: K,
    className?: string,
    text?: string,
): HTMLElementTagNameMap[K] {
    const node = document.createElement(tag);
    if (className !== undefined) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
}

/** `trace/kind/index` back into its parts. */
function parseKey(key: string): { trace: number; kind: string; index: number } {
    const [trace, kind, index] = key.split("/");
    return { trace: Number(trace), kind, index: Number(index) };
}

/** Position in an LRU list (least recent first) as "k of n", 1 = next out. */
function ranks(keys: string[]): Map<string, string> {
    return new Map(keys.map((k, i) => [k, `${i + 1} of ${keys.length}`]));
}

/** A byte count, in B, kB or MB, to two or three significant figures. */
function formatBytes(bytes: number): string {
    if (bytes < 1000) return `${bytes} B`;
    const [value, unit] = bytes < 1e6 ? [bytes / 1e3, "kB"] : [bytes / 1e6, "MB"];
    return `${value.toFixed(value < 10 ? 1 : 0)} ${unit}`;
}

/** A row of the bytes table: what is counted, how much, and of what. */
function bytesRow(name: string, bytes: number, note: string, title: string): HTMLElement[] {
    const label = el("span", "pool-viz__name", name);
    label.title = title;
    return [label, el("span", "pool-viz__num", formatBytes(bytes)), el("span", "pool-viz__note", note)];
}

function cell(state: CellState | "missing", title?: string): HTMLElement {
    const node = el("div", "pool-viz__cell");
    node.dataset.state = state;
    if (title !== undefined) node.title = title;
    return node;
}

/** A side of the pool: its name, how full it is, and what it has counted. */
function cacheRows(name: string, used: number, capacity: number | null, counters: string): HTMLElement[] {
    const meter = el("div", "pool-viz__meter");
    const fill = el("span");
    fill.style.width = capacity === null ? "0" : `${Math.min(100, (used / capacity) * 100)}%`;
    meter.append(fill);
    return [
        el("span", "pool-viz__name", name),
        meter,
        el("span", "pool-viz__num", capacity === null ? "–" : `${used}/${capacity}`),
        el("span", "pool-viz__counters", counters),
    ];
}

class PoolVisualizer {
    private readonly pool: PagePool;
    private readonly root: HTMLElement;
    private readonly body: HTMLElement;
    private unobserve: (() => void) | null = null;
    private frame: number | null = null;
    private lastDraw = 0;

    constructor(pool: PagePool) {
        this.pool = pool;
        this.root = el("div", "pool-viz");
        this.root.setAttribute("role", "status");
        this.root.setAttribute("aria-label", "Buffer pool");

        const chrome = el("div", "pool-viz__chrome");
        const close = el("button", "pool-viz__close", "\u2715");
        close.type = "button";
        close.title = "Hide (or type visualizeBufferPool again)";
        close.setAttribute("aria-label", "Hide the buffer pool");
        close.addEventListener("click", () => this.hide());
        chrome.append(el("span", "pool-viz__title", "Buffer pool"), close);

        this.body = el("div", "pool-viz__body");
        this.root.append(chrome, this.body);
    }

    get shown(): boolean {
        return this.unobserve !== null;
    }

    show() {
        if (this.shown) return;
        document.body.append(this.root);
        this.unobserve = this.pool.observe(() => this.schedule());
    }

    hide() {
        if (!this.shown) return;
        this.unobserve!();
        this.unobserve = null;
        if (this.frame !== null) cancelAnimationFrame(this.frame);
        this.frame = null;
        this.root.remove();
    }

    private schedule() {
        if (this.frame !== null) return;
        this.frame = requestAnimationFrame(() => {
            this.frame = null;
            const wait = this.lastDraw + REDRAW_MS - performance.now();
            if (wait > 0) {
                // Too soon: try again once the interval is up.
                setTimeout(() => this.schedule(), wait);
                return;
            }
            this.lastDraw = performance.now();
            this.draw(this.pool.state());
        });
    }

    private draw(state: PoolState) {
        const worker = state.worker;
        const client = new Set(state.client);
        const inflight = new Set(state.inflight);
        const compressing = new Set(worker?.compressing ?? []);
        const decompressing = new Set(worker?.decompressing ?? []);
        const clientRank = ranks(state.client);

        const caches = el("div", "pool-viz__caches");
        caches.append(
            ...cacheRows(
                "Main",
                state.client.length,
                state.clientCapacity,
                `${state.clientHits} hits \u00b7 ${state.clientMisses} misses \u00b7 ${state.inflight.length} in flight`
                    + (worker === null ? "" : ` \u00b7 ${worker.decompressions} decompressions`),
            ),
        );

        const bytes = el("div", "pool-viz__bytes");
        if (worker !== null) {
            const pages = (n: number) => `${n} page${n === 1 ? "" : "s"}`;
            const ratio = worker.compressedBytes === 0
                ? ""
                : ` \u00b7 ${(worker.compressedRawBytes / worker.compressedBytes).toFixed(0)}\u00d7 smaller`;
            const decoded = state.clientBytes + worker.compressingBytes;
            const transient = worker.compressingBytes === 0
                ? ""
                : ` + ${formatBytes(worker.compressingBytes)} compressing`;
            bytes.append(
                ...bytesRow(
                    "Uncompressed",
                    worker.compressedRawBytes + worker.compressingBytes,
                    pages(worker.stored.length),
                    "Every page stored, as it would take up decoded",
                ),
                ...bytesRow(
                    "Compressed",
                    worker.compressedBytes,
                    `${pages(worker.compressedPages)}${ratio}`,
                    "The compressed forms the pool holds",
                ),
                ...bytesRow(
                    "Active",
                    worker.compressedBytes + decoded,
                    `compressed + ${formatBytes(state.clientBytes)} main decoded${transient}`,
                    "Held now: the compressed forms, the main thread's decoded pages, and pages the worker has yet to compress",
                ),
            );
        }

        const legend = el("div", "pool-viz__legend");
        for (const [state, label] of Object.entries(STATES) as [CellState, string][]) {
            const item = el("span");
            item.append(cell(state), document.createTextNode(label));
            legend.append(item);
        }

        // Every page either side knows of, by trace and kind.
        const groups = new Map<string, { trace: number; kind: string; pages: Map<number, string> }>();
        for (const key of new Set([...(worker?.stored ?? []), ...state.client, ...state.inflight])) {
            const { trace, kind, index } = parseKey(key);
            const name = `${trace}/${kind}`;
            let group = groups.get(name);
            if (group === undefined) {
                group = { trace, kind, pages: new Map() };
                groups.set(name, group);
            }
            group.pages.set(index, key);
        }

        const children: HTMLElement[] = [caches];
        if (worker !== null) children.push(bytes);
        children.push(legend);
        const sorted = [...groups.values()].sort((a, b) =>
            a.trace - b.trace || a.kind.localeCompare(b.kind)
        );
        if (sorted.length === 0) children.push(el("div", "pool-viz__empty", "No pages yet."));
        for (const group of sorted) {
            const count = Math.max(...group.pages.keys()) + 1;
            const block = el("div", "pool-viz__group");
            const head = el("div", "pool-viz__group-head");
            head.append(
                el("span", "pool-viz__group-name", `Trace ${group.trace} \u00b7 ${group.kind}`),
                el("span", "pool-viz__group-count", `${count} page${count === 1 ? "" : "s"}`),
            );
            const grid = el("div", "pool-viz__grid");
            grid.style.gridTemplateColumns = `repeat(${COLUMNS}, 6px)`;
            for (let index = 0; index < count; index++) {
                const key = group.pages.get(index);
                const first = index * PAGE_CYCLES;
                const what = `Page ${index}, cycles ${first}\u2013${first + PAGE_CYCLES - 1}`;
                if (key === undefined) {
                    grid.append(cell("missing", `${what}\nnot stored`));
                    continue;
                }
                const where: CellState = client.has(key)
                    ? "client"
                    : inflight.has(key)
                    ? "inflight"
                    : compressing.has(key)
                    ? "compressing"
                    : "stored";
                const notes = [what];
                if (clientRank.has(key)) notes.push(`main LRU ${clientRank.get(key)} (1 = next out)`);
                if (inflight.has(key)) notes.push("requested from the pool");
                if (decompressing.has(key)) notes.push("being decompressed");
                if (compressing.has(key)) notes.push("being compressed");
                grid.append(cell(where, notes.join("\n")));
            }
            block.append(head, grid);
            children.push(block);
        }
        this.body.replaceChildren(...children);
    }
}

/**
 * Defines `visualizeBufferPool` on the window: reading it, as typing it in
 * the console does, shows the overlay for `pool` or hides it again.
 */
export function installPoolVisualizer(pool: PagePool) {
    let visualizer: PoolVisualizer | null = null;
    Object.defineProperty(window, "visualizeBufferPool", {
        configurable: true,
        get() {
            visualizer ??= new PoolVisualizer(pool);
            if (visualizer.shown) {
                visualizer.hide();
                return "Buffer pool visualizer hidden.";
            }
            visualizer.show();
            return "Buffer pool visualizer shown; type visualizeBufferPool again to hide it.";
        },
    });
}
