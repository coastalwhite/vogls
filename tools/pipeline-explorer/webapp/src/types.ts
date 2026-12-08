/** Mirrors `DataPoints` in the Rust: which data a run should collect. */
export const DATA_POINTS = {
	pipeline: 1 << 0,
	registers: 1 << 1,
	symbols: 1 << 2,
} as const;

export const ALL_DATA_POINTS =
	DATA_POINTS.pipeline | DATA_POINTS.registers | DATA_POINTS.symbols;

/** Mirrors `PAGE_CYCLES` in the Rust: cycles in every page but the last. */
export const PAGE_CYCLES = 4096;
const PAGE_SHIFT = 12;

export type PipelineData = {
	kind: "pipeline";
	/**
	 * Per page, one array per stage with one slot per cycle of the page.
	 * Read through `pipelinePages`.
	 */
	pages: Uint32Array[][];
	keys: string[];
	cycles: number;
	/** Address of slot 1, so a slot maps back to a symbol's address. */
	textAddr: number;
};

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
	/**
	 * One array per stage. An entry is the slot the stage held: `0` when
	 * idle, `n` for instruction `n - 1`.
	 */
	stages: Uint32Array[];
};

/**
 * The pages of `pipeline` covering cycles `from..to` (half-open), in order,
 * each cut to the part in range. Cycles outside the trace have no page.
 *
 * This is the only way views read pipeline data, so where pages come from
 * can change without touching them.
 */
export function* pipelinePages(
	pipeline: PipelineData,
	from: number,
	to: number,
): Generator<PipelinePageSlice> {
	const lo = Math.max(0, Math.floor(from));
	const hi = Math.min(pipeline.cycles, Math.ceil(to));
	if (lo >= hi) return;
	for (let index = lo >>> PAGE_SHIFT; index <= (hi - 1) >>> PAGE_SHIFT; index++) {
		const stages = pipeline.pages[index];
		if (stages === undefined) continue;
		const start = index << PAGE_SHIFT;
		yield {
			index,
			start,
			lo: Math.max(lo, start) - start,
			hi: Math.min(hi, start + PAGE_CYCLES) - start,
			stages,
		};
	}
}

/** The register file over the cycles of one page. */
export type RegistersPage = {
	/**
	 * A change list per register, in absolute cycles. Each starts at the
	 * first cycle of the page, so a page reads on its own.
	 */
	changeCycles: Uint32Array[];
	values: Uint32Array[];
};

export type RegistersData = {
	kind: "registers";
	pages: RegistersPage[];
	names: string[];
	cycles: number;
};

/**
 * The value of every register at `cycle`, in register order: one page is
 * looked up, and each register found in it by a binary search over its
 * change list. Past the end of the trace the registers keep their last
 * values; with no pages at all they read zero.
 */
export function registersAt(regs: RegistersData, cycle: number): Uint32Array {
	const out = new Uint32Array(regs.names.length);
	if (regs.pages.length === 0) return out;
	const want = Math.max(0, Math.floor(cycle));
	const page = regs.pages[Math.min(want >>> PAGE_SHIFT, regs.pages.length - 1)];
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

/** Where the assembler put every label. Parallel arrays, sorted by address. */
export type SymbolsData = {
	kind: "symbols";
	names: string[];
	addresses: Uint32Array;
	sections: string[];
	/** 1 when a `.global` directive exported the label. */
	globals: Uint32Array;
};

export type ReturnData = PipelineData | RegistersData | SymbolsData;

export type Trace = {
	instructions: string[];
	/**
	 * The cycles the run covers once finished: what was asked for while it
	 * runs, what it reached once `done`. Layouts scale to this rather than to
	 * the cycles received so far, so they hold still as pages arrive.
	 */
	span: number;
	/** False while pages are still arriving. */
	done: boolean;
	/** The cycles received so far, which is all of them once `done`. */
	cycles: number;
	/** Only what the run collected: a requested point may be missing. */
	data: ReturnData[];
};

/** The requested data point, or `null` when the run did not produce it. */
export function dataOf<K extends ReturnData["kind"]>(
	trace: Trace | null,
	kind: K,
): Extract<ReturnData, { kind: K }> | null {
	if (trace === null) return null;
	for (const entry of trace.data) {
		if (entry.kind === kind) return entry as Extract<ReturnData, { kind: K }>;
	}
	return null;
}

/** Stands in for absent pipeline data, so drawing code renders nothing. */
export const EMPTY_PIPELINE: PipelineData = {
	kind: "pipeline",
	pages: [],
	keys: [],
	cycles: 0,
	textAddr: 0,
};

/**
 * What a run sends before its first cycle: everything but the cycle-by-cycle
 * data, which follows in pages.
 */
export type TraceHeader = {
	instructions: string[];
	data: (
		| Pick<PipelineData, "kind" | "keys" | "textAddr">
		| Pick<RegistersData, "kind" | "names">
		| SymbolsData
	)[];
};

/**
 * The cycles `start .. start + cycles` of a run. Every page but the last
 * holds `PAGE_CYCLES` cycles, and they arrive in order.
 */
export type DataPage = {
	start: number;
	cycles: number;
	data: (
		| { kind: "pipeline"; traces: Uint32Array[] }
		| ({ kind: "registers" } & RegistersPage)
	)[];
};

/**
 * An empty trace of a run asked to cover `span` cycles, to which its pages
 * are appended.
 */
export function traceFromHeader(header: TraceHeader, span: number): Trace {
	return {
		instructions: header.instructions,
		span,
		done: false,
		cycles: 0,
		data: header.data.map((d): ReturnData => {
			switch (d.kind) {
				case "pipeline":
					return { ...d, pages: [], cycles: 0 };
				case "registers":
					return { ...d, pages: [], cycles: 0 };
				case "symbols":
					return d;
			}
		}),
	};
}

/** Marks `trace` complete: it ends at the cycles received so far. */
export function finishTrace(trace: Trace) {
	trace.span = trace.cycles;
	trace.done = true;
}

/**
 * Adds the next page of the run to `trace`, in place. A page that does not
 * fit leaves `trace` as it was.
 */
export function appendPage(trace: Trace, page: DataPage) {
	if (trace.done) throw new Error("page for a finished trace");
	for (const part of page.data) {
		if (dataOf(trace, part.kind) === null) {
			throw new Error(`page carries unannounced ${part.kind} data`);
		}
	}
	if (page.start !== trace.cycles || trace.cycles % PAGE_CYCLES !== 0) {
		throw new Error(
			`page at cycle ${page.start} out of order: expected cycle ${trace.cycles}`,
		);
	}
	for (const part of page.data) {
		const entry = dataOf(trace, part.kind)!;
		switch (part.kind) {
			case "pipeline":
				(entry as PipelineData).pages.push(part.traces);
				break;
			case "registers":
				(entry as RegistersData).pages.push({
					changeCycles: part.changeCycles,
					values: part.values,
				});
				break;
		}
	}
	trace.cycles = page.start + page.cycles;
	for (const entry of trace.data) {
		if (entry.kind === "symbols") continue;
		entry.cycles = trace.cycles;
	}
}
