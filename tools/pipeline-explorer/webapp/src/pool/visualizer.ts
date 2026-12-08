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

/**
 * Sets the text of a node made by `el`, changing its text node in place
 * rather than replacing it, and only when it differs. A redraw that changes
 * nothing then touches nothing.
 */
function setText(node: HTMLElement, text: string) {
    const first = node.firstChild;
    if (first instanceof Text && first === node.lastChild) {
        if (first.data !== text) first.data = text;
    } else if (node.textContent !== text) {
        node.textContent = text;
    }
}

function setTitle(node: HTMLElement, title: string) {
    if (node.title !== title) node.title = title;
}

function cell(state: CellState | "missing", title?: string): HTMLElement {
    const node = el("div", "pool-viz__cell");
    node.dataset.state = state;
    if (title !== undefined) node.title = title;
    return node;
}

/** A row of the bytes table: what is counted, how much, and of what. */
class BytesRow {
    readonly nodes: HTMLElement[];
    private readonly num = el("span", "pool-viz__num", "");
    private readonly note = el("span", "pool-viz__note", "");

    constructor(name: string, title: string) {
        const label = el("span", "pool-viz__name", name);
        label.title = title;
        this.nodes = [label, this.num, this.note];
    }

    update(bytes: number, note: string) {
        setText(this.num, formatBytes(bytes));
        setText(this.note, note);
    }
}

/** The grid of one trace and kind, whose cells are kept from draw to draw. */
class GroupBlock {
    readonly root = el("div", "pool-viz__group");
    private readonly name = el("span", "pool-viz__group-name", "");
    private readonly count = el("span", "pool-viz__group-count", "");
    private readonly grid = el("div", "pool-viz__grid");
    private readonly cells: HTMLElement[] = [];

    constructor(trace: number, kind: string) {
        setText(this.name, `Trace ${trace} \u00b7 ${kind}`);
        const head = el("div", "pool-viz__group-head");
        head.append(this.name, this.count);
        this.grid.style.gridTemplateColumns = `repeat(${COLUMNS}, 6px)`;
        this.root.append(head, this.grid);
    }

    /** Fits the grid to `count` cells, adding or removing only the difference. */
    resize(count: number) {
        setText(this.count, `${count} page${count === 1 ? "" : "s"}`);
        if (count > this.cells.length) {
            const added: HTMLElement[] = [];
            while (this.cells.length + added.length < count) added.push(cell("missing"));
            this.cells.push(...added);
            this.grid.append(...added);
        } else {
            for (const node of this.cells.splice(count)) node.remove();
        }
    }

    set(index: number, state: CellState | "missing", title: string) {
        const node = this.cells[index];
        if (node.dataset.state !== state) node.dataset.state = state;
        setTitle(node, title);
    }
}

class PoolVisualizer {
    private readonly pool: PagePool;
    private readonly root: HTMLElement;
    private unobserve: (() => void) | null = null;
    private frame: number | null = null;
    private lastDraw = 0;

    // Built once; `draw` only changes what differs.
    private readonly meterFill = el("span");
    private readonly mainNum = el("span", "pool-viz__num", "");
    private readonly mainCounters = el("span", "pool-viz__counters", "");
    private readonly bytes = el("div", "pool-viz__bytes");
    private readonly uncompressed = new BytesRow("Uncompressed", "Every page stored, as it would take up decoded");
    private readonly compressed = new BytesRow("Compressed", "The compressed forms the pool holds");
    private readonly active = new BytesRow(
        "Active",
        "Held now: the compressed forms, the main thread's decoded pages, and pages the worker has yet to compress",
    );
    private readonly empty = el("div", "pool-viz__empty", "No pages yet.");
    private readonly groupList = el("div", "pool-viz__groups");
    /** Group blocks by `trace/kind`, and the order they are in now. */
    private readonly groups = new Map<string, GroupBlock>();
    private order: string[] = [];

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

        const caches = el("div", "pool-viz__caches");
        const meter = el("div", "pool-viz__meter");
        meter.append(this.meterFill);
        caches.append(el("span", "pool-viz__name", "Main"), meter, this.mainNum, this.mainCounters);

        this.bytes.append(...this.uncompressed.nodes, ...this.compressed.nodes, ...this.active.nodes);
        this.bytes.hidden = true;

        const legend = el("div", "pool-viz__legend");
        for (const [state, label] of Object.entries(STATES) as [CellState, string][]) {
            const item = el("span");
            item.append(cell(state), document.createTextNode(label));
            legend.append(item);
        }

        const body = el("div", "pool-viz__body");
        body.append(caches, this.bytes, legend, this.empty, this.groupList);
        this.root.append(chrome, body);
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

        const capacity = state.clientCapacity;
        const width = capacity === null ? "0" : `${Math.min(100, (state.client.length / capacity) * 100)}%`;
        if (this.meterFill.style.width !== width) this.meterFill.style.width = width;
        setText(this.mainNum, capacity === null ? "\u2013" : `${state.client.length}/${capacity}`);
        setText(
            this.mainCounters,
            `${state.clientHits} hits \u00b7 ${state.clientMisses} misses \u00b7 ${state.inflight.length} in flight`
                + (worker === null ? "" : ` \u00b7 ${worker.decompressions} decompressions`),
        );

        if (this.bytes.hidden !== (worker === null)) this.bytes.hidden = worker === null;
        if (worker !== null) {
            const pages = (n: number) => `${n} page${n === 1 ? "" : "s"}`;
            const ratio = worker.compressedBytes === 0
                ? ""
                : ` \u00b7 ${(worker.compressedRawBytes / worker.compressedBytes).toFixed(0)}\u00d7 smaller`;
            const decoded = state.clientBytes + worker.compressingBytes;
            const transient = worker.compressingBytes === 0
                ? ""
                : ` + ${formatBytes(worker.compressingBytes)} compressing`;
            this.uncompressed.update(worker.compressedRawBytes + worker.compressingBytes, pages(worker.stored.length));
            this.compressed.update(worker.compressedBytes, `${pages(worker.compressedPages)}${ratio}`);
            this.active.update(
                worker.compressedBytes + decoded,
                `compressed + ${formatBytes(state.clientBytes)} main decoded${transient}`,
            );
        }

        // Every page either side knows of, by trace and kind.
        const found = new Map<string, { trace: number; kind: string; pages: Map<number, string> }>();
        for (const key of new Set([...(worker?.stored ?? []), ...state.client, ...state.inflight])) {
            const { trace, kind, index } = parseKey(key);
            const name = `${trace}/${kind}`;
            let group = found.get(name);
            if (group === undefined) {
                group = { trace, kind, pages: new Map() };
                found.set(name, group);
            }
            group.pages.set(index, key);
        }
        const sorted = [...found.entries()].sort(([, a], [, b]) =>
            a.trace - b.trace || a.kind.localeCompare(b.kind)
        );
        if (this.empty.hidden !== (sorted.length > 0)) this.empty.hidden = sorted.length > 0;

        for (const [name, group] of sorted) {
            let block = this.groups.get(name);
            if (block === undefined) {
                block = new GroupBlock(group.trace, group.kind);
                this.groups.set(name, block);
            }
            const count = Math.max(...group.pages.keys()) + 1;
            block.resize(count);
            for (let index = 0; index < count; index++) {
                const key = group.pages.get(index);
                const first = index * PAGE_CYCLES;
                const what = `Page ${index}, cycles ${first}\u2013${first + PAGE_CYCLES - 1}`;
                if (key === undefined) {
                    block.set(index, "missing", `${what}\nnot stored`);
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
                block.set(index, where, notes.join("\n"));
            }
        }

        // Groups gone from the pool go; the rest are moved only if their order changed.
        const order = sorted.map(([name]) => name);
        for (const name of this.order) {
            if (!found.has(name)) {
                this.groups.get(name)!.root.remove();
                this.groups.delete(name);
            }
        }
        const kept = this.order.filter((name) => found.has(name));
        const appended = order.length >= kept.length
            && kept.every((name, i) => order[i] === name);
        if (appended) {
            for (const name of order.slice(kept.length)) this.groupList.append(this.groups.get(name)!.root);
        } else {
            this.groupList.replaceChildren(...order.map((name) => this.groups.get(name)!.root));
        }
        this.order = order;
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
