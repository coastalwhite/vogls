import type {
    NodeId,
    ViewContext,
    ViewInstance,
    ViewSpec,
    ViewType,
} from "../layout/types.ts";
import { el } from "../dom.ts";

export type ChooserOption = { type: ViewType; label: string };

export type ChooserHandler = {
    /** The view types a chooser offers; never includes the chooser itself. */
    options(): ChooserOption[];
    /** Replaces the chooser's own node with the chosen view. */
    pick(nodeId: NodeId, type: ViewType): void;
};

let handler: ChooserHandler | null = null;

/** Set once by the workspace, before any chooser is built. */
export function setChooserHandler(next: ChooserHandler) {
    handler = next;
}

/** How well a query term matches a label; lower is better, `null` is none. */
function termScore(label: string, term: string): number | null {
    if (label === term) return 0;
    if (label.startsWith(term)) return 1;
    if (label.split(/\s+/).some((word) => word.startsWith(term))) return 2;
    if (label.includes(term)) return 3;
    // Its letters in order, e.g. "pstat" in "pipeline statistics".
    let at = 0;
    for (const ch of term) {
        at = label.indexOf(ch, at) + 1;
        if (at === 0) return null;
    }
    return 4;
}

/**
 * The options matching `query`, best first. Every word of the query must
 * match; ties, and every option when the query is blank, keep their order.
 */
export function rankOptions(options: ChooserOption[], query: string): ChooserOption[] {
    const terms = query.toLowerCase().split(/\s+/).filter((t) => t !== "");
    if (terms.length === 0) return options;
    const scored: { option: ChooserOption; score: number }[] = [];
    for (const option of options) {
        const label = option.label.toLowerCase();
        let score = 0;
        for (const term of terms) {
            const s = termScore(label, term);
            if (s === null) {
                score = -1;
                break;
            }
            score += s;
        }
        if (score >= 0) scored.push({ option, score });
    }
    // `sort` is stable, so equal scores stay in the given order.
    return scored.sort((a, b) => a.score - b.score).map(({ option }) => option);
}

/** The button an arrow key moves to from `from`, or `null` off the grid. */
function gridStep(grid: HTMLElement, from: HTMLElement, key: string): HTMLElement | null {
    const all = [...grid.children] as HTMLElement[];
    // The shown buttons come first; the rest only hold the grid's size.
    const buttons = all.filter((b) => !b.classList.contains("is-filtered"));
    const i = buttons.indexOf(from);
    if (i < 0) return null;
    // Columns are whatever the CSS grid laid out: count the first row.
    const top = all[0].offsetTop;
    const columns = Math.max(1, all.filter((b) => b.offsetTop === top).length);
    const steps: Record<string, number> = {
        ArrowLeft: -1,
        ArrowRight: 1,
        ArrowUp: -columns,
        ArrowDown: columns,
    };
    const step = steps[key];
    if (step === undefined) return null;
    return buttons[i + step] ?? null;
}

/**
 * A pane that asks what should live there: a search box over a grid of the
 * views, best match first. Also the empty workspace's placeholder, so the two
 * never drift apart.
 */
export class ChooserView implements ViewInstance {
    readonly root: HTMLElement;
    readonly title = "New View";

    private readonly choose: (type: ViewType) => void;
    private readonly search: HTMLInputElement;
    private readonly grid: HTMLDivElement;
    private readonly empty: HTMLParagraphElement;

    /** Every option, in the order offered. */
    private readonly all: ChooserOption[];
    /** The options matching the search, best first. */
    private ranked: ChooserOption[];

    constructor(choose: (type: ViewType) => void) {
        this.choose = choose;
        this.all = handler?.options() ?? [];
        this.ranked = this.all;

        this.root = el("div", "ws-chooser");
        this.search = el("input", "ws-chooser__search");
        this.search.type = "search";
        this.search.placeholder = "Search views";
        this.search.setAttribute("aria-label", "Search views");

        this.grid = el("div", "ws-chooser__options");
        this.empty = el("p", "ws-chooser__empty", "No view matches.");
        // Over the grid rather than under it, so the picker keeps its height.
        const results = el("div", "ws-chooser__results");
        results.append(this.grid, this.empty);

        this.search.addEventListener("input", () => this.render());
        this.search.addEventListener("keydown", (e) => this.onSearchKey(e));
        this.grid.addEventListener("keydown", (e) => this.onGridKey(e));

        this.root.append(el("p", "ws-chooser__hint", "Choose a view"), this.search, results);
        this.render();
    }

    /** Ranks the options against the search and lays out the grid. */
    private render(): void {
        const query = this.search.value;
        const ranked = rankOptions(this.all, query);
        this.ranked = ranked;
        // Every option keeps a cell, the filtered ones invisible after the
        // matches, so the grid never shrinks and the picker, centred in its
        // pane, does not shift under the search box while typing.
        const filtered = this.all.filter((option) => !ranked.includes(option));
        this.grid.replaceChildren(
            ...[...ranked, ...filtered].map((option, i) => {
                const btn = el("button", "ws-chooser__option", option.label);
                btn.type = "button";
                if (i >= ranked.length) btn.classList.add("is-filtered");
                // What Enter in the search box opens.
                else if (i === 0 && query.trim() !== "") btn.classList.add("is-top");
                btn.addEventListener("click", () => this.choose(option.type));
                return btn;
            }),
        );
        this.empty.hidden = ranked.length > 0;
    }

    private onSearchKey(e: KeyboardEvent): void {
        if (e.key === "Enter" && this.ranked.length > 0) {
            e.preventDefault();
            this.choose(this.ranked[0].type);
        } else if (e.key === "ArrowDown") {
            const first = this.grid.firstElementChild;
            if (first instanceof HTMLElement) {
                e.preventDefault();
                first.focus();
            }
        }
    }

    private onGridKey(e: KeyboardEvent): void {
        if (!(e.target instanceof HTMLElement)) return;
        const next = gridStep(this.grid, e.target, e.key);
        if (next !== null) {
            e.preventDefault();
            next.focus();
        } else if (e.key === "ArrowUp") {
            // Off the top row: back to the search.
            e.preventDefault();
            this.search.focus();
        }
    }

    destroy() {
        this.root.remove();
    }
}

export const chooserSpec: ViewSpec = {
    type: "chooser",
    label: "New View",
    // It is what a split creates, never something a split can contain.
    pickable: false,
    create: (_view: unknown, _ctx: ViewContext, nodeId: NodeId) =>
        new ChooserView((type) => handler?.pick(nodeId, type)),
};
