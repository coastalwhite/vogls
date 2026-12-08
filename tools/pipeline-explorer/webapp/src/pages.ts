/**
 * How views read the cycle-by-cycle data of a trace: page by page, out of the
 * page pool. Nothing else touches the pool's pages.
 *
 * - `peekPipelinePages` is for drawing a frame: it answers at once with the
 *   pages already on this thread, and asks for the rest.
 * - `fetchPipelinePages` waits for every page in a range.
 * - `foldPipelinePages` reduces each page in a range to a summary without
 *   holding them all at once, and remembers the summaries of whole pages.
 * - `registersAt` reads the register file at one cycle.
 */
import { MissingPage, pagePool } from "./pool/pool.ts";
import type { PipelineData, RegistersData } from "./types.ts";
import { PAGE_CYCLES, PAGE_SHIFT } from "./types.ts";

/**
 * One page of pipeline data, cut down to the cycles a caller asked for.
 * Entries `lo..hi` of every stage array are in range; entry `k` is cycle
 * `start + k`.
 */
export type PipelinePageSlice = {
    /** Which page this is. */
    index: number;
    /** The cycle of entry 0. */
    start: number;
    lo: number;
    hi: number;
    /** Whether `lo..hi` is all of the page. */
    whole: boolean;
    /**
     * One array per stage. An entry is the slot the stage held: `0` when
     * idle, `n` for instruction `n - 1`.
     */
    stages: Uint32Array[];
};

type Span = Omit<PipelinePageSlice, "stages">;

/** The pages covering cycles `from..to` (half-open) of the cycles received. */
function spans(cycles: number, from: number, to: number): Span[] {
    const lo = Math.max(0, Math.floor(from));
    const hi = Math.min(cycles, Math.ceil(to));
    const out: Span[] = [];
    if (lo >= hi) return out;
    for (let index = lo >>> PAGE_SHIFT; index <= (hi - 1) >>> PAGE_SHIFT; index++) {
        const start = index << PAGE_SHIFT;
        const length = Math.min(PAGE_CYCLES, cycles - start);
        const pageLo = Math.max(lo, start) - start;
        const pageHi = Math.min(hi, start + length) - start;
        out.push({
            index,
            start,
            lo: pageLo,
            hi: pageHi,
            whole: pageLo === 0 && pageHi === length,
        });
    }
    return out;
}

function pipelineKey(pipeline: PipelineData, index: number) {
    return { trace: pipeline.trace, kind: "pipeline" as const, index };
}

/**
 * The pages covering cycles `from..to` that this thread already has, in
 * order. The others are asked of the pool; `pagePool.subscribe` hears when
 * they come in, so the caller can draw again. `complete` is false when any
 * page was left out.
 */
export function peekPipelinePages(
    pipeline: PipelineData,
    from: number,
    to: number,
): { pages: PipelinePageSlice[]; complete: boolean } {
    const pages: PipelinePageSlice[] = [];
    let complete = true;
    for (const span of spans(pipeline.cycles, from, to)) {
        const stages = pagePool.peek(pipelineKey(pipeline, span.index));
        if (stages === undefined) complete = false;
        else pages.push({ ...span, stages });
    }
    return { pages, complete };
}

/**
 * Every page covering cycles `from..to`, in order. They are all held until
 * the caller lets go, so keep the range to what will be used together.
 */
export function fetchPipelinePages(
    pipeline: PipelineData,
    from: number,
    to: number,
): Promise<PipelinePageSlice[]> {
    return Promise.all(
        spans(pipeline.cycles, from, to).map(async (span) => ({
            ...span,
            stages: await pagePool.get(pipelineKey(pipeline, span.index)),
        })),
    );
}

/** Pages asked of the pool at once while folding. */
const FOLD_WINDOW = 8;

/**
 * The summaries `foldPipelinePages` made of whole pages of one trace. Pages
 * never change once they arrive, so neither does a whole page's summary.
 */
export type PageMemo<S> = { trace: number; whole: Map<number, S> };

export function pageMemo<S>(): PageMemo<S> {
    return { trace: -1, whole: new Map() };
}

/**
 * `summarize` applied to each page covering cycles `from..to`, in page order.
 *
 * Pages are fetched a few at a time and let go once summarized, so a range of
 * any length fits. The summary of a page covered whole goes into `memo` and is
 * not computed again; `memo` starts over when the trace changes. A caller
 * whose `summarize` changes for other reasons must start a new memo.
 */
export async function foldPipelinePages<S>(
    pipeline: PipelineData,
    from: number,
    to: number,
    memo: PageMemo<S>,
    summarize: (page: PipelinePageSlice) => S,
): Promise<S[]> {
    if (memo.trace !== pipeline.trace) {
        memo.trace = pipeline.trace;
        memo.whole.clear();
    }
    const all = spans(pipeline.cycles, from, to);
    const out: S[] = new Array(all.length);
    const todo: number[] = [];
    for (const [i, span] of all.entries()) {
        const known = span.whole ? memo.whole.get(span.index) : undefined;
        if (known !== undefined) out[i] = known;
        else todo.push(i);
    }

    let next = 0;
    const lane = async () => {
        while (next < todo.length) {
            const i = todo[next++];
            const span = all[i];
            const stages = await pagePool.get(pipelineKey(pipeline, span.index));
            const summary = summarize({ ...span, stages });
            if (span.whole) memo.whole.set(span.index, summary);
            out[i] = summary;
        }
    };
    await Promise.all(Array.from({ length: Math.min(FOLD_WINDOW, todo.length) }, lane));
    return out;
}

/**
 * The value of every register at `cycle`, in register order: one page is
 * fetched, and each register found in it by a binary search over its change
 * list. Past the cycles received the registers keep their last values; with
 * no cycles at all they read zero.
 */
export async function registersAt(regs: RegistersData, cycle: number): Promise<Uint32Array> {
    const out = new Uint32Array(regs.names.length);
    const pages = Math.ceil(regs.cycles / PAGE_CYCLES);
    if (pages === 0) return out;
    const want = Math.max(0, Math.floor(cycle));
    const page = await pagePool.get({
        trace: regs.trace,
        kind: "registers",
        index: Math.min(want >>> PAGE_SHIFT, pages - 1),
    });
    for (let reg = 0; reg < out.length; reg++) {
        const at = page.changeCycles[reg];
        const values = page.values[reg];
        if (at === undefined || values === undefined) continue;
        let lo = 0;
        let hi = at.length - 1;
        let found = -1;
        while (lo <= hi) {
            const mid = (lo + hi) >>> 1;
            if (at[mid] <= want) {
                found = mid;
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        if (found >= 0) out[reg] = values[found];
    }
    return out;
}

/**
 * For a view whose page request failed. A page goes missing when its trace
 * was replaced while it was on its way, and the view will hear of the new
 * trace, so that is not an error; anything else is reported.
 */
export function onPageError(err: unknown) {
    if (err instanceof MissingPage) return;
    console.error("reading trace pages failed:", err);
}
