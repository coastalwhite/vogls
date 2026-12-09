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
import { el } from "../dom.ts";
import { EM_DASH, EN_DASH, LEFT_ARROW } from "../glyphs.ts";

const as_u32 = (v: number) => v >>> 0;
const as_i32 = (v: number) => v | 0;
const hex_u32 = (v: number) => `0x${as_u32(v).toString(16).padStart(8, "0")}`;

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

	/** Rendering epoch. Allows newer renders to win over slower renders. */
	private epoch = 0;

	constructor(ctx: ViewContext) {
		this.cycles = ctx.cycles;
		this.trace = ctx.trace;

		this.root = el("div", "ws-regs");
		this.caption = el("p", "ws-regs__caption");
		this.table = new Table([
			{ header: "Register", width: "5rem" },

			// Set explicit widths so that no reflows happen on value change.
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

	onTraceGrow(_trace: Trace, before: number): void {
		// Cycles before `before` were already there: a selection inside them
		// reads the same values as last time. One reaching further showed the
		// last cycle received instead, which has now moved on.
		if (this.cycles.end >= before) this.render();
	}

	private render(): void {
		// Whatever an earlier render is still waiting for is no longer wanted.
		const epoch = ++this.epoch;

		const trace = this.trace;
		if (trace === null) {
			this.caption.textContent = "No trace yet.";
			this.table.setMessage("No registers.");
			return;
		}

		const regs = dataOf(trace, "registers");
		if (regs === null) {
			this.caption.textContent = "This core does not report its register file.";
			this.table.setMessage("No registers.");
			return;
		}

		// We may not have the requested range.
		const { start, end } = this.cycles;
		const last = regs.cycles - 1;
		const reached = !trace.done && end > last ? last : null;

		Promise.all([registersAt(regs, end), registersAt(regs, start)]).then(
			([toValues, fromValues]) => {
				if (epoch !== this.epoch) return;

				this.show(regs, start, end, toValues, fromValues);
				if (reached !== null) {
					if (reached < 0) this.caption.textContent = `Cycle ${end} is not simulated yet`;
					else this.caption.textContent = `Cycle ${end} is not simulated yet ${EM_DASH} showing cycle ${reached}`;
				}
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
			const moved = from !== to;
			if (moved) changed += 1;

			let className = "";
			if (moved) className = "is-changed";
			else if (to !== 0) className = "is-set";

			const to_value = { text: hex_u32(to), title: `${as_i32(to)} (${as_u32(to)})`, className: "ws-regs__value" };
			const from_value = moved
				? { text: `${LEFT_ARROW} ${hex_u32(from)}`, title: `was ${as_i32(from)}`, className: "ws-regs__was" }
				: "";

			rows.push({ className, cells: [name, to_value, from_value] });
		}

		if (diff) this.caption.textContent = `Cycles ${start}${EN_DASH}${end} ${EM_DASH} ${changed === 0 ? "nothing changed" : `${changed} changed`}`;
		else this.caption.textContent = `Values at cycle ${start}`;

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
