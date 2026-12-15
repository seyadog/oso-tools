import { PANEL_ONLY } from "./chrome";
// What AI agents ask of oso, for the person to answer: a window per request (they queue), always naming who asks,
// from which terminal, on which host and the exact command. And the record of what was asked.

import { ApprovalDecision, ApprovalRequest, AuditEntry, Backend } from "./api";
import { clear, el, openModal } from "./dom";
import { writeCommand } from "./sudo";

export function actionTitle(r: ApprovalRequest): string {
  switch (r.action) {
    case "sudo":
      return "Sudo password on this device";
    case "run_with":
      return `${r.label} wants to run a command with secrets`;
    case "tunnel":
      return `${r.label} wants to change a tunnel`;
    case "put":
      return `${r.label} wants to send files to a server`;
    case "get":
      return `${r.label} wants to bring files from a server`;
    default:
      return `${r.label} wants to run a command`;
  }
}

function cmdPre(command: string): HTMLElement {
  const pre = el("pre", { class: "cmd" });
  writeCommand(pre, command);
  return pre;
}

/** One line for the audit list. */
export function auditLine(e: AuditEntry): string {
  const what = e.command ? `${e.action}: ${e.command}` : e.action;
  const where = e.host ? ` on ${e.host}` : "";
  const code = e.exit_code != null ? ` (exit ${e.exit_code})` : "";
  return `${what}${where} → ${e.decision.replace(/_/g, " ")}${code}`;
}

export interface QueueCtx {
  be: Backend;
  /** Puts the command in a terminal for the person to run themselves (nothing is sent to the agent). */
  openInTerminal(r: ApprovalRequest): Promise<void>;
}

/**
 * What agents ask, waiting for an answer. By default each one is shown in a window over everything else, one at a time
 * (they queue). While the side panel is open (`inline`), no window is shown: the panel lists them and answers them.
 */
export class ApprovalQueue {
  private queue: ApprovalRequest[] = [];
  private root: HTMLElement | null = null;
  private inline = false;
  private listeners: (() => void)[] = [];
  private pushListeners: ((r: ApprovalRequest) => void)[] = [];

  /** "Allow all": requests are allowed without asking, except those on a production host and sudo and run_with. oso remembers it (settings.json), also after a restart. */
  private allowAllOn = false;
  /** "Allow all, production too": its own button; production requests go through as well. */
  private allowProdOn = false;

  constructor(private ctx: QueueCtx) {}

  get allowAll(): boolean {
    return this.allowAllOn;
  }

  get allowProd(): boolean {
    return this.allowAllOn && this.allowProdOn;
  }

  /** Reads what oso remembered (Allow all or Ask) when the window starts. */
  async restore() {
    try {
      this.allowAllOn = await this.ctx.be.allowAll();
      this.allowProdOn = await this.ctx.be.allowProd();
      this.changed();
    } catch {
      /* the old way: Ask */
    }
  }

  /** What "Allow all" may answer by itself: a command or a tunnel. Never sudo or a command with a secret: those always wait for a person. File copies and commands are covered. */
  private coveredByAllowAll(r: ApprovalRequest): boolean {
    return (!r.production || this.allowProd) && !["sudo", "run_with"].includes(r.action);
  }

  /** Ask (false, false), Allow all (true, false) or Allow all with production (true, true). */
  setMode(all: boolean, prod: boolean) {
    this.allowProdOn = all && prod;
    void this.ctx.be.setAllowProd(this.allowProdOn).catch(() => {});
    this.setAllowAll(all);
  }

  setAllowAll(on: boolean) {
    this.allowAllOn = on;
    void this.ctx.be.setAllowAll(on).catch(() => {});
    if (on) for (const r of this.queue.filter((x) => this.coveredByAllowAll(x))) void this.answer(r, "once");
    else this.changed();
  }

  push(r: ApprovalRequest) {
    if (this.allowAllOn && this.coveredByAllowAll(r)) {
      void this.ctx.be.approvalAnswer(r.id, "once").catch(() => false);
      return;
    }
    this.queue.push(r);
    this.changed();
    this.pushListeners.forEach((f) => f(r));
  }

  /** The engine gave up waiting for this one (no answer in time): no card for it any more. */
  drop(id: number) {
    if (!this.queue.some((x) => x.id === id)) return;
    this.queue = this.queue.filter((x) => x.id !== id);
    this.changed();
  }

  /** Called when a new request arrives (not when one is answered). */
  onPush(f: (r: ApprovalRequest) => void) {
    this.pushListeners.push(f);
  }

  get pending(): number {
    return this.queue.length;
  }

  /** Everything waiting, oldest first. */
  list(): ApprovalRequest[] {
    return [...this.queue];
  }

  /** Called whenever something is added or answered. */
  onChange(f: () => void) {
    this.listeners.push(f);
  }

  /** True while another place (the side panel) shows and answers the requests, so no window is needed. */
  setInline(on: boolean) {
    if (this.inline === on) return;
    this.inline = on;
    this.draw();
  }

  private changed() {
    this.draw();
    this.listeners.forEach((f) => f());
  }

  /** Answers one request, from the window or from the panel. A request answered twice counts once. */
  async answer(r: ApprovalRequest, d: ApprovalDecision) {
    if (!this.queue.includes(r)) return;
    this.queue = this.queue.filter((x) => x !== r);
    this.changed();
    if (d === "terminal") await this.ctx.openInTerminal(r).catch(() => {});
    await this.ctx.be.approvalAnswer(r.id, d).catch(() => false);
  }

  private draw() {
    const r = this.inline ? undefined : this.queue[0];
    if (!r) {
      this.root?.remove();
      this.root = null;
      return;
    }
    if (!this.root) {
      this.root = el("div", { id: "approval-bg", class: "show" });
      document.body.append(this.root);
    }
    const root = this.root;
    clear(root);
    const btn = (cls: string, text: string, d: ApprovalDecision, act: string) => {
      const b = el("button", { class: `btn ${cls}`.trim(), type: "button", "data-act": act }, text);
      b.onclick = () => void this.answer(r, d);
      return b;
    };
    const deny = btn("", "Deny", "deny", "approval-deny");
    // a copy of files is not something to type into a terminal: only commands have that button
    const transfer = r.action === "put" || r.action === "get";
    const isSudo = r.action === "sudo";
    const actions = el("div", { class: "actions" }, transfer || PANEL_ONLY ? null : btn("", "Open in a terminal", "terminal", "approval-terminal"), deny, btn("primary", isSudo ? "Allow and use the sudo password" : "Allow once", "once", "approval-once"), ...(r.action === "run" && !r.production ? [btn("", "Allow this server for 1 hour", "hour", "approval-hour")] : []));
    if (r.can_remember) actions.prepend(btn("", "Always for read-only commands on this host", "always_read", "approval-always"));
    const more = this.queue.length > 1 ? el("div", { class: "hint" }, `${this.queue.length - 1} more waiting after this one`) : null;
    const box = el(
      "div",
      { class: `modal approval${r.production ? " prod" : ""}${isSudo ? " sudo" : ""}`, role: "alertdialog", "aria-label": actionTitle(r) },
      el("h2", {}, actionTitle(r)),
      isSudo ? el("div", { class: "sudo-who" }, `${r.label} wants to run this with sudo on this computer`) : null,
      el("div", { class: "where" }, r.host, isSudo ? el("span", { class: "badge-sudo" }, "SUDO PASSWORD") : null, r.production ? el("span", { class: "badge-prod" }, "PRODUCTION") : null),
      cmdPre(r.command),
      el("div", { class: "hint" }, transfer ? "Nothing is copied unless you allow it. The files go from disk to disk: the agent never sees what is in them." : isSudo ? "If you allow it, oso types the sudo password saved in the vault for this computer. The agent never sees it." : "It is run only if you allow it. The agent never sees a password or a key."),
      more,
      actions,
    );
    box.addEventListener("keydown", (e) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        void this.answer(r, "deny");
      }
    });
    root.append(box);
    // the safe answer has the focus: pressing Enter by mistake denies
    queueMicrotask(() => deny.focus());
  }
}

/** The last things agents asked, and what became of them. */
export async function auditDialog(be: Backend) {
  const rows = await be.auditRecent(60).catch(() => [] as AuditEntry[]);
  openModal((close) => {
    const list = el("div", { class: "vault-list audit" });
    if (!rows.length) list.append(el("div", { class: "empty" }, "No AI agent has asked for anything yet."));
    for (const e of [...rows].reverse()) {
      list.append(
        el("div", { class: "vrow arow", "data-decision": e.decision },
          el("div", { class: "txt" }, el("b", {}, auditLine(e)), el("small", {}, `${new Date(e.ts * 1000).toLocaleString()} · ${e.agent || "an agent"} · pane ${e.pane}${e.note ? " · " + e.note : ""}`)),
        ),
      );
    }
    const done = el("button", { class: "btn primary", type: "button" }, "Done");
    done.onclick = close;
    return el("div", { class: "wide" }, el("h2", {}, "What AI agents asked"), el("div", { class: "hint", style: "margin:0 0 10px" }, "Kept in audit.jsonl in oso's folder, only ever added to. It holds the commands, never a password or a key."), list, el("div", { class: "actions" }, done));
  });
}
