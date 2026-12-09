import { EMPTY_PIPELINE, dataOf } from "../types.ts";
import type { PageMemo } from "../pages.ts";
import { foldPipelinePages, onPageError, pageMemo } from "../pages.ts";
import type { PipelineData, SymbolsData, Trace } from "../types.ts";
import { Table } from "../table.ts";
import type { Column, Row as TableRow } from "../table.ts";
import type {
    CycleRange,
    ViewContext,
    ViewInstance,
    ViewSpec,
} from "../layout/types.ts";
import { el } from "../dom.ts";
import { EM_DASH, EN_DASH } from "../glyphs.ts";

/** A symbol and the slice of `.text` it owns, up to the next symbol. */
type Region = {
    name: string;
    global: boolean;
    from: number;
    to: number;
    /** Index into `regions` of the global this one sits under, or -1. */
    parent: number;
};

/** Regions for `.text` symbols, in address order, each ending at the next. */
function regionsOf(syms: SymbolsData, textEnd: number): Region[] {
    const regions: Region[] = [];
    for (const [i, name] of syms.names.entries()) {
        if (syms.sections[i] !== ".text") continue;
        regions.push({
            name,
            global: syms.globals[i] === 1,
            from: syms.addresses[i] >>> 0,
            to: 0,
            parent: -1,
        });
    }
    regions.sort((a, b) => a.from - b.from);
    for (const [i, r] of regions.entries()) {
        r.to = i + 1 < regions.length ? regions[i + 1].from : Math.max(textEnd, r.from);
    }
    // A label belongs to the last global at or before it; labels ahead of the
    // first global stand on their own.
    let current = -1;
    for (const [i, r] of regions.entries()) {
        if (r.global) current = i;
        else r.parent = current;
    }
    return regions;
}

/**
 * The region each slot's instruction falls in, or -1, for slots
 * `0..numInstructions`. Slot 0, an idle stage, is in none.
 */
function regionOfSlots(
    pipeline: PipelineData,
    regions: Region[],
    numInstructions: number,
): Int32Array {
    const table = new Int32Array(numInstructions + 1).fill(-1);
    // Regions are contiguous and sorted, so the slots walk through them in
    // order.
    let r = -1;
    for (let slot = 1; slot <= numInstructions; slot++) {
        const addr = pipeline.textAddr + 4 * (slot - 1);
        while (r + 1 < regions.length && addr >= regions[r + 1].from) r += 1;
        if (r >= 0 && addr < regions[r].to) table[slot] = r;
    }
    return table;
}

/**
 * Per-region, per-stage cycle counts over `range`, page by page. `memo` keeps
 * the counts of whole pages; they depend on nothing but the trace, whose
 * symbols and program are fixed.
 */
async function tally(
    pipeline: PipelineData,
    regions: Region[],
    numInstructions: number,
    range: CycleRange,
    memo: PageMemo<number[][]>,
): Promise<number[][]> {
    const counts = regions.map(() => pipeline.keys.map(() => 0));
    if (regions.length === 0 || pipeline.cycles === 0) return counts;

    const last = pipeline.cycles - 1;
    const from = Math.max(0, Math.min(range.start, last));
    const to = Math.max(from, Math.min(range.end, last));
    const regionOf = regionOfSlots(pipeline, regions, numInstructions);

    const perPage = await foldPipelinePages(pipeline, from, to + 1, memo, (page) => {
        const own = regions.map(() => pipeline.keys.map(() => 0));
        for (const [stage, cells] of page.stages.entries()) {
            for (let k = page.lo; k < page.hi; k++) {
                // Slots past the program belong to no region, like idle ones.
                const r = regionOf[cells[k]] ?? -1;
                if (r >= 0) own[r][stage] += 1;
            }
        }
        return own;
    });
    for (const own of perPage) {
        for (const [r, row] of own.entries()) {
            for (const [stage, n] of row.entries()) counts[r][stage] += n;
        }
    }
    return counts;
}

/** Cycles each symbol occupied every pipeline stage, globals first. */
export class ProfileView implements ViewInstance {
    readonly root: HTMLElement;
    readonly title = "Symbol Profile";

    private readonly caption: HTMLElement;
    private readonly table: Table;
    private trace: Trace | null = null;
    private cycles: CycleRange;
    /** Globals whose labels are unfolded. Ephemeral, per view. */
    private expanded = new Set<string>();
    /** Counts renders, so a slow one cannot show over a newer one. */
    private epoch = 0;
    /** Per-page counts of whole pages, kept across renders. */
    private readonly memo = pageMemo<number[][]>();

    constructor(ctx: ViewContext) {
        this.trace = ctx.trace;
        this.cycles = ctx.cycles;
        this.root = el("div", "ws-prof");
        this.caption = el("p", "ws-prof__caption");
        this.table = new Table([]);
        this.root.append(this.caption, this.table.element);
        this.render();
    }

    onCycleChange(cycles: CycleRange): void {
        this.cycles = cycles;
        this.render();
    }

    onTraceChange(trace: Trace): void {
        this.trace = trace;
        this.render();
    }

    onTraceGrow(_trace: Trace, before: number): void {
        // All the data stays the same.
        const { start, end } = this.cycles;
        if (start !== end && end < before) return;

        this.render();
    }

    private render(): void {
        // Whatever an earlier render is still waiting for is no longer wanted.
        this.epoch += 1;
        const pipeline = dataOf(this.trace, "pipeline") ?? EMPTY_PIPELINE;
        const syms = dataOf(this.trace, "symbols");

        const columns: Column[] = [
            // Cycles summed over every stage: one instruction can occupy
            // several at once, so this is stage-cycles, not wall cycles. The
            // percentage is this symbol's share of all of them, which makes
            // the top-level rows add up to 100%.
            { header: "Total", align: "right", numeric: true, width: "7rem" },
            { header: "Symbol", width: "9rem" },
            ...pipeline.keys.map((key): Column => ({
                header: key,
                align: "right",
                numeric: true,
                width: "7rem",
            })),
        ];
        this.table.setColumns(columns);

        if (syms === null || pipeline.cycles === 0) {
            this.caption.textContent = this.trace === null
                ? "No trace yet."
                : "Needs both pipeline and symbol data.";
            this.table.setMessage("Nothing to profile.");
            return;
        }

        const instructions = this.trace?.instructions.length ?? 0;
        const regions = regionsOf(syms, pipeline.textAddr + 4 * instructions);

        // Profiling one cycle says almost nothing, so a collapsed selection
        // means the whole run rather than a single-cycle snapshot.
        const last = pipeline.cycles - 1;
        const whole = this.cycles.start === this.cycles.end;
        const from = whole ? 0 : Math.max(0, Math.min(this.cycles.start, last));
        const to = whole ? last : Math.max(from, Math.min(this.cycles.end, last));
        const span = to - from + 1;
        // The pages come from the pool; until they have, the table shown
        // before stays up rather than blinking out.
        const epoch = this.epoch;
        tally(pipeline, regions, instructions, { start: from, end: to }, this.memo).then(
            (counts) => {
                if (epoch !== this.epoch) return;
                this.show(regions, counts, span, whole, from, to);
            },
            onPageError,
        );
    }

    private show(
        regions: Region[],
        counts: number[][],
        span: number,
        whole: boolean,
        from: number,
        to: number,
    ): void {

        this.caption.textContent = whole
            ? `Whole program ${EM_DASH} ${span} cycle${span === 1 ? "" : "s"}${
                this.trace?.done === false ? " so far" : ""
            }`
            : `${span} cycle${span === 1 ? "" : "s"} (${from}${EN_DASH}${to})`;

        // A global covers its own labels, which are listed under it.
        const rolled = regions.map((region, i) => {
            const own = counts[i].slice();
            if (region.parent < 0) {
                for (const [j, child] of regions.entries()) {
                    if (child.parent === i) {
                        for (const [stage, n] of counts[j].entries()) own[stage] += n;
                    }
                }
            }
            return own;
        });
        const totals = rolled.map((own) => own.reduce((sum, n) => sum + n, 0));
        const allCycles = counts.reduce(
            (sum, row) => sum + row.reduce((a, b) => a + b, 0),
            0,
        );

        const cell = (value: number, of: number) => {
            if (value === 0) return { text: EN_DASH, className: "is-zero" };
            const pct = of === 0 ? 0 : Math.round((value / of) * 1000) / 10;
            return { text: `${value} (${pct}%)` };
        };

        const rowFor = (i: number, isChild: boolean): TableRow => {
            const region = regions[i];
            const hasChildren = regions.some((r) => r.parent === i);
            const open = this.expanded.has(region.name);
            return {
                className: region.global ? "is-global" : isChild ? "is-child" : "",
                treeColumn: 1,
                depth: isChild ? 1 : 0,
                fold: hasChildren
                    ? {
                        open,
                        label: `${open ? "Hide" : "Show"} labels in ${region.name}`,
                        onToggle: () => {
                            if (open) this.expanded.delete(region.name);
                            else this.expanded.add(region.name);
                            this.render();
                        },
                    }
                    : undefined,
                cells: [
                    {
                        ...cell(totals[i], allCycles),
                        className: totals[i] === 0 ? "is-zero" : "ws-prof__total",
                    },
                    {
                        text: region.name,
                        title: region.name,
                        className: "ws-prof__name",
                    },
                    ...rolled[i].map((value) => cell(value, span)),
                ],
            };
        };

        // Costliest first, at both levels.
        const byTotal = (a: number, b: number) => totals[b] - totals[a];
        const rows: TableRow[] = [];
        const top = regions.map((_, i) => i).filter((i) => regions[i].parent < 0);
        for (const i of top.sort(byTotal)) {
            rows.push(rowFor(i, false));
            if (!this.expanded.has(regions[i].name)) continue;
            const children = regions
                .map((_, j) => j)
                .filter((j) => regions[j].parent === i)
                .sort(byTotal);
            for (const j of children) rows.push(rowFor(j, true));
        }
        this.table.setRows(rows);
    }

    destroy(): void {
        this.root.remove();
    }
}

export const profileSpec: ViewSpec = {
    type: "profile",
    label: "Symbol Profile",
    create: (_view: unknown, ctx: ViewContext) => new ProfileView(ctx),
};
