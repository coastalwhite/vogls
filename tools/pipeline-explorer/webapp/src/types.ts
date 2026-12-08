/** Mirrors `DataPoints` in the Rust: which data a run should collect. */
export const DATA_POINTS = {
	pipeline: 1 << 0,
	registers: 1 << 1,
	symbols: 1 << 2,
} as const;

export const ALL_DATA_POINTS =
	DATA_POINTS.pipeline | DATA_POINTS.registers | DATA_POINTS.symbols;

import { pagePool } from "./pool/pool.ts";

/** Mirrors `PAGE_CYCLES` in the Rust: cycles in every page but the last. */
export const PAGE_CYCLES = 4096;
export const PAGE_SHIFT = 12;

/**
 * The pipeline over the cycles received so far. The cycles themselves are in
 * the page pool, under `trace`; read them through `pages.ts`.
 */
export type PipelineData = {
	kind: "pipeline";
	/** The `id` of the trace this belongs to, which names its pages. */
	trace: number;
	keys: string[];
	cycles: number;
	/** Address of slot 1, so a slot maps back to a symbol's address. */
	textAddr: number;
};

/** The register file over the cycles of one page. */
export type RegistersPage = {
	/**
	 * A change list per register, in absolute cycles. Each starts at the
	 * first cycle of the page, so a page reads on its own.
	 */
	changeCycles: Uint32Array[];
	values: Uint32Array[];
};

/** The register file over the cycles received so far; see `PipelineData`. */
export type RegistersData = {
	kind: "registers";
	trace: number;
	names: string[];
	cycles: number;
};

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
	/** Unique to this run; its pages are kept in the pool under it. */
	id: number;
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
	trace: -1,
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

let nextTraceId = 0;

/**
 * An empty trace of a run asked to cover `span` cycles, to which its pages
 * are appended.
 */
export function traceFromHeader(header: TraceHeader, span: number): Trace {
	const id = nextTraceId++;
	return {
		id,
		instructions: header.instructions,
		span,
		done: false,
		cycles: 0,
		data: header.data.map((d): ReturnData => {
			switch (d.kind) {
				case "pipeline":
					return { ...d, trace: id, cycles: 0 };
				case "registers":
					return { ...d, trace: id, cycles: 0 };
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
 * Adds the next page of the run to `trace`, in place, and hands its data to
 * the page pool. A page that does not fit leaves both as they were.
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
	const index = page.start >>> PAGE_SHIFT;
	for (const part of page.data) {
		switch (part.kind) {
			case "pipeline":
				pagePool.store({ trace: trace.id, kind: "pipeline", index }, part.traces);
				break;
			case "registers":
				pagePool.store({ trace: trace.id, kind: "registers", index }, {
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
