/** Mirrors `DataPoints` in the Rust: which data a run should collect. */
export const DATA_POINTS = {
	pipeline: 1 << 0,
	registers: 1 << 1,
	symbols: 1 << 2,
} as const;

export const ALL_DATA_POINTS =
	DATA_POINTS.pipeline | DATA_POINTS.registers | DATA_POINTS.symbols;

export type PipelineData = {
	kind: "pipeline";
	traces: Uint32Array[];
	keys: string[];
	cycles: number;
	/** Address of slot 1, so a slot maps back to a symbol's address. */
	textAddr: number;
};

export type RegistersData = {
	kind: "registers";
    // A change list per register.
	changeCycles: Uint32Array[];
	values: Uint32Array[];
	names: string[];
	cycles: number;
};

/**
 * The value of register `reg` at `cycle`.
 *
 * A binary search over the change list.
 */
export function registerAt(
	regs: RegistersData,
	reg: number,
	cycle: number,
): number {
	const at = regs.changeCycles[reg];
	const values = regs.values[reg];
	if (at === undefined || values === undefined || at.length === 0) return 0;

	const want = Math.max(0, cycle);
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
	return found < 0 ? 0 : values[found] >>> 0;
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
	traces: [],
	keys: [],
	cycles: 0,
	textAddr: 0,
};
