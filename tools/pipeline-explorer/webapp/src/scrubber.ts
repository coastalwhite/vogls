import { colors } from "./colors.ts";
import type { PipelineData, Trace } from "./types.ts";
import { EMPTY_PIPELINE, PAGE_CYCLES, dataOf } from "./types.ts";
import type { PageMemo, PipelinePageSlice } from "./pages.ts";
import { foldPipelinePages, onPageError, pageMemo } from "./pages.ts";
import type { CycleRange } from "./layout/types.ts";
import { PENDING_FILL } from "./pipeline.ts";

const clamp01 = (v: number): number => Math.max(0, Math.min(1, v));

/** Packs `#rrggbb` into the little-endian RGBA word an `ImageData` holds. */
function packColor(hex: string): number {
    const n = Number.parseInt(hex.slice(1), 16);
    const r = (n >> 16) & 0xff;
    const g = (n >> 8) & 0xff;
    const b = n & 0xff;
    return ((0xff << 24) | (b << 16) | (g << 8) | r) >>> 0;
}

/** What the pipeline canvas currently shows, in trace coordinates. */
export type Viewport = {
    startCycle: number;
    endCycle: number;
    startRow: number;
    endRow: number;
};

/** Smallest the viewport box may be drawn, so it stays visible and grabbable. */
const MIN_BOX_PX = 4;

/**
 * Inset around the plotted area. A cell or a viewport-box edge at cycle 0, the
 * last cycle, the first row or the last row would otherwise sit flush against
 * the canvas boundary, where half of a 1px stroke falls outside it.
 */
const PAD_PX = 3;

/** Where the plot sits inside the canvas, and what one cell measures. */
type Geometry = {
    pad: number;
    plotW: number;
    plotH: number;
    cellW: number;
    cellH: number;
};

export class ScrubberCanvas {
    width: number = 0;
    height: number = 0;

    /**
     * The gesture in flight. A plain drag moves the view without touching the
     * selection; Ctrl-drag lays out a selection without moving the view.
     */
    drag: { mode: "navigate" } | { mode: "select"; anchor: number } | null = null;
    selection: CycleRange;

    wrap: HTMLDivElement;
    canvas: HTMLCanvasElement;
    ro: ResizeObserver;

    trace: Trace;
    /** The pipeline data of `trace`, or an empty stand-in. */
    pipeline: PipelineData;

    /** The stage cells, painted once and copied onto the canvas each draw. */
    layer: HTMLCanvasElement | null = null;
    /** The pixels of `layer`, kept so new pages can be painted in. */
    layerImage: ImageData | null = null;
    /**
     * Per pixel of `layer`, one more than the stage it shows, or 0 when
     * empty. A pixel shows the highest stage of any cell covering it, so
     * pages can be painted in any order.
     */
    layerStages: Uint8Array | null = null;
    layerW: number = 0;
    layerH: number = 0;
    /** The trace and span `layer` was laid out for. */
    layerTrace: Trace | null = null;
    layerSpan: number = 0;
    /** The pages painted into `layer`, by the fold that painted them. */
    layerMemo: PageMemo<true> = pageMemo();
    /** Counts layouts of `layer`, so a page fetched for an older one is not
     *  painted into a newer one. */
    layerGen: number = 0;
    /** True while pages are being fetched and painted. */
    layerFolding: boolean = false;

    /** What the pipeline canvas shows, or null before it has reported. */
    viewport: Viewport | null = null;

    /** A redraw already scheduled for the next frame, if any. */
    private frame: number | null = null;

    /** Moves the view; must not change the selection. */
    goTo: (cycle: number, row: number, secs: number) => void;
    /** Changes the selection; must not move the view. */
    selectRange: (range: CycleRange) => void;

    /** True while a Ctrl-drag is laying out a selection. */
    get selecting(): boolean {
        return this.drag?.mode === "select";
    }

    constructor(
        elem: HTMLElement,
        trace: Trace,
        selection: CycleRange,
        goTo: (cycle: number, row: number, secs: number) => void,
        selectRange: (range: CycleRange) => void,
    ) {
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
        // Seeking is a drag over the map; the browser must not take it as a pan.
        this.canvas.style.touchAction = "none";
        this.canvas.style.cursor = "crosshair";
        this.wrap.appendChild(this.canvas);
        elem.appendChild(this.wrap);

        this.selection = selection;
        this.goTo = goTo;
        this.selectRange = selectRange;

        this.ro = new ResizeObserver((entries) => {
            const r = entries[0].contentRect;
            this.width = r.width;
            this.height = r.height;
            this.schedule();
        });
        this.ro.observe(this.wrap, { box: "content-box" });

        this.canvas.addEventListener(
            "pointerdown",
            (e) => this.onPointerDown(e),
            {
                passive: false,
            },
        );
        this.canvas.addEventListener("pointerup", (e) => this.onPointerUp(e), {
            passive: false,
        });
        this.canvas.addEventListener("pointercancel", (e) => this.onPointerUp(e));
        this.canvas.addEventListener(
            "pointermove",
            (e) => this.onPointerMove(e),
        );

        this.draw();
    }

    /**
     * The same trace again means more of it arrived: the layer keeps what it
     * has and only the new cycles are painted.
     */
    setTrace(trace: Trace) {
        this.trace = trace;
        this.pipeline = dataOf(trace, "pipeline") ?? EMPTY_PIPELINE;
        this.schedule();
    }
    setSelection(selection: CycleRange) {
        this.selection = selection;
        this.schedule();
    }
    setViewport(viewport: Viewport) {
        const prev = this.viewport;
        // This arrives after every pipeline redraw, so most calls change
        // nothing and should not cost a repaint.
        if (
            prev !== null &&
            prev.startCycle === viewport.startCycle &&
            prev.endCycle === viewport.endCycle &&
            prev.startRow === viewport.startRow &&
            prev.endRow === viewport.endRow
        ) {
            return;
        }
        this.viewport = viewport;
        this.schedule();
    }

    /**
     * The plot area and cell size, or null when there is nothing to plot.
     * Cycle `c` spans `[pad + c * cellW, ...)` and row `r` spans
     * `[pad + r * cellH, ...)`, so cycles `0..span-1` and rows
     * `0..instructions-1` fill the inset area exactly. The span is what the
     * run will cover, so a run in flight fills it from the left.
     */
    private geometry(): Geometry | null {
        const cycles = this.trace.span;
        const numInstructions = this.trace.instructions.length;
        if (cycles === 0 || numInstructions === 0) return null;

        // A strip too short to inset keeps the whole of itself as the plot.
        const pad = Math.min(
            PAD_PX,
            Math.floor(Math.min(this.width, this.height) / 6),
        );
        const plotW = this.width - 2 * pad;
        const plotH = this.height - 2 * pad;
        if (plotW <= 0 || plotH <= 0) return null;

        return {
            pad,
            plotW,
            plotH,
            cellW: plotW / cycles,
            cellH: plotH / numInstructions,
        };
    }

    /**
     * Brings `layer` up to date: laid out afresh when the size, trace or span
     * changed, and the pages not painted yet asked of the pool. Each is
     * painted as it comes in; a page never changes, so a painted one stays
     * done.
     */
    private updateLayer(w: number, h: number) {
        const fresh = this.layer === null ||
            this.layerImage === null ||
            this.layerStages === null ||
            this.layerW !== w ||
            this.layerH !== h ||
            this.layerTrace !== this.trace ||
            this.layerSpan !== this.trace.span;
        if (fresh) {
            const layer = document.createElement("canvas");
            layer.width = w;
            layer.height = h;
            this.layer = layer;
            this.layerImage = layer.getContext("2d")!.createImageData(w, h);
            this.layerStages = new Uint8Array(w * h);
            this.layerW = w;
            this.layerH = h;
            this.layerTrace = this.trace;
            this.layerSpan = this.trace.span;
            this.layerMemo = pageMemo();
            this.layerGen += 1;
        }

        // One fold at a time; when it ends it looks again for pages that
        // arrived meanwhile.
        if (this.layerFolding) return;
        const pages = Math.ceil(this.pipeline.cycles / PAGE_CYCLES);
        if (this.layerMemo.whole.size >= pages) return;
        const gen = this.layerGen;
        this.layerFolding = true;
        foldPipelinePages(this.pipeline, 0, this.pipeline.cycles, this.layerMemo, (page) => {
            if (gen === this.layerGen) {
                this.paintPage(page);
                this.schedule();
            }
            return true;
        }).then(
            () => {
                this.layerFolding = false;
                this.schedule();
            },
            // Not trying again, or a page that cannot be had would be asked
            // for forever.
            (err) => {
                this.layerFolding = false;
                onPageError(err);
            },
        );
    }

    /**
     * Paints one page into the layer.
     *
     * A cell is drawn wider than its cycle where that is under a pixel, so
     * cells of neighbouring pages can land on the same pixel. Each pixel keeps
     * the highest stage that reaches it, as painting every stage over the
     * ones before it would, whatever order the pages come in.
     */
    private paintPage(page: PipelinePageSlice) {
        const image = this.layerImage!;
        const stagesAt = this.layerStages!;
        const w = this.layerW;
        const h = this.layerH;
        const geom = this.geometry();
        if (geom === null) return;
        const dpr = window.devicePixelRatio || 1;
        const { pad, cellW, cellH } = geom;
        const pixels = new Uint32Array(image.data.buffer);
        const palette = this.pipeline.keys.map((_, i) => packColor(colors[i % colors.length]));

        // Cell size in CSS pixels, as the drawn size is rounded up there to
        // avoid sub-pixel gaps between neighbouring cells.
        const spanX = Math.max(1, Math.round(Math.ceil(cellW) * dpr));
        const spanY = Math.max(1, Math.round(Math.ceil(cellH) * dpr));

        // The columns painted, to copy only those onto the layer.
        let minX = w;
        let maxX = 0;
        for (const [i, cells] of page.stages.entries()) {
            const mark = i + 1;
            const color = palette[i];
            for (let k = page.lo; k < page.hi; k++) {
                const value = cells[k];
                if (value === 0) continue;
                // Slots are 1-based instruction indices; row 0 is slot 1.
                const x0 = Math.max(0, Math.floor((pad + (page.start + k) * cellW) * dpr));
                const y0 = Math.max(0, Math.floor((pad + (value - 1) * cellH) * dpr));
                const x1 = Math.min(w, x0 + spanX);
                const y1 = Math.min(h, y0 + spanY);
                if (x0 >= x1) continue;
                minX = Math.min(minX, x0);
                maxX = Math.max(maxX, x1);
                for (let y = y0; y < y1; y++) {
                    const row = y * w;
                    for (let x = x0; x < x1; x++) {
                        if (stagesAt[row + x] >= mark) continue;
                        stagesAt[row + x] = mark;
                        pixels[row + x] = color;
                    }
                }
            }
        }
        if (minX >= maxX) return;
        this.layer!.getContext("2d")!.putImageData(image, 0, 0, minX, 0, maxX - minX, h);
    }

    /**
     * Only draw if there is no outstanding draw call yet for this frame.
     */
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
        this.ro.disconnect();
    }

    draw() {
        const dpr = window.devicePixelRatio || 1;
        const w = Math.round(this.width * dpr);
        const h = Math.round(this.height * dpr);

        // Reassigning mains reallocating the Canvas' buffer.
        if (this.canvas.width !== w) this.canvas.width = w;
        if (this.canvas.height !== h) this.canvas.height = h;

        const ctx = this.canvas.getContext("2d")!;
        ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
        ctx.clearRect(0, 0, this.width, this.height);

        // A zero-sized canvas has no image data to create, and nothing of it
        // would be visible anyway.
        if (w > 0 && h > 0) {
            this.updateLayer(w, h);
            ctx.drawImage(this.layer!, 0, 0, this.width, this.height);
        }

        const geom = this.geometry();
        // The cycles a run in flight has yet to reach.
        if (geom !== null && !this.trace.done) {
            const x = geom.pad + this.trace.cycles * geom.cellW;
            ctx.fillStyle = PENDING_FILL;
            ctx.fillRect(x, 0, Math.max(0, geom.pad + geom.plotW - x), this.height);
        }

        // The selected span, then the playhead at its start. Both use the same
        // cell mapping as the stage cells, so they line up with the cycle they
        // refer to; they run the full height as time markers.
        const startX = geom === null
            ? 0
            : geom.pad + this.selection.start * geom.cellW;
        if (geom !== null && this.selection.end > this.selection.start) {
            const endX = geom.pad + (this.selection.end + 1) * geom.cellW;
            ctx.fillStyle = "rgba(0, 0, 0, 0.14)";
            ctx.fillRect(startX, 0, Math.max(1, endX - startX), this.height);
        }
        this.drawViewport(ctx, geom);

        ctx.fillStyle = "rgba(0, 0, 0, 0.6)";
        ctx.fillRect(startX - 1, 0, 2, this.height);
    }

    /** Outlines what the pipeline canvas shows, on the stage cells' mapping. */
    private drawViewport(ctx: CanvasRenderingContext2D, geom: Geometry | null) {
        const view = this.viewport;
        if (view === null || geom === null) return;
        const { pad, cellW, cellH } = geom;

        const x = pad + view.startCycle * cellW;
        const y = pad + view.startRow * cellH;
        const w = Math.max(MIN_BOX_PX, (view.endCycle - view.startCycle + 1) * cellW);
        const h = Math.max(MIN_BOX_PX, (view.endRow - view.startRow + 1) * cellH);

        ctx.fillStyle = "rgba(255, 255, 255, 0.16)";
        ctx.fillRect(x, y, w, h);
        ctx.strokeStyle = "rgba(0, 0, 0, 0.7)";
        ctx.lineWidth = 1;
        // Half-pixel inset so a 1px stroke lands on the pixel, not across two.
        ctx.strokeRect(x + 0.5, y + 0.5, Math.max(1, w - 1), Math.max(1, h - 1));
    }
    /** The cycle and row drawn under the pointer, or null with nothing to hit. */
    pointAt(e: PointerEvent): { cycle: number; row: number } | null {
        const geom = this.geometry();
        if (geom === null) return null;
        const { pad, plotW, plotH, cellW, cellH } = geom;

        // Inverts the cell mapping, in CSS pixels relative to the plot area, so
        // the cycle and row picked are the ones drawn under the pointer. The
        // padding counts as part of the nearest cell rather than dead space.
        const rect = this.canvas.getBoundingClientRect();
        const x = clamp01((e.clientX - rect.left - pad) / plotW) * plotW;
        const y = clamp01((e.clientY - rect.top - pad) / plotH) * plotH;

        const cycle = Math.min(this.pipeline.cycles - 1, Math.floor(x / cellW));
        const row = Math.min(
            this.trace.instructions.length - 1,
            Math.floor(y / cellH),
        );
        return { cycle: Math.max(0, cycle), row: Math.max(0, row) };
    }

    onPointerDown(e: PointerEvent) {
        if (!e.isPrimary || e.button !== 0) return;
        const at = this.pointAt(e);
        if (at === null) return;
        this.canvas.setPointerCapture(e.pointerId);
        // The modifier is latched for the whole gesture: releasing Ctrl midway
        // must not turn a selection into a jump.
        if (e.ctrlKey || e.metaKey) {
            this.drag = { mode: "select", anchor: at.cycle };
            this.selectRange({ start: at.cycle, end: at.cycle });
        } else {
            this.drag = { mode: "navigate" };
            this.goTo(at.cycle, at.row, 0.25);
        }
    }
    onPointerMove(e: PointerEvent) {
        const drag = this.drag;
        if (drag === null) return;
        const at = this.pointAt(e);
        if (at === null) return;
        if (drag.mode === "select") {
            this.selectRange({
                start: Math.min(drag.anchor, at.cycle),
                end: Math.max(drag.anchor, at.cycle),
            });
        } else {
            this.goTo(at.cycle, at.row, 0.25);
        }
    }
    onPointerUp(e: PointerEvent) {
        this.drag = null;
        if (this.canvas.hasPointerCapture(e.pointerId)) {
            this.canvas.releasePointerCapture(e.pointerId);
        }
    }
}
