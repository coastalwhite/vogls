import { colors } from "../colors.ts";
import type { PipelineData, Trace } from "../types.ts";
import { EMPTY_PIPELINE, dataOf } from "../types.ts";
import type { PageMemo } from "../pages.ts";
import { foldPipelinePages, onPageError, pageMemo } from "../pages.ts";
import type {
    CycleRange,
    ViewContext,
    ViewInstance,
    ViewSpec,
} from "../layout/types.ts";
import { cycleCount } from "../layout/types.ts";
import { el } from "../dom.ts";
import { EM_DASH } from "../glyphs.ts";

/**
 * Per stage, the percentage of the cycles in `range` it held an instruction.
 * Each page in range is counted once for every stage; `memo` keeps the
 * counts of whole pages.
 */
async function occupancy(
    pipeline: PipelineData,
    range: CycleRange,
    memo: PageMemo<number[]>,
): Promise<number[]> {
    const busy = pipeline.keys.map(() => 0);
    const last = pipeline.cycles - 1;
    if (last < 0) return busy;
    const from = Math.max(0, Math.min(range.start, last));
    const to = Math.max(from, Math.min(range.end, last));
    const perPage = await foldPipelinePages(pipeline, from, to + 1, memo, (page) =>
        page.stages.map((cells) => {
            let n = 0;
            for (let k = page.lo; k < page.hi; k++) {
                if (cells[k] !== 0) n += 1;
            }
            return n;
        })
    );
    for (const counts of perPage) {
        for (const [stage, n] of counts.entries()) busy[stage] += n;
    }
    return busy.map((n) => Math.round((n / (to - from + 1)) * 10000) / 100);
}

/** Selected cycles and per-stage occupancy across them. */
export class StatsView implements ViewInstance {
    readonly root: HTMLElement;
    readonly title = "Pipeline Statistics";

    private readonly ctx: ViewContext;
    private readonly label: HTMLElement;
    private readonly startInput: HTMLInputElement;
    private readonly endInput: HTMLInputElement;
    private readonly cycleTotal: HTMLElement;
    private readonly span: HTMLElement;
    private readonly stages: HTMLElement;

    private trace: Trace | null = null;
    /** Counts renders, so a slow one cannot show over a newer one. */
    private ticket = 0;
    /** Per-page stage counts of whole pages, kept across renders. */
    private readonly memo = pageMemo<number[]>();
    private cycles: CycleRange;

    constructor(ctx: ViewContext) {
        this.ctx = ctx;
        this.cycles = ctx.cycles;
        this.root = el("div", "ws-stats");

        const cycle = el("div", "ws-stats__cycle");
        this.label = el("span", "ws-stats__label");
        this.startInput = this.cycleInput("Start cycle");
        const dash = el("span", "ws-stats__dash");
        dash.textContent = "–";
        this.endInput = this.cycleInput("End cycle");
        const sep = el("span", "ws-stats__sep");
        sep.textContent = "/";
        this.cycleTotal = el("span", "ws-stats__total");
        cycle.append(
            this.label,
            this.startInput,
            dash,
            this.endInput,
            sep,
            this.cycleTotal,
        );

        this.span = el("div", "ws-stats__span");
        this.stages = el("div", "ws-stats__stages");
        this.root.append(cycle, this.span, this.stages);

        this.trace = ctx.trace;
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
        // The header follows the trace's length whatever is selected. The
        // occupancy changes only for the whole run (a collapsed selection) or
        // a range reaching into the new cycles.
        const { start, end } = this.cycles;
        this.render(start === end || end >= before);
    }

    private cycleInput(label: string): HTMLInputElement {
        const input = el("input", "ws-stats__input");
        input.type = "number";
        input.min = "0";
        input.step = "1";
        input.setAttribute("aria-label", label);
        // `change`, not `input`: committing per keystroke would select cycle 1
        // on the way to typing 12.
        input.addEventListener("change", () => this.commit(input));
        return input;
    }

    /** Reads both boxes back, clamped to the trace, and selects the result. */
    private commit(edited: HTMLInputElement): void {
        if (this.trace === null) return;
        const last = (dataOf(this.trace, "pipeline")?.cycles ?? 0) - 1;
        const read = (input: HTMLInputElement, fallback: number): number => {
            const v = input.valueAsNumber;
            return Number.isFinite(v)
                ? Math.min(Math.max(Math.round(v), 0), last)
                : fallback;
        };
        let start = read(this.startInput, this.cycles.start);
        let end = read(this.endInput, this.cycles.end);
        // Pushing the other end along beats refusing to move, which is what
        // the share panel's range controls already do.
        if (edited === this.startInput && start > end) end = start;
        if (edited === this.endInput && end < start) start = end;
        this.ctx.selectCycles({ start, end });
    }

    /** `fold`: recount the occupancy too, not just refresh the header. */
    private render(fold = true): void {
        const { start, end } = this.cycles;
        const ranged = end > start;
        const total = dataOf(this.trace, "pipeline")?.cycles ?? 0;
        // Occupancy over a single cycle is only ever 0% or 100%, so a
        // collapsed selection is measured over the whole run instead. The
        // boxes still show the cycle that is selected.
        const over = ranged ? this.cycles : { start: 0, end: Math.max(0, total - 1) };
        this.label.textContent = ranged ? "Cycles" : "Cycle";
        this.cycleTotal.textContent = total.toString();

        const max = Math.max(0, total - 1).toString();
        for (const [input, value] of [
            [this.startInput, start],
            [this.endInput, end],
        ] as const) {
            input.max = max;
            input.disabled = this.trace === null;
            // Never overwrite the box being typed into.
            if (document.activeElement !== input) {
                input.value = value.toString();
            }
        }
        // Only meaningful for a span; a single cycle already reads as one.
        this.span.textContent = ranged
            ? `${cycleCount(this.cycles)} cycles selected`
            : total === 0
            ? ""
            : `whole program ${EM_DASH} ${total} cycle${total === 1 ? "" : "s"}${
                this.trace?.done === false ? " so far" : ""
            }`;
        this.span.hidden = this.span.textContent === "";
        if (!fold) return;

        const ticket = ++this.ticket;
        if (this.trace === null) {
            const hint = el("p", "ws-stats__hint");
            hint.textContent = "No trace yet.";
            this.stages.replaceChildren(hint);
            return;
        }

        // The pages come from the pool; until they have, the numbers shown
        // before stay up rather than blinking out.
        const pipeline = dataOf(this.trace, "pipeline") ?? EMPTY_PIPELINE;
        occupancy(pipeline, over, this.memo).then(
            (percent) => {
                if (ticket === this.ticket) this.showStages(pipeline, percent);
            },
            onPageError,
        );
    }

    private showStages(pipeline: PipelineData, percent: number[]) {
        const rows: HTMLElement[] = [];
        for (const [i, key] of pipeline.keys.entries()) {
            const row = el("div", "ws-stats__stage");
            const swatch = el("span", "ws-stats__swatch");
            swatch.style.backgroundColor = colors[i];
            const name = el("span", "ws-stats__name");
            name.textContent = key;
            const pct = el("span", "ws-stats__pct");
            pct.textContent = `${percent[i]}%`;
            row.append(swatch, name, pct);
            rows.push(row);
        }
        this.stages.replaceChildren(...rows);
    }

    destroy(): void {
        this.root.remove();
    }
}

export const statsSpec: ViewSpec = {
    type: "stats",
    label: "Pipeline Statistics",
    create: (_view: unknown, ctx: ViewContext) => new StatsView(ctx),
};
