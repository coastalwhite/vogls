import { closeBrackets, closeBracketsKeymap } from "@codemirror/autocomplete";
import {
    defaultKeymap,
    history,
    historyKeymap,
    indentLess,
    indentMore,
    toggleLineComment,
} from "@codemirror/commands";
import {
    HighlightStyle,
    indentUnit,
    StreamLanguage,
    syntaxHighlighting,
} from "@codemirror/language";
import type { StringStream } from "@codemirror/language";
import { highlightSelectionMatches, search, searchKeymap } from "@codemirror/search";
import { Annotation, EditorSelection, EditorState, Text, Transaction } from "@codemirror/state";
import type { StateCommand } from "@codemirror/state";
import { drawSelection, EditorView, keymap } from "@codemirror/view";
import type { ViewUpdate } from "@codemirror/view";
import { Tag } from "@lezer/highlight";
import { openMenu } from "../menu.ts";
import type { MenuItem } from "../menu.ts";
import type {
    View,
    ViewContext,
    ViewInstance,
    ViewSpec,
} from "../layout/types.ts";

const INDENT = "    ";

/* ---------- token tables ----------
   Module-level: expensive to build, and identical for every instance. */

const REGS: string[] = (() => {
    const r: string[] = [];
    for (let i = 0; i < 32; i++) {
        r.push("x" + i);
        r.push("f" + i);
    }
    r.push(
        "zero", "ra", "sp", "gp", "tp", "fp",
        "t0", "t1", "t2", "t3", "t4", "t5", "t6",
        "s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11",
        "a0", "a1", "a2", "a3", "a4", "a5", "a6", "a7",
        "ft0", "ft1", "ft2", "ft3", "ft4", "ft5", "ft6", "ft7", "ft8", "ft9", "ft10", "ft11",
        "fs0", "fs1", "fs2", "fs3", "fs4", "fs5", "fs6", "fs7", "fs8", "fs9", "fs10", "fs11",
        "fa0", "fa1", "fa2", "fa3", "fa4", "fa5", "fa6", "fa7",
        // a few common CSRs
        "mstatus", "mtvec", "mepc", "mcause", "mie", "mip", "mscratch", "mhartid", "misa",
        "satp", "sstatus", "stvec", "sepc", "scause", "sie", "sip", "sscratch",
    );
    return r.sort((x, y) => y.length - x.length); // longest-first: s11 before s1
})();

const INSTR: string[] = `
  lui auipc jal jalr
  beq bne blt bge bltu bgeu
  lb lh lw lbu lhu sb sh sw
  addi slti sltiu xori ori andi slli srli srai
  add sub sll slt sltu xor srl sra or and
  fence fence.i ecall ebreak
  csrrw csrrs csrrc csrrwi csrrsi csrrci
  lwu ld sd addiw slliw srliw sraiw addw subw sllw srlw sraw
  mul mulh mulhsu mulhu div divu rem remu
  mulw divw divuw remw remuw
  lr.w sc.w amoswap.w amoadd.w amoxor.w amoand.w amoor.w amomin.w amomax.w amominu.w amomaxu.w
  lr.d sc.d amoswap.d amoadd.d amoxor.d amoand.d amoor.d amomin.d amomax.d amominu.d amomaxu.d
  flw fsw fld fsd
  fmadd.s fmsub.s fnmsub.s fnmadd.s fadd.s fsub.s fmul.s fdiv.s fsqrt.s
  fsgnj.s fsgnjn.s fsgnjx.s fmin.s fmax.s feq.s flt.s fle.s fclass.s
  fcvt.w.s fcvt.wu.s fcvt.s.w fcvt.s.wu fmv.x.w fmv.w.x
  fadd.d fsub.d fmul.d fdiv.d fsqrt.d fcvt.s.d fcvt.d.s
  nop li la mv not neg negw sext.w seqz snez sltz sgtz
  beqz bnez blez bgez bltz bgtz bgt ble bgtu bleu
  j jr ret call tail
  csrr csrw csrs csrc csrwi csrsi csrci
  rdcycle rdtime rdinstret
  mret sret wfi sfence.vma
`.trim().split(/\s+/).sort((x, y) => y.length - x.length); // fence.i before fence

/* ---------- highlighting ----------
   A stream tokenizer, run by CodeMirror line by line from the last change and
   only as far as the viewport (the rest in idle time). The editor draws only
   the lines in view, each as its own element with a span per token, so
   neither the page's size nor the cost of an edit grows with the program. */

const REG_SET = new Set(REGS);
const INSTR_SET = new Set(INSTR);

/** One tag per token class; the colours are the `--syn-*` custom properties. */
const SYN = {
    comment: Tag.define(),
    string: Tag.define(),
    label: Tag.define(),
    directive: Tag.define(),
    reg: Tag.define(),
    instr: Tag.define(),
    number: Tag.define(),
};
type SynName = keyof typeof SYN;

const synStyle = HighlightStyle.define([
    { tag: SYN.comment, color: "var(--syn-comment)" },
    { tag: SYN.string, color: "var(--syn-string)" },
    { tag: SYN.label, color: "var(--syn-label)" },
    { tag: SYN.directive, color: "var(--syn-directive)" },
    { tag: SYN.reg, color: "var(--syn-reg)" },
    { tag: SYN.instr, color: "var(--syn-instr)" },
    { tag: SYN.number, color: "var(--syn-number)" },
]);

/** Whether the line so far is inside a block comment. */
type AsmState = { inBlock: boolean };

const WORD_RE = /^[.A-Za-z_$][\w$.]*/;
const NUMBER_RE = /^(?:0[xX][0-9a-fA-F]+|\d+)$/;

/** Reads the rest of a block comment, closing it if it ends on this line. */
function blockComment(stream: StringStream, state: AsmState): SynName {
    state.inBlock = !stream.skipTo("*/");
    if (state.inBlock) stream.skipToEnd();
    else stream.pos += 2;
    return "comment";
}

/** The same token classes the regex highlighter it replaces had. */
const asmLanguage = StreamLanguage.define<AsmState>({
    name: "riscv-asm",
    startState: () => ({ inBlock: false }),
    copyState: (state) => ({ ...state }),
    token(stream, state): SynName | null {
        if (state.inBlock) return blockComment(stream, state);
        if (stream.eatSpace()) return null;
        if (stream.match("#") || stream.match("//")) {
            stream.skipToEnd();
            return "comment";
        }
        if (stream.match("/*")) return blockComment(stream, state);
        if (stream.match(/^"(?:[^"\\]|\\.)*"?/)) return "string";
        const word = stream.match(WORD_RE) as RegExpMatchArray | null;
        if (word) {
            if (stream.eat(":")) return "label";
            if (word[0].startsWith(".")) return /^\.[A-Za-z_]/.test(word[0]) ? "directive" : null;
            if (REG_SET.has(word[0])) return "reg";
            if (INSTR_SET.has(word[0])) return "instr";
            return null;
        }
        // Numbers, and numeric local labels (`1:`) and their references (`1f`).
        const digits = stream.match(/^\d\w*/) as RegExpMatchArray | null;
        if (digits) {
            if (/^\d+$/.test(digits[0]) && stream.eat(":")) return "label";
            return NUMBER_RE.test(digits[0]) ? "number" : null;
        }
        stream.next();
        return null;
    },
    tokenTable: SYN,
    languageData: {
        commentTokens: { line: "#", block: { open: "/*", close: "*/" } },
        // Quotes for .string / .asciz, parentheses for memory operands like 0(sp).
        closeBrackets: { brackets: ["(", '"'] },
    },
});

/* ---------- editing commands ---------- */

/** Tab: indents the lines of a multi-line selection, else types an indent. */
const tabCommand: StateCommand = ({ state, dispatch }) => {
    const multiline = state.selection.ranges.some(
        (r) => state.doc.lineAt(r.from).number !== state.doc.lineAt(r.to).number,
    );
    if (multiline) return indentMore({ state, dispatch });
    dispatch(state.update(state.replaceSelection(INDENT), { scrollIntoView: true, userEvent: "input" }));
    return true;
};

/** Enter: keeps the line's indentation, and adds a level after a label. */
const enterCommand: StateCommand = ({ state, dispatch }) => {
    const changes = state.changeByRange((range) => {
        const line = state.doc.lineAt(range.from);
        const before = line.text.slice(0, range.from - line.from);
        const indent = indentOf(before) + (/:$/.test(before.trimEnd()) ? INDENT : "");
        const insert = "\n" + indent;
        return {
            changes: { from: range.from, to: range.to, insert },
            range: EditorSelection.cursor(range.from + insert.length),
        };
    });
    dispatch(state.update(changes, { scrollIntoView: true, userEvent: "input" }));
    return true;
};

/** The look; the palette comes from the page's `--ed-*` custom properties. */
const editorTheme = EditorView.theme({
    "&": { height: "100%", color: "var(--ed-text)", backgroundColor: "transparent" },
    "&.cm-focused": { outline: "none" },
    ".cm-scroller": { fontFamily: "inherit", lineHeight: "inherit" },
    ".cm-content": { padding: "12px 0", caretColor: "var(--ed-caret)" },
    ".cm-line": { padding: "0 14px" },
    ".cm-cursor, .cm-dropCursor": { borderLeftColor: "var(--ed-caret)" },
    ".cm-selectionBackground, &.cm-focused > .cm-scroller > .cm-selectionLayer .cm-selectionBackground, .cm-content ::selection":
        { backgroundColor: "var(--ed-sel)" },
    ".cm-selectionMatch": { backgroundColor: "var(--ed-sel)" },
});

/** Everything an editor has, but the document. */
const extensions = [
    history(),
    drawSelection(),
    EditorState.allowMultipleSelections.of(true),
    EditorState.tabSize.of(4),
    indentUnit.of(INDENT),
    EditorView.lineWrapping,
    asmLanguage,
    syntaxHighlighting(synStyle),
    closeBrackets(),
    search({ top: true }),
    highlightSelectionMatches(),
    keymap.of([
        { key: "Mod-/", run: toggleLineComment },
        { key: "Tab", run: tabCommand, shift: indentLess },
        { key: "Enter", run: enterCommand },
        ...closeBracketsKeymap,
        ...searchKeymap,
        ...historyKeymap,
        ...defaultKeymap,
    ]),
    editorTheme,
    EditorView.contentAttributes.of({
        "aria-label": "RISC-V assembly editor",
        spellcheck: "false",
        autocapitalize: "off",
        autocorrect: "off",
    }),
];

/* ---------- line helpers ---------- */

/** The leading run of spaces and tabs. Empty when the line has none. */
function indentOf(line: string): string {
    const m = /^[ \t]*/.exec(line);
    return m ? m[0] : "";
}

/* ---------- module state ---------- */

type ElfOpener = (name: string, bytes: Uint8Array) => void;

const instances = new Set<AssemblyView>();

/**
 * The program itself, held here rather than in any one view: views come and
 * go, and the program has to outlive them. Kept as the editor's own document,
 * so an edit costs no more than the lines it touches; the string is made only
 * when someone asks for it.
 */
let programDoc: Text = Text.of([""]);
let programText: string | null = "";

/** What the simulation runs. Valid with no assembly view open at all. */
export function assemblyText(): string {
    programText ??= programDoc.toString();
    return programText;
}

/** Replaces the program and re-renders every open assembly view. */
export function setAssemblyText(text: string): void {
    if (text === assemblyText()) return;
    programDoc = Text.of(text.split(/\r\n?|\n/));
    programText = text;
    for (const instance of instances) instance.showProgram();
}

/** Marks an edit copied from the view that made it, so it is not copied back. */
const mirrored = Annotation.define<boolean>();

let elfOpener: ElfOpener | null = null;

function el<K extends keyof HTMLElementTagNameMap>(
    tag: K,
    className?: string,
): HTMLElementTagNameMap[K] {
    const node = document.createElement(tag);
    if (className !== undefined) node.className = className;
    return node;
}

/**
 * The assembly editor, a CodeMirror view of the shared program. Instantiable
 * more than once; every instance edits the one program, so an edit in any of
 * them shows in the others and re-runs the simulation.
 */
export class AssemblyView implements ViewInstance {
    readonly root: HTMLElement;
    readonly title: string = "Assembly";
    readonly primary: boolean;

    private readonly ctx: ViewContext;
    private readonly editor: EditorView;
    private readonly menuButtons: HTMLButtonElement[] = [];
    private readonly fileInput: HTMLInputElement;

    constructor(view: Extract<View, { type: "assembly" }>, ctx: ViewContext) {
        this.ctx = ctx;
        this.primary = view.primary;

        this.root = el("div", "ws-assembly");
        const editor = el("div", "editor");

        const bar = el("div", "ws-assembly__menubar");
        bar.setAttribute("role", "menubar");
        bar.setAttribute("aria-label", "Assembly");
        for (const menu of this.menus()) {
            const btn = el("button", "ws-menubar__item");
            btn.type = "button";
            btn.setAttribute("role", "menuitem");
            btn.setAttribute("aria-haspopup", "menu");
            btn.setAttribute("aria-expanded", "false");
            btn.tabIndex = this.menuButtons.length === 0 ? 0 : -1;
            btn.textContent = menu.label;
            // Built at click time so the items can depend on current state.
            btn.addEventListener("click", () => openMenu(btn, menu.items()));
            bar.append(btn);
            this.menuButtons.push(btn);
        }
        bar.addEventListener("keydown", this.onMenubarKey);

        this.fileInput = el("input");
        this.fileInput.type = "file";
        this.fileInput.accept = ".elf,application/x-elf,application/x-executable";
        this.fileInput.hidden = true;
        bar.append(this.fileInput);

        this.root.append(bar, editor);
        this.fileInput.addEventListener("change", this.onElfChange);

        this.editor = new EditorView({
            state: this.freshState(),
            parent: editor,
        });
        instances.add(this);
    }

    /** A state on the current program, with no history behind it. */
    private freshState(): EditorState {
        return EditorState.create({
            doc: programDoc,
            extensions: [...extensions, EditorView.updateListener.of(this.onUpdate)],
        });
    }

    onRemount(): void {
        // Re-parenting can change the size the editor has to fill.
        this.editor.requestMeasure();
    }

    /** Pulls this view back in line with the shared program. */
    showProgram(): void {
        if (this.editor.state.doc.eq(programDoc)) return;
        this.editor.setState(this.freshState());
        this.editor.scrollDOM.scrollTop = 0;
    }

    destroy(): void {
        this.fileInput.removeEventListener("change", this.onElfChange);
        instances.delete(this);
        this.editor.destroy();
        this.root.remove();
    }

    /** Copies this view's edits to the program and to every other view. */
    private readonly onUpdate = (update: ViewUpdate): void => {
        if (!update.docChanged) return;
        if (update.transactions.some((tr) => tr.annotation(mirrored))) return;
        programDoc = update.state.doc;
        programText = null;
        for (const other of instances) {
            if (other === this) continue;
            // Each view keeps its own undo history, of its own edits.
            other.editor.dispatch({
                changes: update.changes,
                annotations: [mirrored.of(true), Transaction.addToHistory.of(false)],
            });
        }
        this.ctx.requestRun(false);
    };

    /** The menubar's fold-out menus. A new menu is one more entry here. */
    private menus(): { label: string; items: () => MenuItem[] }[] {
        return [
            {
                label: "File",
                items: () => [
                    {
                        kind: "item",
                        label: "Import Program…",
                        onSelect: () => this.fileInput.click(),
                    },
                ],
            },
        ];
    }

    /** Arrow keys walk the menubar, as a menubar is a single tab stop. */
    private readonly onMenubarKey = (e: KeyboardEvent): void => {
        const items = this.menuButtons;
        const from = items.indexOf(document.activeElement as HTMLButtonElement);
        if (from < 0 || items.length < 2) return;
        let to = from;
        if (e.key === "ArrowRight") to = (from + 1) % items.length;
        else if (e.key === "ArrowLeft") to = (from - 1 + items.length) % items.length;
        else if (e.key === "Home") to = 0;
        else if (e.key === "End") to = items.length - 1;
        else return;
        e.preventDefault();
        for (const [i, btn] of items.entries()) btn.tabIndex = i === to ? 0 : -1;
        items[to].focus();
    };

    private readonly onElfChange = async (): Promise<void> => {
        const file = this.fileInput.files?.[0];
        // Clear the input, or picking the same file again fires no `change`.
        this.fileInput.value = "";
        const open = elfOpener;
        if (!file || !open) return;
        open(file.name, new Uint8Array(await file.arrayBuffer()));
    };
}

export const assemblySpec: ViewSpec = {
    type: "assembly",
    label: "Assembly",
    create(view: View, ctx: ViewContext): ViewInstance {
        if (view.type !== "assembly") {
            throw new Error(`assemblySpec cannot create a "${view.type}" view`);
        }
        return new AssemblyView(view, ctx);
    },
};

/** The first assembly view opened, if one is still open. */
export function primaryAssembly(): AssemblyView | null {
    for (const instance of instances) {
        if (instance.primary) return instance;
    }
    return null;
}

/** How the program bar opens an ELF. Set once by main.ts. */
export function setElfOpener(open: ElfOpener): void {
    elfOpener = open;
}
