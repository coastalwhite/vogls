import { colors } from "./colors.ts";
import type { PipelineData, Trace } from "./types.ts";
import { EMPTY_PIPELINE, dataOf } from "./types.ts";
import type { CycleRange } from "./layout/types.ts";

/** Packs `#rrggbb` into the little-endian RGBA word an `ImageData` holds. */
function packColor(hex: string): number {
    const n = Number.parseInt(hex.slice(1), 16);
    const r = (n >> 16) & 0xff;
    const g = (n >> 8) & 0xff;
    const b = n & 0xff;
    return ((0xff << 24) | (b << 16) | (g << 8) | r) >>> 0;
}

export class ScrubberCanvas {
    width: number = 0;
    height: number = 0;

    dragging: boolean = false;
    selection: CycleRange;

    wrap: HTMLDivElement;
    canvas: HTMLCanvasElement;
    ro: ResizeObserver;

    trace: Trace;
    /** The pipeline data of `trace`, or an empty stand-in. */
    pipeline: PipelineData;

    layer: HTMLCanvasElement | null = null;
    layerW: number = 0;
    layerH: number = 0;

    goToCycle: (cycle: number, secs: number) => void;

    constructor(
        elem: HTMLElement,
        trace: Trace,
        selection: CycleRange,
        goToCycle: (cycle: number, secs: number) => void,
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
        // Seeking is a horizontal drag; the browser must not take it as a pan.
        this.canvas.style.touchAction = "none";
        this.wrap.appendChild(this.canvas);
        elem.appendChild(this.wrap);

        this.selection = selection;
        this.goToCycle = goToCycle;

        this.ro = new ResizeObserver((entries) => {
            const r = entries[0].contentRect;
            this.width = r.width;
            this.height = r.height;
            this.draw();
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

    setTrace(trace: Trace) {
        this.trace = trace;
        this.pipeline = dataOf(trace, "pipeline") ?? EMPTY_PIPELINE;
        this.layer = null;
        this.draw();
    }
    setSelection(selection: CycleRange) {
        this.selection = selection;
        this.draw();
    }

    buildLayer(w: number, h: number, dpr: number) {
        const layer = document.createElement("canvas");
        layer.width = w;
        layer.height = h;
        this.layer = layer;
        this.layerW = w;
        this.layerH = h;

        const cycles = this.pipeline.cycles;
        const numInstructions = this.trace.instructions.length;
        if (cycles === 0 || numInstructions === 0) return;

        const ctx = layer.getContext("2d")!;
        const image = ctx.createImageData(w, h);
        const pixels = new Uint32Array(image.data.buffer);

        // Cell size in CSS pixels, as the drawn size is rounded up there to
        // avoid sub-pixel gaps between neighbouring cells.
        const cellW = this.width / cycles;
        const cellH = this.height / numInstructions;
        const spanX = Math.max(1, Math.round(Math.ceil(cellW) * dpr));
        const spanY = Math.max(1, Math.round(Math.ceil(cellH) * dpr));

        // Later stages paint over earlier ones, as the stage-by-stage fills
        // they replace did.
        for (let i = 0; i < this.pipeline.keys.length; i++) {
            const color = packColor(colors[i % colors.length]);
            const stageTrace = this.pipeline.traces[i];
            for (let c = 0; c < cycles; c++) {
                const value = stageTrace[c];
                if (value === 0) continue;
                const x0 = Math.floor(c * cellW * dpr);
                const y0 = Math.floor(value * cellH * dpr);
                const x1 = Math.min(w, x0 + spanX);
                const y1 = Math.min(h, y0 + spanY);
                for (let y = Math.max(0, y0); y < y1; y++) {
                    const row = y * w;
                    for (let x = Math.max(0, x0); x < x1; x++) {
                        pixels[row + x] = color;
                    }
                }
            }
        }
        ctx.putImageData(image, 0, 0);
    }

    draw() {
        const dpr = window.devicePixelRatio || 1;
        const w = Math.round(this.width * dpr);
        const h = Math.round(this.height * dpr);
        this.canvas.width = w;
        this.canvas.height = h;

        const ctx = this.canvas.getContext("2d")!;
        ctx.scale(dpr, dpr);
        ctx.clearRect(0, 0, this.width, this.height);

        // A zero-sized canvas has no image data to create, and nothing of it
        // would be visible anyway.
        if (w > 0 && h > 0) {
            if (this.layer === null || this.layerW !== w || this.layerH !== h) {
                this.buildLayer(w, h, dpr);
            }
            ctx.drawImage(this.layer!, 0, 0, this.width, this.height);
        }

        // The selected span, then the playhead at its start.
        const span = Math.max(1, this.pipeline.cycles - 1);
        const startX = (this.selection.start / span) * this.width;
        if (this.selection.end > this.selection.start) {
            const endX = (this.selection.end / span) * this.width;
            ctx.fillStyle = "rgba(0, 0, 0, 0.14)";
            ctx.fillRect(startX, 0, Math.max(1, endX - startX), this.height);
        }
        ctx.fillStyle = "rgba(0, 0, 0, 0.6)";
        ctx.fillRect(startX - 1, 0, 2, this.height);
    }
    seek(e: PointerEvent) {
        const rect = this.canvas.getBoundingClientRect();
        const fraction = Math.max(
            0,
            Math.min(1, (e.clientX - rect.left) / rect.width),
        );
        const cycle = Math.round(fraction * (this.pipeline.cycles - 1));
        this.goToCycle(cycle, 0.25);
    }

    onPointerDown(e: PointerEvent) {
        if (!e.isPrimary || e.button !== 0) return;
        this.dragging = true;
        this.canvas.setPointerCapture(e.pointerId);
        this.seek(e);
    }
    onPointerMove(e: PointerEvent) {
        if (this.dragging) this.seek(e);
    }
    onPointerUp(e: PointerEvent) {
        this.dragging = false;
        if (this.canvas.hasPointerCapture(e.pointerId)) {
            this.canvas.releasePointerCapture(e.pointerId);
        }
    }
}
