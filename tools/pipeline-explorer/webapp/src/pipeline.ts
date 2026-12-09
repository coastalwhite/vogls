import { colors } from "./colors.ts";
import type { PipelineData, Trace } from "./types.ts";
import { EMPTY_PIPELINE, dataOf } from "./types.ts";
import type { PipelinePageSlice } from "./pages.ts";
import { peekPipelinePages } from "./pages.ts";
import { pagePool } from "./pool/pool.ts";
import type { CycleRange } from "./layout/types.ts";

/** Laid over the cycles a run in flight has yet to reach. */
export const PENDING_FILL = "rgba(0, 0, 0, 0.06)";

const textPad = 8;

/** How far the view may be zoomed out of, and into, its natural cell size. */
const MIN_ZOOM = 0.05;
const MAX_ZOOM = 4;
/** Wheel pixels per e-fold of zoom; smaller zooms faster. */
const ZOOM_RATE = 400;

/** Finger travel that turns a touch from a tap into a pan. */
const TAP_SLOP_PX = 10;
/** Holding this long without moving starts a selection instead of a pan. */
const LONG_PRESS_MS = 400;

/** The finger currently driving the canvas. */
interface TouchGesture {
    pointerId: number;
    startX: number;
    startY: number;
    lastX: number;
    lastY: number;
    /** Canvas-relative x at the press, for picking the cycle. */
    startOffsetX: number;
    /** Past `TAP_SLOP_PX`: a pan, so no longer a tap or a long press. */
    panning: boolean;
    /** Held for `LONG_PRESS_MS`: the finger now drags out a selection. */
    selecting: boolean;
    timer: number | null;
}

export class PipelineCanvas {
    width: number = 0;
    height: number = 0;

    offsetX: number = 0;
    offsetY: number = 0;

    /** Cell size and label size, as a multiple of their natural values. */
    zoom: number = 1;

    wrap: HTMLDivElement;
    canvas: HTMLCanvasElement;
    ro: ResizeObserver;

    trace: Trace;
    /** The pipeline data of `trace`, or an empty stand-in. */
    pipeline: PipelineData;
    maxTextWidth: number;

    rows: Row[];
    rowOf: Int32Array;

    selection: CycleRange;
    onSelect: (range: CycleRange) => void;
    /** Set while the user is dragging a selection out on this canvas. */
    selecting: boolean = false;

    /** Cycle the current drag started from. */
    anchor: number | null = null;

    touch: TouchGesture | null = null;

    keyFrame: {
        startTime: number;
        endTime: number;
        startOffsetX: number;
        endOffsetX: number;
        startOffsetY: number;
        endOffsetY: number;
    } | null = null;

    /** Told after every redraw, so a minimap can follow the viewport. */
    onScroll: (() => void) | null = null;

    /** A redraw already scheduled for the next frame, if any. */
    private frame: number | null = null;
    /** Stops hearing about pages arriving from the pool. */
    private readonly unsubscribe: () => void;

    constructor(
        elem: HTMLElement,
        trace: Trace,
        selection: CycleRange,
        onSelect: (range: CycleRange) => void,
    ) {
        // A page that was not at hand when a frame was drawn is drawn once
        // it comes in.
        this.unsubscribe = pagePool.subscribe(() => this.schedule());
        this.trace = trace;
        this.pipeline = dataOf(trace, "pipeline") ?? EMPTY_PIPELINE;

        this.wrap = document.createElement("div");
        this.wrap.style.position = "relative";
        this.wrap.style.width = "100%";
        this.wrap.style.height = "100%";
        this.canvas = document.createElement("canvas");
        this.canvas.style.width = "100%";
        this.canvas.style.height = "100%";
        this.canvas.style.inset = "0";
        this.canvas.style.display = "block";
        this.canvas.style.position = "absolute";
        // Every touch gesture here is the canvas's own (pan, tap, long-press
        // select); without this the browser takes a swipe as a page scroll.
        this.canvas.style.touchAction = "none";
        this.canvas.style.userSelect = "none";
        this.canvas.style.setProperty("-webkit-touch-callout", "none");
        this.wrap.appendChild(this.canvas);
        elem.appendChild(this.wrap);

        this.maxTextWidth = this.calculateMaxTextWidth();
        this.rows = this.trace.instructions.map((_, i) => i);
        this.rowOf = rowIndexOf(this.trace, this.rows);

        this.selection = selection;
        this.onSelect = onSelect;

        this.ro = new ResizeObserver((entries) => {
            const r = entries[0].contentRect;
            this.width = r.width;
            this.height = r.height;
            this.offsetX = this.clampOffsetX(this.offsetX);
            this.offsetY = this.clampOffsetY(this.offsetY);
            this.draw();
        });
        this.ro.observe(this.wrap, { box: "content-box" });

        this.canvas.addEventListener("wheel", (e) => this.onWheel(e), {
            passive: false,
        });
        this.canvas.addEventListener("pointerdown", (e) => this.onPointerDown(e));
        this.canvas.addEventListener("pointermove", (e) => this.onPointerMove(e));
        this.canvas.addEventListener("pointerup", (e) => this.onPointerUp(e));
        this.canvas.addEventListener("pointercancel", (e) => this.onPointerUp(e, true));
        // A long press would otherwise open the context menu on some phones.
        this.canvas.addEventListener("contextmenu", (e) => {
            if (this.touch !== null) e.preventDefault();
        });

        this.draw();
    }

    setTrace(trace: Trace) {
        this.trace = trace;
        this.pipeline = dataOf(trace, "pipeline") ?? EMPTY_PIPELINE;
        this.maxTextWidth = this.calculateMaxTextWidth();
        this.rows = this.trace.instructions.map((_, i) => i);
        this.rowOf = rowIndexOf(this.trace, this.rows);
        this.offsetX = this.clampOffsetX(this.offsetX);
        this.offsetY = this.clampOffsetY(this.offsetY);
        this.draw();
    }
    /**
     * The trace gained cycles or finished, in place. Its instructions are as
     * they were, so the rows and label width stand; only the extent changed.
     */
    traceGrew() {
        this.offsetX = this.clampOffsetX(this.offsetX);
        this.draw();
    }
    setSelection(selection: CycleRange) {
        this.selection = selection;
        this.draw();
    }

    calculateMaxTextWidth(): number {
        const ctx = this.canvas.getContext("2d")!;
        ctx.font = "1rem monospace";
        return this.trace.instructions.reduce(
            (max, item) => Math.max(max, ctx.measureText(item).width),
            0,
        );
    }

    /** One cell, at the current zoom. */
    cell(): number {
        return convertRemToPixels(2) * this.zoom;
    }

    /** The instruction-label gutter, which zooms with the cells. */
    gutter(): number {
        return this.maxTextWidth * this.zoom + 2 * textPad;
    }

    clampOffsetX(x: number): number {
        // Against the span rather than the cycles received, so a run starting
        // over does not scroll the view back to its first cycle.
        return clamp(
            x,
            -5 * this.cell(),
            Math.max(
                (this.trace.span + 5) * this.cell() -
                    (this.width - this.gutter()),
                0,
            ),
        );
    }
    clampOffsetY(y: number): number {
        return clamp(
            y,
            0,
            Math.max(
                (this.trace.instructions.length + 1) * this.cell() -
                    this.height,
                0,
            ),
        );
    }

    applyDxDy(dx: number, dy: number) {
        this.offsetX = this.clampOffsetX(this.offsetX + dx);
        this.offsetY = this.clampOffsetY(this.offsetY + dy);
        this.draw();
    }

    draw() {
        const dpr = window.devicePixelRatio || 1;

        const canvasWidth = Math.round(this.width * dpr);
        const canvasHeight = Math.round(this.height * dpr);
        if (this.canvas.width !== canvasWidth) this.canvas.width = canvasWidth;
        if (this.canvas.height !== canvasHeight) {
            this.canvas.height = canvasHeight;
        }

        const ctx = this.canvas.getContext("2d")!;
        ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
        ctx.clearRect(0, 0, this.width, this.height);

        const cellW = this.cell();
        const startX = Math.floor(this.offsetX / cellW) - 1;
        const endX = Math.ceil(startX + this.width / cellW) + 2;
        // Pages still on their way are left out of this frame.
        const { pages } = peekPipelinePages(this.pipeline, startX, endX);

        renderPipeline(ctx, this.trace, {
            pages,
            rows: this.rows,
            rowOf: this.rowOf,
            startCycle: startX,
            endCycle: endX,
            offsetX: this.offsetX,
            offsetY: this.offsetY,
            width: this.width,
            height: this.height,
            maxTextWidth: this.maxTextWidth * this.zoom,
            cell: cellW,
            scale: this.zoom,
            selection: this.selection,
        });

        this.onScroll?.();
    }

    /** Draws on the next frame, once however many times it is asked. */
    schedule() {
        if (this.frame !== null) return;
        this.frame = requestAnimationFrame(() => {
            this.frame = null;
            this.draw();
        });
    }

    /** Cancels a pending redraw and stops observing. */
    destroy() {
        if (this.frame !== null) cancelAnimationFrame(this.frame);
        this.frame = null;
        this.unsubscribe();
        this.ro.disconnect();
        this.onScroll = null;
    }

    /** The cycles currently (at least partially) on screen. */
    visibleCycles(): [number, number] {
        const cellW = this.cell();
        const lo = Math.floor(this.offsetX / cellW);
        const hi = Math.ceil((this.offsetX + this.width - this.gutter()) / cellW) - 1;
        const last = this.pipeline.cycles - 1;
        return [clamp(lo, 0, last), clamp(hi, 0, last)];
    }

    /**
     * The display rows currently (at least partially) on screen. Row `r` fills
     * `[cellH * (r + 1), cellH * (r + 2))` before `offsetY`, so the band has to
     * overlap the viewport rather than just its top edge.
     */
    visibleRows(): [number, number] {
        const cellH = this.cell();
        const last = this.trace.instructions.length - 1;
        const lo = Math.ceil(this.offsetY / cellH) - 1;
        const hi = Math.ceil((this.offsetY + this.height) / cellH) - 2;
        return [clamp(lo, 0, Math.max(last, 0)), clamp(hi, 0, Math.max(last, 0))];
    }

    /** The cycle under a canvas-relative x, or null when past the trace. */
    cycleAt(offsetX: number): number | null {
        const cellW = this.cell();
        const cycle = Math.floor((offsetX + this.offsetX - this.gutter()) / cellW);
        const last = this.pipeline.cycles - 1;
        return cycle < 0 || cycle > last ? null : cycle;
    }

    /**
     * Mouse: press picks one cycle, drag extends to a span. Touch (and pen):
     * a drag pans, a tap picks one cycle, and a long press then drag selects
     * a span -- the drag itself has to stay the pan.
     */
    onPointerDown(e: PointerEvent) {
        if (e.pointerType !== "mouse") {
            this.onTouchDown(e);
            return;
        }
        if (e.button !== 0) return;
        const cycle = this.cycleAt(e.offsetX);
        if (cycle === null) return;
        e.preventDefault();
        this.anchor = cycle;
        this.selecting = true;
        this.canvas.setPointerCapture(e.pointerId);
        this.emit(cycle, cycle);
    }

    onPointerMove(e: PointerEvent) {
        if (e.pointerType !== "mouse") {
            this.onTouchMove(e);
            return;
        }
        if (!this.selecting || this.anchor === null) return;
        const cycle = this.cycleAt(e.offsetX);
        if (cycle === null) return;
        this.emit(
            Math.min(this.anchor, cycle),
            Math.max(this.anchor, cycle),
        );
    }

    onPointerUp(e: PointerEvent, cancelled = false) {
        if (e.pointerType !== "mouse") {
            this.onTouchUp(e, cancelled);
            return;
        }
        if (!this.selecting) return;
        this.selecting = false;
        this.anchor = null;
        if (this.canvas.hasPointerCapture(e.pointerId)) {
            this.canvas.releasePointerCapture(e.pointerId);
        }
    }

    private emit(start: number, end: number) {
        if (this.selection.start === start && this.selection.end === end) return;
        this.setSelection({ start, end });
        this.onSelect({ start, end });
    }

    onWheel(e: WheelEvent) {
        // Always, so Ctrl+wheel is a zoom here rather than the browser's page
        // zoom, and so a trackpad pinch (which arrives as Ctrl+wheel) lands.
        e.preventDefault();
        if (e.ctrlKey || e.metaKey) {
            this.zoomBy(e.deltaY, e.offsetX, e.offsetY);
            return;
        }
        const lineHeight = convertRemToPixels(1);
        const pageWidth = this.canvas
            ? this.canvas.clientWidth
            : window.innerWidth;

        let scale;
        switch (e.deltaMode) {
            case WheelEvent.DOM_DELTA_PIXEL:
                scale = 1;
                break;
            case WheelEvent.DOM_DELTA_LINE:
                scale = lineHeight;
                break;
            case WheelEvent.DOM_DELTA_PAGE:
                scale = pageWidth;
                break;
            default:
                scale = 1;
        }
        if (e.shiftKey) {
            this.applyDxDy(e.deltaY * scale, 0);
        } else {
            this.applyDxDy(e.deltaX * scale, e.deltaY * scale);
        }
    }

    /**
     * Zooms by `deltaY` wheel pixels, keeping whatever sits under
     * (`atX`, `atY`) in place. Anchoring on the pointer is what makes a zoom
     * feel like it magnifies rather than jumps, and the gutter has to be taken
     * out and put back because it zooms too.
     */
    zoomBy(deltaY: number, atX: number, atY: number) {
        const want = this.zoom * Math.exp(-deltaY / ZOOM_RATE);
        const zoom = clamp(want, MIN_ZOOM, MAX_ZOOM);
        if (zoom === this.zoom) return;

        // Where the pointer is in the content, in cells, before the change.
        const cellBefore = this.cell();
        const cycle = (this.offsetX + atX - this.gutter()) / cellBefore;
        const row = (this.offsetY + atY) / cellBefore;

        // A zoom supersedes any scroll under way; its offsets are now stale.
        this.keyFrame = null;
        this.zoom = zoom;

        const cellAfter = this.cell();
        this.offsetX = this.clampOffsetX(
            cycle * cellAfter - (atX - this.gutter()),
        );
        this.offsetY = this.clampOffsetY(row * cellAfter - atY);
        this.draw();
    }

    /** One finger drives the canvas; a second one is ignored. */
    private onTouchDown(e: PointerEvent) {
        if (this.touch !== null || !e.isPrimary) return;
        // A finger on the canvas stops any scroll-to-selection under way.
        this.keyFrame = null;
        const gesture: TouchGesture = {
            pointerId: e.pointerId,
            startX: e.clientX,
            startY: e.clientY,
            lastX: e.clientX,
            lastY: e.clientY,
            startOffsetX: e.offsetX,
            panning: false,
            selecting: false,
            timer: null,
        };
        gesture.timer = window.setTimeout(() => {
            gesture.timer = null;
            if (this.touch !== gesture || gesture.panning) return;
            const cycle = this.cycleAt(gesture.startOffsetX);
            if (cycle === null) return;
            gesture.selecting = true;
            this.selecting = true;
            this.anchor = cycle;
            this.emit(cycle, cycle);
        }, LONG_PRESS_MS);
        this.touch = gesture;
        try {
            this.canvas.setPointerCapture(e.pointerId);
        } catch {
            // The pointer is already gone; its pointerup/cancel ends this.
        }
    }

    private onTouchMove(e: PointerEvent) {
        const gesture = this.touch;
        if (gesture === null || gesture.pointerId !== e.pointerId) return;

        if (gesture.selecting) {
            const cycle = this.cycleAt(e.offsetX);
            if (cycle === null || this.anchor === null) return;
            this.emit(Math.min(this.anchor, cycle), Math.max(this.anchor, cycle));
            return;
        }

        if (!gesture.panning) {
            const travel = Math.hypot(
                e.clientX - gesture.startX,
                e.clientY - gesture.startY,
            );
            if (travel < TAP_SLOP_PX) return;
            gesture.panning = true;
            this.clearLongPress(gesture);
        }
        // Dragging right should feel like scrolling content left -> negate.
        const dx = -(e.clientX - gesture.lastX);
        const dy = -(e.clientY - gesture.lastY);
        gesture.lastX = e.clientX;
        gesture.lastY = e.clientY;
        if (dx !== 0 || dy !== 0) this.applyDxDy(dx, dy);
    }

    private onTouchUp(e: PointerEvent, cancelled: boolean) {
        const gesture = this.touch;
        if (gesture === null || gesture.pointerId !== e.pointerId) return;
        this.touch = null;
        this.clearLongPress(gesture);
        if (this.canvas.hasPointerCapture(e.pointerId)) {
            this.canvas.releasePointerCapture(e.pointerId);
        }

        if (gesture.selecting) {
            this.selecting = false;
            this.anchor = null;
            return;
        }
        if (cancelled || gesture.panning) return;

        // A tap: pick that cycle. Flagged as selecting while it is announced
        // so the view does not scroll away from the cycle just tapped.
        const cycle = this.cycleAt(gesture.startOffsetX);
        if (cycle === null) return;
        this.selecting = true;
        this.emit(cycle, cycle);
        this.selecting = false;
    }

    private clearLongPress(gesture: TouchGesture) {
        if (gesture.timer === null) return;
        window.clearTimeout(gesture.timer);
        gesture.timer = null;
    }

    moveToCycle(cycle: number, seconds: number) {
        this.moveTo(cycle, null, seconds);
    }

    /**
     * Centres the viewport on `cycle` and, when it is not null, on `row`. A
     * null `row` leaves the vertical offset alone, so scrolling to a selected
     * cycle does not drag the view off the instructions the user is reading.
     */
    moveTo(cycle: number, row: number | null, seconds: number) {
        const cell = this.cell();
        const targetOffsetX = cycle * cell -
            ((this.width - this.gutter()) / 2);
        const targetOffsetY = row === null
            ? this.offsetY
            : (row + 1) * cell - this.height / 2;

        if (seconds === 0.0) {
            this.keyFrame = null;
            this.offsetX = this.clampOffsetX(targetOffsetX);
            this.offsetY = this.clampOffsetY(targetOffsetY);
            this.draw();
            return;
        }

        const t = performance.now();
        this.keyFrame = {
            startTime: t,
            endTime: t + seconds * 1000,
            startOffsetX: this.offsetX,
            endOffsetX: targetOffsetX,
            startOffsetY: this.offsetY,
            endOffsetY: targetOffsetY,
        };

        const frame = this.keyFrame;
        const dur = frame.endTime - frame.startTime;
        const tick = () => {
            // Superseded by a newer scroll, or interrupted by a touch.
            if (this.keyFrame !== frame) return;
            const now = performance.now();
            const t = dur <= 0
                ? 1
                : Math.min(1, Math.max(0, (now - frame.startTime) / dur));
            const eased = easeInOut(t);
            this.offsetX = this.clampOffsetX(
                lerp(frame.startOffsetX, frame.endOffsetX, eased),
            );
            this.offsetY = this.clampOffsetY(
                lerp(frame.startOffsetY, frame.endOffsetY, eased),
            );
            this.draw();
            if (t < 1) requestAnimationFrame(tick);
        };
        requestAnimationFrame(tick);
    }
}

/** A display row: an instruction index, or `null` for an elided gap. */
export type Row = number | null;

export type PipelineLayout = {
    /** The pipeline pages to draw, from the pool. Cycles of no page are
     *  drawn empty. */
    pages: PipelinePageSlice[];
    rows: Row[];
    rowOf?: Int32Array;
    /** Cells are drawn for cycles in [startCycle, endCycle). */
    startCycle: number;
    endCycle: number;
    offsetX: number;
    offsetY: number;
    width: number;
    height: number;
    /** Already scaled by `scale`; `renderPipeline` uses it as given. */
    maxTextWidth: number;
    /** One cell, in pixels. The natural size times `scale`. */
    cell: number;
    /** Label size as a multiple of the natural one, so text zooms with cells. */
    scale: number;
    selection: CycleRange | null;
};

/** The subset of `CanvasRenderingContext2D` that `renderPipeline` uses, so
 *  the same drawing code can target the canvas and the SVG exporter. */
export type Ctx2D = Pick<
    CanvasRenderingContext2D,
    | "fillStyle"
    | "font"
    | "textAlign"
    | "textBaseline"
    | "fillRect"
    | "fillText"
    | "beginPath"
    | "moveTo"
    | "lineTo"
    | "stroke"
    | "setLineDash"
    | "lineWidth"
>;

export function renderPipeline(
    ctx: Ctx2D,
    trace: Trace,
    layout: PipelineLayout,
) {
    const { rows, startCycle, endCycle, offsetX, offsetY, width, height } =
        layout;
    const pipeline = dataOf(trace, "pipeline") ?? EMPTY_PIPELINE;
    const numStages = pipeline.keys.length;

    // Trace values are 1-based instruction indices; map them to display rows.
    const rowOf = layout.rowOf ?? rowIndexOf(trace, rows);

    const cellW = layout.cell;
    const cellH = layout.cell;
    const scale = layout.scale;

    const pxHeight = (rows.length + 1) * cellH;
    const paddingX = layout.maxTextWidth + textPad * 2;

    // Rows on screen.
    const firstRow = Math.max(0, Math.floor(offsetY / cellH) - 2);
    const lastRow = Math.min(
        rows.length - 1,
        Math.ceil((offsetY + height) / cellH),
    );

    // The selection: one cell when collapsed, a band across the span.
    if (
        layout.selection !== null &&
        layout.selection.end >= startCycle &&
        layout.selection.start <= endCycle
    ) {
        const from = Math.max(layout.selection.start, startCycle);
        const to = Math.min(layout.selection.end, endCycle);
        const x = from * cellW + paddingX - offsetX;
        ctx.fillStyle = "#ccc";
        ctx.fillRect(x, 0, (to - from + 1) * cellW, height);
    }

    // The cycles a run in flight has yet to reach.
    if (!trace.done && trace.cycles < endCycle) {
        const from = Math.max(trace.cycles, startCycle);
        const x = from * cellW + paddingX - offsetX;
        ctx.fillStyle = PENDING_FILL;
        ctx.fillRect(x, 0, (endCycle - from) * cellW, height);
    }

    // Vertical guide lines.
    ctx.fillStyle = "#000";
    ctx.font = `${0.75 * scale}rem monospace`;
    ctx.textBaseline = "top";
    // Stroke and dashes are in content units, so they track the zoom and the
    // guides keep the same weight relative to the cells they separate. The
    // floor keeps a hairline visible when zoomed all the way out.
    const hair = Math.max(0.5, scale);
    ctx.lineWidth = hair;
    ctx.setLineDash([5 * scale, 15 * scale]);
    for (let c = startCycle - (startCycle % 5); c < endCycle; c += 5) {
        const x = c * cellW + paddingX - offsetX;
        const y = -offsetY;

        ctx.beginPath();
        ctx.moveTo(x, y);
        ctx.lineTo(x, y + pxHeight);
        ctx.stroke();

        ctx.fillText(c.toString(), x + 2, 2);
    }

    // Horizontal guide lines.
    // The row guides are dotted: the dash is as long as the line is wide, so
    // it takes the same floor or it would vanish when zoomed out.
    ctx.setLineDash([hair, 15 * scale]);
    for (let i = firstRow; i <= lastRow; i++) {
        if (rows[i] === null) continue;
        ctx.beginPath();
        const y = cellH * (i + 1);
        ctx.moveTo(width + 16 - offsetX % 16, y - offsetY);
        ctx.lineTo(paddingX, y - offsetY);
        ctx.stroke();
    }

    // Pipeline stages.
    ctx.font = `${scale}rem monospace`;
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    // Stage by stage, each over every page in view: cells of neighbouring
    // cycles share an anti-aliased edge, and a later stage is drawn on top.
    for (let i = 0; i < numStages; i++) {
        for (const page of layout.pages) {
            // Cut to the cycles asked for: a page can reach past them.
            const lo = Math.max(page.lo, startCycle - page.start);
            const hi = Math.min(page.hi, endCycle - page.start);
            const cells = page.stages[i];
            for (let k = lo; k < hi; k++) {
                const value = cells[k];
                if (!value) continue;
                // A slot past the program has no row.
                const row = rowOf[value - 1] ?? -1;
                if (row < 0) continue;
                const y = (row + 1) * cellH - offsetY;
                const x = (page.start + k) * cellW - offsetX + paddingX;
                ctx.fillStyle = colors[i % colors.length];
                ctx.fillRect(x, y, cellW, cellH);
                ctx.fillStyle = "#000";
                ctx.fillText(pipeline.keys[i], x + cellW / 2, y + cellH / 2);
            }
        }
    }

    ctx.textAlign = "left";
    ctx.textBaseline = "middle";
    ctx.fillStyle = "#fff";
    ctx.fillRect(0, 0, paddingX - 1, height);
    ctx.fillStyle = "#000";
    for (let i = firstRow; i <= lastRow; i++) {
        const r = rows[i];
        ctx.fillText(
            r === null ? "..." : trace.instructions[r],
            textPad,
            cellH * (i + 1) + cellH / 2 - offsetY,
        );
    }
}

/** `rows` inverted: instruction index to display row, -1 where none. */
export function rowIndexOf(trace: Trace, rows: Row[]): Int32Array {
    const rowOf = new Int32Array(trace.instructions.length).fill(-1);
    rows.forEach((r, i) => {
        if (r !== null) rowOf[r] = i;
    });
    return rowOf;
}

/** Width of the widest instruction label among `rows`. */
export function measureRows(trace: Trace, rows: Row[]): number {
    const ctx = document.createElement("canvas").getContext("2d")!;
    ctx.font = "1rem monospace";
    return rows.reduce<number>(
        (max, r) =>
            Math.max(
                max,
                ctx.measureText(r === null ? "..." : trace.instructions[r])
                    .width,
            ),
        0,
    );
}

export function pipelineCellSize(): number {
    return convertRemToPixels(2);
}

export const pipelineTextPad = textPad;

const lerp = (a: number, b: number, t: number) => a + (b - a) * t;
const easeInOut = (t: number) =>
    t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2;

function convertRemToPixels(rem: number): number {
    return rem *
        parseFloat(getComputedStyle(document.documentElement).fontSize);
}

function clamp(val: number, min: number, max: number) {
    return Math.min(Math.max(val, min), max);
}
