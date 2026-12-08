import { dataOf } from "../types.ts";
import type { RegistersData } from "../types.ts";
import { onPageError, registersAt } from "../pages.ts";
import type { Trace } from "../types.ts";
import { Table } from "../table.ts";
import type { Row as TableRow } from "../table.ts";
import type {
    CycleRange,
    ViewContext,
    ViewInstance,
    ViewSpec,
} from "../layout/types.ts";

function el<K extends keyof HTMLElementTagNameMap>(
    tag: K,
    className?: string,
): HTMLElementTagNameMap[K] {
    const node = document.createElement(tag);
    if (className !== undefined) node.className = className;
    return node;
}

const hex = (v: number) => `0x${(v >>> 0).toString(16).padStart(8, "0")}`;

/** Signed reading, which is what most RISC-V values are meant as. */
const dec = (v: number) => (v | 0).toString();

/**
 * The register file: its values at the selected cycle, or what changed across
 * the selection when a span is picked.
 */
export class RegistersView implements ViewInstance {
    readonly root: HTMLElement;
    readonly title = "Registers";

    private readonly caption: HTMLElement;
    private readonly table: Table;

    private trace: Trace | null = null;
    private cycles: CycleRange;
    /** Counts renders, so a slow one cannot show over a newer one. */
    private ticket = 0;

    constructor(ctx: ViewContext) {
        this.cycles = ctx.cycles;
        this.trace = ctx.trace;

        this.root = el("div", "ws-regs");
        this.caption = el("p", "ws-regs__caption");
        // The third column stays even at a single cycle, so switching between
        // a value and a difference does not reflow the first two.
        this.table = new Table([
            { header: "Register", width: "5rem" },
            { header: "Value", align: "right", numeric: true, width: "8rem" },
            { header: "Previous", align: "right", numeric: true, width: "9rem" },
        ]);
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

    private render(): void {
        // Whatever an earlier render is still waiting for is no longer wanted.
        const ticket = ++this.ticket;
        const regs = dataOf(this.trace, "registers");
        if (regs === null) {
            this.caption.textContent = this.trace === null
                ? "No trace yet."
                : "This core does not report its register file.";
            this.table.setMessage("No registers.");
            return;
        }

        // One page for each end of the selection, read once for every
        // register. Until they come in, the values shown before stay up.
        const { start, end } = this.cycles;
        Promise.all([registersAt(regs, end), registersAt(regs, start)]).then(
            ([toValues, fromValues]) => {
                if (ticket === this.ticket) this.show(regs, start, end, toValues, fromValues);
            },
            onPageError,
        );
    }

    private show(
        regs: RegistersData,
        start: number,
        end: number,
        toValues: Uint32Array,
        fromValues: Uint32Array,
    ): void {
        const diff = end > start;
        const rows: TableRow[] = [];
        let changed = 0;
        for (const [i, name] of regs.names.entries()) {
            const to = toValues[i];
            const from = fromValues[i];
            const moved = diff && from !== to;
            if (moved) changed += 1;

            // Every register stays on screen; only the movers are called out.
            rows.push({
                className: moved ? "is-changed" : to !== 0 ? "is-set" : "",
                cells: [
                    name,
                    { text: hex(to), title: `${dec(to)} (${to >>> 0})`, className: "ws-regs__value" },
                    moved
                        ? { text: `\u2190 ${hex(from)}`, title: `was ${dec(from)}`, className: "ws-regs__was" }
                        : "",
                ],
            });
        }

        // A run in flight has not got there yet: the values shown are the
        // last ones it reported, not the ones at the cycle.
        const ahead = this.trace !== null && !this.trace.done && end >= this.trace.cycles;
        this.caption.textContent = ahead
            ? `Cycle ${end} is not simulated yet`
            : diff
            ? `Cycles ${start}\u2013${end} \u2014 ${
                changed === 0 ? "nothing changed" : `${changed} changed`
            }`
            : `Values at cycle ${start}`;
        this.table.setRows(rows);
    }

    destroy(): void {
        this.root.remove();
    }
}

export const registersSpec: ViewSpec = {
    type: "registers",
    label: "Registers",
    create: (_view: unknown, ctx: ViewContext) => new RegistersView(ctx),
};
