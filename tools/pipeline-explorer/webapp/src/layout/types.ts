import type { Trace } from "../types.ts";

export type NodeId = string;

/** A single pane's content. Payloads hold configuration, never ephemeral state. */
export type View =
    | { type: "pipeline" }
    | { type: "assembly"; primary: boolean }
    | { type: "chooser" }
    | { type: "stats" }
    | { type: "registers" }
    | { type: "symbols" }
    | { type: "profile" };

export type ViewType = View["type"];

export type StackElement = { ratio: number; element: LayoutNode };

export type LayoutNode =
    | { kind: "vstack"; id: NodeId; elements: StackElement[] }
    | { kind: "hstack"; id: NodeId; elements: StackElement[] }
    | { kind: "tabs"; id: NodeId; children: LayoutNode[]; active: number }
    | { kind: "view"; id: NodeId; view: View };

export type StackNode = Extract<LayoutNode, { kind: "vstack" | "hstack" }>;
export type TabsNode = Extract<LayoutNode, { kind: "tabs" }>;
export type ViewNode = Extract<LayoutNode, { kind: "view" }>;

/** `null` is an empty workspace, which renders the view picker. */
export type WorkspaceLayout = LayoutNode | null;

export type Axis = "horizontal" | "vertical";

/**
 * The selected cycles, inclusive at both ends. `start === end` is a single
 * cycle, which is how the explorer behaves when nothing is dragged out.
 */
export type CycleRange = { start: number; end: number };

export function cycleCount(range: CycleRange): number {
    return range.end - range.start + 1;
}

/** Where a node lands relative to a target. "center" merges into a tab group. */
export type DropPosition = "left" | "right" | "top" | "bottom" | "center";

/** Smallest pane extent along a stack's axis. */
export const MIN_PX = 160;

/** Ratios are floats; never compare them exactly. */
export const RATIO_EPSILON = 1e-6;

/**
 * A live view. It owns `root` for its whole life: the renderer re-parents that
 * element as the tree changes rather than rebuilding it, so scroll position,
 * canvas pan and editor undo survive every move.
 */
export interface ViewInstance {
    readonly root: HTMLElement;
    /** Shown in the titlebar or tab. May change over the view's life. */
    readonly title: string;

    /** Callback for a change in the cycle range. */
    onCycleChange?(cycles: CycleRange): void;
    /**
     * Callback for a different trace, e.g. from a new run. Anything derived
     * from the previous trace is stale.
     */
    onTraceChange?(trace: Trace): void;
    /**
     * Callback for the current trace gaining cycles or finishing. `trace` is
     * the same object as before, updated in place; `before` is the value its
     * `cycles` had at the previous trace callback.
     */
    onTraceGrow?(trace: Trace, before: number): void;

    /** Callback for a complete rerender.
    *
    * The `root` element may have been re-parented. */
    onRemount?(): void;

    /** Callback for when a view is no longer needed and it should be destroyed. */
    destroy(): void;
}

/** What the app gives a view at construction. */
export interface ViewContext {
    readonly trace: Trace | null;
    readonly cycles: CycleRange;
    /** Collapses the selection onto one cycle. */
    goToCycle(cycle: number): void;
    /** Selects a span; `start === end` is the same as `goToCycle`. */
    selectCycles(range: CycleRange): void;
    /** Re-run the simulation; `immediate` skips the debounce. */
    requestRun(immediate: boolean): void;
}

export interface ViewSpec {
    type: ViewType;
    /** Label in the view pickers. */
    label: string;
    /** False keeps it out of the pickers; it is only created by the app. */
    pickable?: boolean;
    create(view: View, ctx: ViewContext, nodeId: NodeId): ViewInstance;
}
