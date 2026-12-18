import "@fontsource/space-grotesk/latin-500.css";
import "@fontsource/space-grotesk/latin-700.css";
import "./style.css";
import "./layout/layout.css";
import initialAsm from "./initialAsm.S?raw";
import type { Trace } from "./types.ts";
import {
    ALL_DATA_POINTS,
    appendPage,
    dataOf,
    finishTrace,
    traceFromHeader,
} from "./types.ts";
import type { WorkerReply, WorkerRequest } from "./wasm/trace-worker.ts";
import { isTauri, NativeBackend } from "./native-backend.ts";

import { pipelineSvg } from "./svg.ts";
import { pagePool } from "./pool/pool.ts";
import { deflate, inflate } from "./pool/codec.ts";
import { installPoolVisualizer } from "./pool/visualizer.ts";
import { Workspace } from "./layout/workspace.ts";
import type { CycleRange } from "./layout/types.ts";
import { assemblyText, setAssemblyText, setElfOpener } from "./views/assembly.ts";
import { anyPipelineView } from "./views/pipeline.ts";
import { registerPopover } from "./menu.ts";

// Typing `visualizeBufferPool` in the console shows what the pool holds.
installPoolVisualizer(pagePool);

let pending = 0;
let cycles: CycleRange = { start: 0, end: 0 };

let timeoutId: number | null = null;

const el = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;

const central = el<HTMLDivElement>("central");
const numCyclesInput = el<HTMLInputElement>("numCyclesInput");
const procSelect = el<HTMLSelectElement>("procSelect");
const simStatusElem = el<HTMLDivElement>("simStatus");
const procConfigDetail = el<HTMLDivElement>("procConfigDetail");
const chipMenuBtn = el<HTMLButtonElement>("chipMenuBtn");
const chipMenuPanel = el<HTMLDivElement>("chipMenuPanel");
const chipMenuName = el<HTMLSpanElement>("chipMenuName");
const errorBar = el<HTMLDivElement>("errorBar");
const errorMessage = el<HTMLSpanElement>("errorMessage");
const simProgress = el<HTMLSpanElement>("simProgress");
const simStatusBtn = el<HTMLButtonElement>("simStatusBtn");
const simProgressPanel = el<HTMLDivElement>("simProgressPanel");

let currentTrace: Trace | null = null;

/**
 * Read live by every view, so the fields are updated in place rather than
 * replaced. `setTrace`/`setCurrentCycle` below keep them current.
 */
const viewCtx = {
    trace: null as Trace | null,
    cycles,
    goToCycle: (cycle: number) => setCurrentCycle(cycle),
    selectCycles: (range: CycleRange) => setCycleRange(range),
    requestRun: (immediate: boolean) =>
        immediate ? unstaggerRunSim() : staggerRunSim(),
};

const workspace = new Workspace(central, viewCtx);
// Detached views live in popups; none of them should outlive this page.
window.addEventListener("pagehide", () => workspace.closeDetached());

/** `currentTrace.cycles` as the views last saw it, for `onTraceGrow`. */
let shownCycles = 0;

/**
 * Shows `trace`. Passing the trace already shown, after appending pages to it
 * or finishing it, tells the views it grew rather than that it changed.
 */
function setTrace(trace: Trace) {
    const before = shownCycles;
    shownCycles = trace.cycles;
    if (trace === currentTrace) {
        workspace.broadcastGrow(trace, before);
    } else {
        // Nothing shows the trace this one replaces any more, so its pages go.
        if (currentTrace !== null && currentTrace.id !== trace.id) pagePool.drop(currentTrace.id);
        currentTrace = trace;
        viewCtx.trace = trace;
        workspace.broadcastTrace(trace);
    }
    onShareTrace();
}

function setCurrentCycle(cycle: number) {
    setCycleRange({ start: cycle, end: cycle });
}

/** The selected cycles. Collapsed (`start === end`) is a single cycle. */
function setCycleRange(next: CycleRange) {
    const start = Math.min(next.start, next.end);
    const end = Math.max(next.start, next.end);
    cycles = { start, end };
    viewCtx.cycles = cycles;
    workspace.broadcastCycle(cycles);
}

// In the desktop app the simulator runs natively; on the web, in wasm.
const worker = isTauri()
    ? new NativeBackend()
    : new Worker(new URL("./wasm/trace-worker.ts", import.meta.url), {
          type: "module",
      });
function postToWorker(request: WorkerRequest) {
    worker.postMessage(request);
}
/** Cycles asked of the run in flight, for the progress readout. */
let requestedCycles = 0;
/** Cycles the run in flight has sent so far. */
let reachedCycles = 0;
/**
 * The trace of the run in flight, filled page by page. It is shown from its
 * header on, so the views fill in as the run goes.
 */
let incoming: Trace | null = null;
/** A broadcast of `incoming` already scheduled for the next frame, if any. */
let traceFrame: number | null = null;

/**
 * Shows the pages that arrived since the last frame. Pages can come far
 * faster than the views can redraw, so they are passed on at most once a
 * frame.
 */
function scheduleTraceBroadcast() {
    if (traceFrame !== null) return;
    traceFrame = requestAnimationFrame(() => {
        traceFrame = null;
        if (incoming === null) return;
        try {
            setTrace(incoming);
        } catch (err) {
            showError(`Cannot show the trace: ${describeError(err)}`);
        }
    });
}
function cancelTraceBroadcast() {
    if (traceFrame === null) return;
    cancelAnimationFrame(traceFrame);
    traceFrame = null;
}

/** Ends the run in flight where it got to, and shows it as it stands. */
function settleIncoming() {
    const trace = incoming;
    incoming = null;
    cancelTraceBroadcast();
    if (trace === null) return;
    finishTrace(trace);
    setTrace(trace);
}
/** When the run in flight started, and when it stopped. */
let runStarted: number | null = null;
let runEnded: number | null = null;
/** Moves the clock between pages, which are far apart. */
let progressTicker: number | null = null;
/** Shown instead of a count: no run yet, or why there is no run. */
let progressNote: string | null = "No simulation has run yet.";

/** A duration, at the coarsest precision that still says something. */
function formatDuration(ms: number): string {
    const secs = ms / 1000;
    if (secs < 10) return `${secs.toFixed(1)}s`;
    // Rounded to the unit before it is split, so 119.6s cannot come out as
    // `1m 60s`, and 59.7s reads as `1m 00s` rather than `60s`.
    const whole = Math.round(secs);
    if (whole < 60) return `${whole}s`;
    if (whole < 3600) {
        return `${Math.floor(whole / 60)}m ${String(whole % 60).padStart(2, "0")}s`;
    }
    const mins = Math.round(whole / 60);
    return `${Math.floor(mins / 60)}h ${String(mins % 60).padStart(2, "0")}m`;
}

/** How far the run got, and how long it is taking. */
function renderProgress() {
    if (progressNote !== null) {
        simProgress.textContent = progressNote;
        return;
    }
    const lines = [
        `${reachedCycles.toLocaleString()} / ${requestedCycles.toLocaleString()} cycles`,
    ];
    if (runStarted !== null) {
        const elapsed = (runEnded ?? performance.now()) - runStarted;
        if (runEnded !== null) {
            lines.push(`took ${formatDuration(elapsed)}`);
        } else {
            const left = requestedCycles - reachedCycles;
            // A rate needs both a little time and a little progress behind it
            // to mean anything; until then the elapsed time stands alone.
            const canEstimate = elapsed > 250 &&
                reachedCycles > 0 &&
                Number.isFinite(left) &&
                left > 0;
            const remaining = (left * elapsed) / reachedCycles;
            lines.push(
                canEstimate
                    ? `${formatDuration(elapsed)} elapsed, about ${
                        formatDuration(remaining)
                    } left`
                    : `${formatDuration(elapsed)} elapsed`,
            );
        }
    }
    simProgress.textContent = lines.join("\n");
}

function startProgressTicker() {
    if (progressTicker !== null) return;
    // Progress comes with each page, which on a slow core is many seconds
    // apart. The clock has to move in between.
    progressTicker = window.setInterval(renderProgress, 1000);
}
function stopProgressTicker() {
    if (progressTicker === null) return;
    clearInterval(progressTicker);
    progressTicker = null;
}

/** The readout behind the spinner. `null` is a message rather than a count. */
function showProgress(cycles: number | null, note?: string) {
    if (cycles === null) {
        progressNote = note ?? "No simulation has run yet.";
        stopProgressTicker();
    } else {
        progressNote = null;
        reachedCycles = cycles;
    }
    renderProgress();
}
showProgress(null);

function describeError(err: unknown): string {
    return err instanceof Error ? err.message : String(err);
}

function settleStatus(ok: boolean) {
    if (pending > 0) return;
    simStatusElem.innerHTML = ok ? `<img src="check.svg"/>` : "";
    // The run is over whether or not its result could be shown, so stop the
    // clock rather than leave it counting up against a finished run.
    if (runStarted !== null && runEnded === null) runEnded = performance.now();
    stopProgressTicker();
    renderProgress();
}

worker.onmessage = (e: MessageEvent<WorkerReply>) => {
    const reply = e.data;
    if (reply.kind === "traceHeader") {
        // The run before, if one was cut short, stays where it got to.
        settleIncoming();
        try {
            incoming = traceFromHeader(reply.header, reply.numCycles);
            setTrace(incoming);
        } catch (err) {
            incoming = null;
            showError(`Cannot show the trace: ${describeError(err)}`);
        }
        return;
    }
    if (reply.kind === "tracePage") {
        if (incoming === null) return;
        try {
            appendPage(incoming, reply.page);
            showProgress(incoming.cycles);
            scheduleTraceBroadcast();
        } catch (err) {
            // A page that does not fit leaves the trace as it was, which is
            // still whole up to there: it ends at that point.
            showError(`Cannot read the trace past cycle ${incoming.cycles}: ${
                describeError(err)
            }`);
            settleIncoming();
        }
        return;
    }
    if (reply.kind === "disassemble") {
        onDisassembled(reply);
        return;
    }

    pending = Math.max(0, pending - 1);
    let ok = false;
    const trace = incoming;
    try {
        if ("error" in reply) {
            showError(
                trace === null
                    // It failed before its design was built: the last good
                    // trace stays; the message says why it is stale.
                    ? reply.error
                    : `${reply.error} (the trace stops at cycle ${trace.cycles})`,
            );
        } else if (trace !== null) {
            // Without a trace, a page that could not be read already said why.
            clearError();
            showProgress(reply.cycles);
            ok = true;
        }
        settleIncoming();
    } catch (err) {
        // The run finished; showing it is what failed.
        incoming = null;
        ok = false;
        showError(`Cannot show the trace: ${describeError(err)}`);
    } finally {
        settleStatus(ok);
    }
};

// The worker died, e.g. while loading the wasm module, and will not answer
// the runs still pending.
worker.onerror = (e) => {
    e.preventDefault();
    pending = 0;
    // What arrived of the run in flight is whole up to where it stopped.
    try {
        settleIncoming();
    } catch {
        incoming = null;
    }
    simStatusElem.innerHTML = "";
    showProgress(null, "The simulator stopped.");
    showError(`The simulator stopped working: ${e.message || "unknown error"}`);
};

function showError(message: string) {
    errorMessage.innerText = message;
    errorBar.hidden = false;
}
function clearError() {
    errorBar.hidden = true;
    errorMessage.innerText = "";
}
document.getElementById("errorDismissBtn")!.addEventListener("click", clearError);

/**
 * Turns an ELF executable into assembly in the editor, laid out for the
 * selected core. The result arrives in `onDisassembled`.
 */
function openElf(name: string, elf: Uint8Array) {
    const proc = selectedProc();
    postToWorker({ kind: "disassemble", proc, config: readProcConfig(proc), elf, name });
    simStatusElem.innerHTML = `<img src="spinner.svg" class="spinner"/>`;
}

function onDisassembled(reply: Extract<WorkerReply, { kind: "disassemble" }>) {
    try {
        if ("error" in reply) {
            // The editor keeps what it had.
            showError(`Cannot open ${reply.name}: ${reply.error}`);
            return;
        }
        clearError();
        setAssemblyText(reply.assembly);
        // Starts a run of its own, which takes the spinner over from here.
        unstaggerRunSim();
    } catch (err) {
        showError(`Cannot open ${reply.name}: ${describeError(err)}`);
    } finally {
        settleStatus(false);
    }
}

setElfOpener(openElf);

type ConfigField = {
    id: string;
    type: "checkbox";
    title: string;
    default: boolean;
};

const procConfigFields: Record<string, ConfigField[]> = {
    "picorv32": [
        { "id": "enable_mul", "type": "checkbox", "title": "Enable MUL", 'default': true },
        { "id": "enable_div", "type": "checkbox", "title": "Enable DIV", 'default': true },
        { "id": "two_stage_shift", "type": "checkbox", "title": "Enable Two Stage Shift", "default": false },
        { "id": "barrel_shifter", "type": "checkbox", "title": "Enable Barrel Shifter", "default": false },
        { "id": "two_cycle_compare", "type": "checkbox", "title": "Enable Two Cycle Compare", "default": false },
        { "id": "two_cycle_alu", "type": "checkbox", "title": "Enable Two Cycle ALU", "default": false },
        { "id": "enable_fast_mul", "type": "checkbox", "title": "Enable FastMul", "default": false },
    ],
    "ibex": [
        { "id": "wb_stage", "type": "checkbox", "title": "Writeback Stage", 'default': false },
    ],
    "neorv32": [
    ],
    "hazard3": [
        { "id": "extension_m", "type": "checkbox", "title": "Enable M Extension", "default": true },
        { "id": "mul_fast", "type": "checkbox", "title": "Single-Cycle Multiply", "default": false },
        { "id": "mulh_fast", "type": "checkbox", "title": "Single-Cycle Mulh", "default": false },
        { "id": "muldiv_unroll_2", "type": "checkbox", "title": "Two Muldiv Steps per Cycle", "default": false },
        { "id": "reduced_bypass", "type": "checkbox", "title": "Reduced Bypass Network", "default": false },
        { "id": "branch_predictor", "type": "checkbox", "title": "Branch Predictor", "default": false },
        { "id": "fast_branchcmp", "type": "checkbox", "title": "Fast Branch Compare", "default": true },
    ],
    "kianv": [
    ],
};

function selectedProc(): string {
    return procSelect.value in procConfigFields ? procSelect.value : "ibex";
}

function runSim() {
    const proc = selectedProc();
    postToWorker({
        kind: "trace",
        proc,
        program: assemblyText(),
        config: readProcConfig(proc),
        numCycles: numCyclesInput.valueAsNumber,
        // Every point for now; views do not yet declare what they consume.
        dataPoints: ALL_DATA_POINTS,
    });
    requestedCycles = numCyclesInput.valueAsNumber;
    runStarted = performance.now();
    runEnded = null;
    showProgress(0);
    startProgressTicker();
    pending += 1;
    simStatusElem.innerHTML = `<img src="spinner.svg" class="spinner"/>`;
}

function readProcConfig(proc: string): Record<string, boolean> {
    const config: Record<string, boolean> = {};
    for (const field of procConfigFields[proc]) {
        const elem = document.getElementById(`pcf-${field["id"]}`);
        if (!(elem instanceof HTMLInputElement)) {
            throw Error("Not an input");
        }
        switch (field["type"]) {
            case "checkbox":
                config[field["id"]] = elem.checked;
                break;
        }
    }
    return config;
}

function staggerRunSim() {
    if (timeoutId !== null) clearTimeout(timeoutId);
    timeoutId = setTimeout(() => {
        timeoutId = null;
        runSim();
    }, 1000);
}
function unstaggerRunSim() {
    if (timeoutId !== null) clearTimeout(timeoutId);
    timeoutId = null;
    runSim();
}
/** Rebuilds the config fields for the selected processor, at their defaults. */
function buildProcConfig() {
    const procSelectValue = procSelect.value;
    chipMenuName.innerText =
        procSelect.options[procSelect.selectedIndex]?.text ?? procSelectValue;
    let s =`<table><colgroup><col span="1" style="width: 50%;"><col span="1" style="width: 50%;"></colgroup>`;
    for (const field of procConfigFields[procSelectValue]) {
        switch (field["type"]) {
            case "checkbox":
                s += `<tr><td>${field["title"]}</td><td><input type="checkbox" id="pcf-${field["id"]}" ${field["default"] ? 'checked' : ''} /></td></tr>`;
                break;
        }
    }
    s += '</table>'
    // Leave it truly empty when the chip has no options, so the panel's
    // `:not(:empty)` separator stays off.
    procConfigDetail.innerHTML = procConfigFields[procSelectValue].length ? s : "";

    for (const field of procConfigFields[procSelectValue]) {
        const elem = document.getElementById(`pcf-${field["id"]}`);
        let f = staggerRunSim;
        switch (field["type"]) {
            case "checkbox": f = unstaggerRunSim; break;
        }
        elem!.addEventListener("input", f);
    }
}
function onProcSelect() {
    buildProcConfig();
    unstaggerRunSim();
}

/* ---------- shareable link ---------- */

/** The program a link opens with, as assembly. */
type SharedProgram = { kind: "asm"; text: string };

type ShareState = {
    proc: string;
    program: SharedProgram;
    config: Record<string, boolean>;
    cycles: string;
};

function isSharedProgram(p: any): p is SharedProgram {
    return p?.kind === "asm" && typeof p.text === "string";
}

/** The state as deflated JSON. */
const SHARE_PARAM = "z";

function bytesToBase64Url(bytes: Uint8Array): string {
    let bin = "";
    for (const b of bytes) bin += String.fromCharCode(b);
    return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}
function bytesFromBase64Url(b64: string): Uint8Array {
    const bin = atob(b64.replace(/-/g, "+").replace(/_/g, "/"));
    return Uint8Array.from(bin, (c) => c.charCodeAt(0));
}

async function shareLink(): Promise<string> {
    const proc = procSelect.value;
    const state: ShareState = {
        proc,
        program: { kind: "asm", text: assemblyText() },
        config: readProcConfig(proc),
        cycles: numCyclesInput.value,
    };
    const url = new URL(window.location.href);
    const json = new TextEncoder().encode(JSON.stringify(state));
    url.hash = `${SHARE_PARAM}=${bytesToBase64Url(await deflate(json))}`;
    return url.toString();
}

async function readShareState(): Promise<ShareState | null> {
    const params = new URLSearchParams(window.location.hash.slice(1));
    const encoded = params.get(SHARE_PARAM);
    if (!encoded) return null;
    try {
        const json = new TextDecoder().decode(await inflate(bytesFromBase64Url(encoded)));
        const state = JSON.parse(json);
        if (!(state.proc in procConfigFields) || !isSharedProgram(state.program)) {
            return null;
        }
        return state;
    } catch (e) {
        console.warn("Ignoring malformed share link", e);
        return null;
    }
}

/** Loads a shared state, falling back to the defaults for anything missing. */
function applyShareState(state: ShareState | null) {
    setAssemblyText(state?.program.text ?? initialAsm);
    numCyclesInput.value = state?.cycles ?? "500";
    if (state) procSelect.value = state.proc;
    buildProcConfig();
    for (const field of procConfigFields[procSelect.value]) {
        const value = state?.config?.[field.id];
        const elem = document.getElementById(`pcf-${field.id}`);
        if (typeof value === "boolean" && elem instanceof HTMLInputElement) {
            elem.checked = value;
        }
    }
}

setCurrentCycle(0);
applyShareState(await readShareState());
unstaggerRunSim();

numCyclesInput.addEventListener("input", staggerRunSim);
procSelect.addEventListener("change", onProcSelect);

registerPopover({ trigger: chipMenuBtn, panel: chipMenuPanel });
registerPopover({ trigger: simStatusBtn, panel: simProgressPanel });
registerPopover({ trigger: el<HTMLButtonElement>("infoBtn"), panel: el<HTMLDivElement>("infoPanel") });

/* ---------- share menu ---------- */

const shareBtn = el<HTMLButtonElement>("shareBtn");
const sharePanel = el<HTMLDivElement>("sharePanel");
const shareTabs = {
    image: [el<HTMLButtonElement>("shareTabImage"), el<HTMLDivElement>("sharePaneImage")],
    link: [el<HTMLButtonElement>("shareTabLink"), el<HTMLDivElement>("sharePaneLink")],
} as const;
const svgStartRange = el<HTMLInputElement>("svgStartRange");
const svgStartInput = el<HTMLInputElement>("svgStartInput");
const svgEndRange = el<HTMLInputElement>("svgEndRange");
const svgEndInput = el<HTMLInputElement>("svgEndInput");
const svgRangeFill = el<HTMLDivElement>("svgRangeFill");
const svgLimitPc = el<HTMLInputElement>("svgLimitPc");
const svgSpacing = el<HTMLInputElement>("svgSpacing");
const svgPreview = el<HTMLDivElement>("svgPreview");
const svgInfo = el<HTMLSpanElement>("svgInfo");
const shareLinkInput = el<HTMLInputElement>("shareLinkInput");

let svgStart = 0;
let svgEnd = 0;
let svgText = "";

function selectShareTab(tab: keyof typeof shareTabs) {
    for (const [name, [btn, pane]] of Object.entries(shareTabs)) {
        btn.setAttribute("aria-selected", name === tab ? "true" : "false");
        pane.hidden = name !== tab;
    }
    if (tab === "link") refreshShareLink();
}

registerPopover({
    trigger: shareBtn,
    panel: sharePanel,
    onOpenChange: (open) => {
        if (!open) return;
        // Default to the part of the pipeline that is on screen.
        const visible = anyPipelineView()?.visibleCycles();
        if (visible) [svgStart, svgEnd] = visible;
        refreshShareLink();
        onShareTrace();
    },
});

/** Counts SVG pictures asked for, so a slow one cannot replace a newer one. */
let svgTicket = 0;

/** Clamps the range to the trace, syncs every control, and redraws. */
function updateSvg() {
    if (sharePanel.hidden || currentTrace === null) return;
    const last = Math.max(0, (dataOf(currentTrace, "pipeline")?.cycles ?? 0) - 1);
    svgStart = Math.min(Math.max(0, Math.round(svgStart) || 0), last);
    svgEnd = Math.min(Math.max(svgStart, Math.round(svgEnd) || 0), last);
    for (const range of [svgStartRange, svgEndRange]) range.max = last.toString();
    svgStartRange.value = svgStartInput.value = svgStart.toString();
    svgEndRange.value = svgEndInput.value = svgEnd.toString();
    // The thumb centre travels across the track minus one thumb width.
    const frac = (v: number) => (last === 0 ? 0 : v / last);
    svgRangeFill.style.left = `calc(0.5rem + (100% - 1rem) * ${frac(svgStart)})`;
    svgRangeFill.style.right = `calc(0.5rem + (100% - 1rem) * ${1 - frac(svgEnd)})`;
    // When the thumbs overlap, the end thumb is on top; at the far right it
    // could then only move left, so lift the start thumb above it instead.
    svgStartRange.style.zIndex = svgStart === last ? "2" : "1";
    svgEndRange.style.zIndex = svgStart === last ? "1" : "2";
    svgSpacing.disabled = !svgLimitPc.checked;

    const spacing = Math.max(0, parseInt(svgSpacing.value) || 0);
    const cycles = svgEnd - svgStart + 1;
    // The pages come from the pool, so the picture follows a moment later;
    // only the newest one asked for is shown.
    const ticket = ++svgTicket;
    pipelineSvg(currentTrace, {
        start: svgStart,
        end: svgEnd,
        spacing: svgLimitPc.checked ? spacing : null,
    }).then(
        (text) => {
            if (ticket !== svgTicket) return;
            svgText = text;
            svgPreview.innerHTML = svgText;
            svgInfo.innerText = `${cycles} cycles`;
        },
        (err) => {
            // A trace replaced meanwhile has had its pages dropped; the newer
            // picture is on its way.
            if (ticket !== svgTicket) return;
            showError(`Cannot draw the SVG: ${describeError(err)}`);
        },
    );
}

/** Counts link builds, so a slow one cannot replace a newer one. */
let shareLinkTicket = 0;

/** Rebuilds the link in the share panel. */
function refreshShareLink() {
    const ticket = ++shareLinkTicket;
    shareLink().then(
        (url) => {
            if (ticket === shareLinkTicket) shareLinkInput.value = url;
        },
        (err) => console.warn("Cannot build the share link", err),
    );
}

function onShareTrace() {
    if (sharePanel.hidden) return;
    updateSvg();
}

shareTabs.image[0].addEventListener("click", () => selectShareTab("image"));
shareTabs.link[0].addEventListener("click", () => selectShareTab("link"));

// The start control pushes the end along (and vice versa) rather than
// refusing to move past it.
function setStart(v: number) {
    svgStart = v;
    if (svgEnd < svgStart) svgEnd = svgStart;
    updateSvg();
}
function setEnd(v: number) {
    svgEnd = v;
    if (svgStart > svgEnd) svgStart = svgEnd;
    updateSvg();
}
svgStartRange.addEventListener("input", () => setStart(svgStartRange.valueAsNumber));
svgEndRange.addEventListener("input", () => setEnd(svgEndRange.valueAsNumber));
svgStartInput.addEventListener("change", () => setStart(svgStartInput.valueAsNumber));
svgEndInput.addEventListener("change", () => setEnd(svgEndInput.valueAsNumber));
svgLimitPc.addEventListener("change", updateSvg);
svgSpacing.addEventListener("input", updateSvg);

el<HTMLButtonElement>("svgDownloadBtn").addEventListener("click", () => {
    const url = URL.createObjectURL(new Blob([svgText], { type: "image/svg+xml" }));
    const a = document.createElement("a");
    a.href = url;
    a.download = `pipeline-${procSelect.value}-${svgStart}-${svgEnd}.svg`;
    a.click();
    URL.revokeObjectURL(url);
});

async function copyWithFeedback(btn: HTMLButtonElement, text: string) {
    const label = btn.innerText;
    try {
        await navigator.clipboard.writeText(text);
        btn.innerText = "Copied";
    } catch {
        btn.innerText = "Copy failed";
    }
    setTimeout(() => (btn.innerText = label), 1500);
}
const svgCopyBtn = el<HTMLButtonElement>("svgCopyBtn");
svgCopyBtn.addEventListener("click", () => copyWithFeedback(svgCopyBtn, svgText));
const shareLinkCopyBtn = el<HTMLButtonElement>("shareLinkCopyBtn");
// Copies the link as shown, which is current: it is rebuilt whenever the
// panel opens. Rebuilding it here would await the compression first, and some
// browsers refuse a clipboard write that far from the click.
shareLinkCopyBtn.addEventListener("click", () =>
    copyWithFeedback(shareLinkCopyBtn, shareLinkInput.value),
);
shareLinkInput.addEventListener("focus", () => shareLinkInput.select());


