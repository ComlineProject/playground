/// The full-width simulate view: a palette of protocol × role, a canvas of node
/// boxes (each hosting one or more instances), the connections between
/// instances, an inspector, and the merged frame list. The inspector — a
/// left-edge grip resizes it — follows the canvas selection: a box (its name,
/// instances, add / remove), an instance (tabs: Instance facts · Connections ·
/// Behaviours for a server · Call for a connected client), or a connection
/// (envelope, faults). Click a box's header to select the box, a chip to select
/// the instance.
///
/// The engine is `comline-simulator` (Rust → WASM) now. This module holds a
/// `Sim`, mirrors its `session_json()` for rendering, and drives it — a call is
/// `sim.call()` + advancing the clock + polling `sim.result()`; the frame log
/// polls `sim.frames()`.

import { findProtocol, type FnShape, type ProjectShape, type ThrowShape } from "../shape.ts";
import { Sim } from "comline-simulator";
import { argsForm } from "./argsform.ts";
import { frameLog, type ClockBar, type Frame, type FrameSource, type LogSource } from "./framelog.ts";

const SVGNS = "http://www.w3.org/2000/svg";

/** Mirrors `comline-simulator`'s `DEFAULT_SCRIPT` — a fresh `script` behaviour
 *  starts as an echo, with the scope contract spelled out in a comment. */
const DEFAULT_SCRIPT = `// \`params\` is the decoded request. \`state\` is a map that persists between
// calls. The last expression is the reply; \`throw\` raises an error.
params`;

type Role = "server" | "client";

interface Faults {
  dropProb: number;
  delayMin: number;
  delayMax: number;
  reorderWindow: number;
  corruptProb: number;
  partition: boolean;
  applyTo: "requests" | "responses" | "both";
}

interface ModelNode {
  id: string;
  label: string;
  x: number;
  y: number;
  instanceIds: string[];
}
interface ModelInstance {
  id: string;
  name: string;
  role: Role;
  schemaNs: string;
  protocol: string;
  behaviors: Record<string, { kind: string; config: unknown }>;
  irHash: string;
  nodeId: string;
}
interface ModelConn {
  id: string;
  clientId: string;
  serverId: string;
  faults: Faults;
  envelope: "auto" | "comline.call@1" | "comline.call@2" | "comline.call@3" | "jsonrpc@1";
  wireFormat: "packed" | "json" | "msgpack";
}
interface Model {
  nodes: ModelNode[];
  instances: ModelInstance[];
  connections: ModelConn[];
  latencyMs: number;
  callTimeoutMs: number;
  seed: number;
  clockMode: "real" | "stepped";
}

/** A settled call's outcome, as `Sim.result()` / `Sim.compare()` report it. */
interface CallOutcome {
  status: string;
  value?: unknown;
  ordinal?: number;
  body?: unknown;
  message?: string;
}
/** One `Sim.compare()` entry — the frames an envelope/codec combo produced, and
 *  the decoded outcome. */
interface CompareEntry {
  frames: Frame[];
  result: CallOutcome;
}

/** A `Sim.record_stop()` payload. */
export interface Recording {
  v: number;
  session: string;
  events: unknown[];
}

export interface SimView {
  el: HTMLElement;
  /** Point at a freshly compiled shape (schemas were edited). Pass a `#s=`
   *  fragment payload to restore a shared session against that shape. */
  setShape(shape: ProjectShape, serialized?: string | null): void;
  /** The current session as a URL-fragment payload. */
  serialize(): string;
  /** Start / stop capturing inputs; `stop` returns the recording. */
  record(on: boolean): Recording | null;
  /** Re-run a recording, into this view. */
  replay(rec: Recording): Promise<void>;
  destroy(): void;
}

function faultsActive(f: Faults): boolean {
  return (
    f.partition ||
    f.dropProb > 0 ||
    f.corruptProb > 0 ||
    f.reorderWindow > 0 ||
    f.delayMax > 0
  );
}

export interface SimOpts {
  /** Loads the Rhai-scripted engine: `loadScripted` from
   *  `comline-web-kit/sim/scripted`, or a test's own. Without it, the
   *  `script` behaviour isn't offered. */
  loadScripted?: () => Promise<{ Sim: typeof Sim }>;
  /** `"sandbox"` (the default) is the playground's: a palette, a free canvas
   *  and every control. `"lesson"` is a fixed scene for a guided page, given
   *  by the session link passed to `setShape`. It has no palette, nothing on
   *  the canvas can be added, moved, connected, renamed or removed, the
   *  inspector shows only a server's behaviours and a client's calls, and the
   *  canvas, inspector and frames stack in one column. */
  layout?: "sandbox" | "lesson";
  /** The behaviour kinds a server offers, out of the engine's catalog. The
   *  one already set is always offered. Default: all of them. */
  behaviours?: string[];
  /** The clock bar above the frames (clock mode, seed, link, record and
   *  replay). Default: shown in a sandbox, hidden in a lesson. */
  clock?: boolean;
  /** The instance to select once `setShape` loads a session, by id or name. */
  select?: string;
}

export function createSim(opts: SimOpts = {}): SimView {
  let sim: Sim | null = null;
  let shape: ProjectShape | null = null;
  let shapeJson = "";
  let model: Model | null = null;
  let clockMode: "real" | "stepped" = "real";
  let selectedId: string | null = null;
  let selectedConnId: string | null = null;
  let selectedNodeId: string | null = null;
  /** Which tab the instance inspector shows — kept across re-renders. */
  let inspectorTab = "instance";
  let lastRecording: Recording | null = null;
  let playHandle: ReturnType<typeof setInterval> | null = null;
  let speed = 1;
  const pendingCalls = new Map<number, { out: HTMLElement; throws: ThrowShape[] }>();

  // Scripting (the Rhai `script` behaviour) rides a ~4× heavier wasm, so it is
  // loaded only once a `script` behaviour is actually picked. `SimClass` starts
  // lean; `ensureScripted` swaps in the scripted class and re-seats the live
  // session on it (via the `#s=` link), after which every rebuild uses it too.
  // Without `opts.loadScripted`, the page has no scripted engine to load.
  let SimClass: typeof Sim = Sim;
  let scripted = false;
  const loadScripted = opts.loadScripted ?? null;
  async function ensureScripted(): Promise<boolean> {
    if (scripted) return true;
    if (!loadScripted) {
      flashInspectorError("scripting isn't available on this page");
      return false;
    }
    try {
      SimClass = (await loadScripted()).Sim;
      if (sim) {
        const link = sim.link();
        const next = new SimClass(shapeJson, link);
        sim.free();
        sim = next;
      }
      scripted = true;
      return true;
    } catch (err) {
      flashInspectorError(`scripting unavailable · ${String((err as Error).message ?? err)}`);
      return false;
    }
  }
  const sessionHasScript = () =>
    !!model?.instances.some((i) => Object.values(i.behaviors).some((b) => b.kind === "script"));

  // A lesson is a fixed scene: everything that edits the topology is left out,
  // and the parts stack instead of sitting in the sandbox's grid.
  const lesson = opts.layout === "lesson";
  const showClock = opts.clock ?? !lesson;
  const offered = opts.behaviours ? new Set(opts.behaviours) : null;

  const el = div(lesson ? "cl-sim sim lesson" : "cl-sim sim");
  const paletteEl = div("sim-col sim-palette");
  const canvasEl = div("sim-col sim-canvas");
  const inspectorEl = div("sim-col sim-inspector");
  // the inspector rides in a wrapper so a drag-grip can sit on its left edge
  const inspectorWrap = div("sim-inspector-wrap");
  const inspectorGrip = div("sim-inspector-grip");
  inspectorGrip.title = "drag to resize";
  inspectorWrap.append(...(lesson ? [] : [inspectorGrip]), inspectorEl);
  const wireSvg = document.createElementNS(SVGNS, "svg");
  wireSvg.setAttribute("class", "sim-wire");
  canvasEl.append(wireSvg);
  const flog = frameLog({ resizable: !lesson });
  /** The clock bar, unless this view hides it. */
  const paintClock = () => {
    if (showClock) flog.setClockBar(clockBar());
  };

  el.append(
    ...(lesson ? [] : [labelled("palette", paletteEl)]),
    labelled("canvas", canvasEl),
    inspectorWrap,
    flog.el,
  );

  // a lesson re-fits its scene to the new width; a sandbox only redraws wires
  const onResize = () => (lesson ? renderCanvas() : drawWires());
  window.addEventListener("resize", onResize);

  // ── inspector resize grip ────────────────────────────────────────────
  // drags the `.sim` grid's last column; the canvas (1fr) takes the rest.
  const INSP_WIDTH_KEY = "sim.inspector.width";
  const storedInspectorWidth = (): number | null => {
    try {
      const n = Number(localStorage.getItem(INSP_WIDTH_KEY));
      return Number.isFinite(n) && n > 0 ? n : null;
    } catch {
      return null;
    }
  };
  const applyInspectorWidth = (w: number) => {
    const room = el.clientWidth;
    const max = room > 0 ? Math.max(280, room - 420) : Infinity;
    const clamped = Math.round(Math.min(max, Math.max(240, w)));
    el.style.gridTemplateColumns = `190px 1fr ${clamped}px`;
    try {
      localStorage.setItem(INSP_WIDTH_KEY, String(clamped));
    } catch {
      /* private mode — just don't persist */
    }
    drawWires();
  };
  const savedInspectorWidth = lesson ? null : storedInspectorWidth();
  if (savedInspectorWidth !== null) applyInspectorWidth(savedInspectorWidth);
  inspectorGrip.addEventListener("pointerdown", (e) => {
    e.preventDefault();
    inspectorGrip.setPointerCapture?.(e.pointerId);
    const startX = e.clientX;
    const startW = inspectorWrap.getBoundingClientRect().width;
    const move = (ev: PointerEvent) => applyInspectorWidth(startW + (startX - ev.clientX));
    const up = () => {
      inspectorGrip.removeEventListener("pointermove", move);
      inspectorGrip.removeEventListener("pointerup", up);
    };
    inspectorGrip.addEventListener("pointermove", move);
    inspectorGrip.addEventListener("pointerup", up);
  });

  const frameApi: FrameSource = {
    frames: (connId) => (sim ? (JSON.parse(sim.frames(connId)) as Frame[]) : []),
    detail: (connId, seq) => {
      const d = sim?.describe_frame(connId, seq);
      return d ? JSON.parse(d) : null;
    },
  };

  // ── model mirror ─────────────────────────────────────────────────────
  function refresh() {
    model = sim ? (JSON.parse(sim.session_json()) as Model) : null;
    if (model) clockMode = model.clockMode;
  }
  const inst = (id: string) => model?.instances.find((i) => i.id === id) ?? null;
  const node = (id: string) => model?.nodes.find((n) => n.id === id) ?? null;
  const connsFor = (id: string) =>
    model?.connections.filter((c) => c.clientId === id || c.serverId === id) ?? [];
  const live = (connId: string) =>
    sim ? !sim.connection_error(connId) && !sim.connection_dead(connId) : false;

  // ── palette ──────────────────────────────────────────────────────────
  function renderPalette() {
    paletteEl.replaceChildren();
    if (!shape || lesson) return;
    for (const schema of shape.schemas) {
      for (const protocol of schema.protocols) {
        const group = div("palette-group");
        const title = document.createElement("div");
        title.className = "palette-proto";
        title.textContent = protocol.name;
        group.append(title);
        for (const role of ["server", "client"] as Role[]) {
          const chip = document.createElement("div");
          chip.className = `palette-chip role-${role}`;
          chip.textContent = role;
          chip.draggable = true;
          chip.addEventListener("dragstart", (e) => {
            e.dataTransfer?.setData(
              "application/json",
              JSON.stringify({ schemaNs: schema.namespace, protocol: protocol.name, role }),
            );
          });
          group.append(chip);
        }
        paletteEl.append(group);
      }
    }
    const hint = document.createElement("p");
    hint.className = "muted pad";
    hint.textContent = "drag onto the canvas — or onto an existing box to group them (a gateway)";
    paletteEl.append(hint);
  }

  // ── canvas ───────────────────────────────────────────────────────────
  let hoverId: string | null = null;

  const dropHint = document.createElement("p");
  dropHint.className = "muted pad canvas-hint";
  dropHint.textContent =
    "drag roles here — drop onto a box to add to it (a gateway), then drag between ports";
  canvasEl.append(dropHint);

  function canvasPoint(e: { clientX?: number; clientY?: number }): { x: number; y: number } | null {
    if (typeof e.clientX !== "number" || typeof e.clientY !== "number") return null;
    const r = canvasEl.getBoundingClientRect();
    return { x: e.clientX - r.left + canvasEl.scrollLeft, y: e.clientY - r.top + canvasEl.scrollTop };
  }

  const clearDropTarget = () => {
    for (const g of canvasEl.querySelectorAll(".sim-node-group.drop-target")) {
      g.classList.remove("drop-target");
    }
  };
  canvasEl.addEventListener("dragover", (e) => {
    e.preventDefault();
    const g = (e.target as HTMLElement | null)?.closest<HTMLElement>(".sim-node-group");
    if (g?.classList.contains("drop-target")) return;
    clearDropTarget();
    g?.classList.add("drop-target");
  });
  canvasEl.addEventListener("dragleave", (e) => {
    if (e.target === canvasEl) clearDropTarget();
  });
  canvasEl.addEventListener("drop", (e) => {
    e.preventDefault();
    clearDropTarget();
    const raw = e.dataTransfer?.getData("application/json");
    if (!raw || !sim || !model || lesson) return;
    const spec = JSON.parse(raw) as { schemaNs: string; protocol: string; role: Role };
    const ontoNode = (e.target as HTMLElement | null)?.closest<HTMLElement>(".sim-node-group");
    const p = canvasPoint(e);
    const n = model.nodes.length;
    const place = ontoNode?.dataset.nodeId
      ? { ...spec, nodeId: ontoNode.dataset.nodeId }
      : {
          ...spec,
          x: Math.max(8, (p?.x ?? 48 + n * 34) - 75),
          y: Math.max(8, (p?.y ?? 48 + n * 30) - 26),
        };
    const id = sim.add_instance(JSON.stringify(place));
    selectedId = id;
    selectedConnId = null;
    selectedNodeId = null;
    redraw();
  });

  function nodeEl(instanceId: string): HTMLElement | null {
    return canvasEl.querySelector<HTMLElement>(`.sim-node[data-id="${instanceId}"]`);
  }
  const connected = (id: string) => connsFor(id).length > 0;

  function select(id: string) {
    selectedId = id;
    selectedConnId = null;
    selectedNodeId = null;
    repaintSelection();
    renderInspector();
  }
  function selectConn(connId: string) {
    selectedConnId = connId;
    selectedId = null;
    selectedNodeId = null;
    repaintSelection();
    renderInspector();
  }
  /** Select the box itself (its header / chrome), not an instance inside it. */
  function selectNode(nodeId: string) {
    selectedNodeId = nodeId;
    selectedId = null;
    selectedConnId = null;
    repaintSelection();
    renderInspector();
  }
  /** Selection is just additive classes on the canvas — toggle them in place
   *  rather than rebuilding every box (which would drop a mid-gesture element,
   *  e.g. the header between the two clicks of a rename double-click). */
  function repaintSelection() {
    for (const n of canvasEl.querySelectorAll<HTMLElement>(".sim-node")) {
      n.classList.toggle("selected", n.dataset.id === selectedId);
    }
    for (const g of canvasEl.querySelectorAll<HTMLElement>(".sim-node-group")) {
      g.classList.toggle("selected", g.dataset.nodeId === selectedNodeId);
    }
    drawWires();
  }

  function renderCanvas() {
    for (const g of [...canvasEl.querySelectorAll(".sim-node-group")]) g.remove();
    if (!model) return;
    lessonFit = lesson ? fitScene(model.nodes) : null;
    // not laid out yet (the page hasn't attached the view): fit once it is
    if (lesson && !lessonFit && model.nodes.length && typeof requestAnimationFrame === "function") {
      requestAnimationFrame(() => {
        if (canvasEl.clientWidth) renderCanvas();
      });
    }
    for (const nd of model.nodes) canvasEl.append(groupCard(nd));
    dropHint.hidden = lesson || model.nodes.length > 0;
    // A lesson's canvas isn't a grid cell that fills the view, so it grows to
    // hold the scene's boxes (placed absolutely).
    if (lesson) {
      const bottom = Math.max(0, ...model.nodes.map((n) => at(n).y + 64 * n.instanceIds.length));
      canvasEl.style.minHeight = `${bottom + 24}px`;
    }
    drawWires();
  }

  // A lesson's scene comes from a session link, placed for some other width.
  // `fitScene` maps it onto this canvas: the boxes keep their order and rows,
  // horizontal gaps shrink when the scene is wider than the canvas, and the
  // whole is centred. Without a laid-out canvas (width 0), positions stay.
  const BOX_W = 156;
  const FIT_MARGIN = 16;
  let lessonFit: ((nd: ModelNode) => { x: number; y: number }) | null = null;
  const at = (nd: ModelNode) => (lessonFit ? lessonFit(nd) : { x: nd.x, y: nd.y });
  function fitScene(nodes: ModelNode[]): ((nd: ModelNode) => { x: number; y: number }) | null {
    const width = canvasEl.clientWidth;
    if (!width || nodes.length === 0) return null;
    const minX = Math.min(...nodes.map((n) => n.x));
    const minY = Math.min(...nodes.map((n) => n.y));
    const span = Math.max(...nodes.map((n) => n.x)) - minX;
    const room = Math.max(0, width - 2 * FIT_MARGIN - BOX_W);
    const scale = span > room ? room / span : 1;
    const left = Math.max(FIT_MARGIN, (width - (span * scale + BOX_W)) / 2);
    return (nd) => ({
      x: Math.round(left + (nd.x - minX) * scale),
      y: Math.round(FIT_MARGIN + nd.y - minY),
    });
  }

  function groupCard(nd: ModelNode): HTMLElement {
    const g = div("sim-node-group");
    g.dataset.nodeId = nd.id;
    const pos = at(nd);
    g.style.left = `${pos.x}px`;
    g.style.top = `${pos.y}px`;
    if (nd.id === selectedNodeId) g.classList.add("selected");

    const cap = div("group-cap mono");
    const count = nd.instanceIds.length > 1 ? ` · ${nd.instanceIds.length}` : "";
    cap.textContent = nd.label + count;
    g.append(cap);
    for (const id of nd.instanceIds) {
      const i = inst(id);
      if (i) g.append(instRow(i));
    }
    // In a lesson the box is a fixed label: only its instances are clickable.
    if (lesson) return g;

    cap.title = "click to select the box · double-click to rename";
    cap.addEventListener("click", () => selectNode(nd.id));
    cap.addEventListener("dblclick", (e) => {
      e.stopPropagation();
      const input = document.createElement("input");
      input.className = "group-rename mono";
      input.value = nd.label;
      input.addEventListener("pointerdown", (ev) => ev.stopPropagation());
      const commit = (save: boolean) => {
        if (save && sim) sim.rename_node(nd.id, input.value);
        redraw();
      };
      input.addEventListener("keydown", (ev) => {
        if (ev.key === "Enter") commit(true);
        else if (ev.key === "Escape") commit(false);
      });
      input.addEventListener("blur", () => commit(true));
      cap.replaceChildren(input);
      input.focus?.();
      input.select?.();
    });
    g.addEventListener("pointerdown", (e) => startGroupDrag(e, nd, g));
    return g;
  }

  function instRow(i: ModelInstance): HTMLElement {
    const n = div(`sim-node role-${i.role}`);
    n.dataset.id = i.id;
    if (i.id === selectedId) n.classList.add("selected");
    if (connected(i.id)) n.classList.add("wired");

    const name = document.createElement("div");
    name.className = "node-name";
    name.textContent = i.name;
    const sub = document.createElement("div");
    sub.className = "node-sub mono";
    sub.textContent = `${i.protocol} · ${i.role}`;
    n.append(name, sub);
    n.addEventListener("click", () => select(i.id));
    // A lesson's connections are given, so its rows have no port to drag from
    // (a wire then attaches to the row itself, see `portAnchor`).
    if (!lesson) {
      const port = div("node-port");
      port.title = "drag to a partner to connect";
      n.append(port);
      port.addEventListener("pointerdown", (e) => {
        e.stopPropagation();
        startConnectDrag(e, i);
      });
    }
    n.addEventListener("pointerenter", () => (hoverId = i.id));
    n.addEventListener("pointerleave", () => {
      if (hoverId === i.id) hoverId = null;
    });
    return n;
  }

  function startGroupDrag(e: PointerEvent, nd: ModelNode, groupEl: HTMLElement) {
    const target = e.target as HTMLElement | null;
    if (target?.closest(".node-port")) return;
    const rowId = target?.closest<HTMLElement>(".sim-node")?.dataset.id ?? null;
    const start = canvasPoint(e);
    if (!start) return;
    const ox = start.x - nd.x;
    const oy = start.y - nd.y;
    let moved = false;
    let nx = nd.x;
    let ny = nd.y;

    const move = (ev: PointerEvent) => {
      const p = canvasPoint(ev);
      if (!p) return;
      if (!moved && Math.hypot(p.x - start.x, p.y - start.y) < 4) return;
      moved = true;
      nx = Math.max(0, Math.round(p.x - ox));
      ny = Math.max(0, Math.round(p.y - oy));
      groupEl.style.left = `${nx}px`;
      groupEl.style.top = `${ny}px`;
      drawWires();
    };
    const up = () => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
      if (moved && sim) {
        sim.move_node(nd.id, nx, ny);
        refresh();
      }
      // A press that grabbed an instance row selects that instance; grabbing
      // the box chrome (or dragging it) selects the box itself.
      if (rowId) select(rowId);
      else selectNode(nd.id);
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
  }

  function startConnectDrag(e: PointerEvent, from: ModelInstance) {
    hoverId = null;
    const a = portAnchor(from.id);
    const temp = document.createElementNS(SVGNS, "line");
    temp.setAttribute("class", "wire-drag");
    for (const [k, v] of [
      ["x1", a.x],
      ["y1", a.y],
      ["x2", a.x],
      ["y2", a.y],
    ] as const)
      temp.setAttribute(k, String(v));
    wireSvg.append(temp);

    const move = (ev: PointerEvent) => {
      const p = canvasPoint(ev);
      if (!p) return;
      temp.setAttribute("x2", String(p.x));
      temp.setAttribute("y2", String(p.y));
    };
    const up = () => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
      temp.remove();
      const target = hoverId ? inst(hoverId) : null;
      if (target && target.id !== from.id) tryConnect(from, target);
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
  }

  function tryConnect(a: ModelInstance, b: ModelInstance) {
    if (!sim) return;
    if (a.role === b.role || a.protocol !== b.protocol || a.schemaNs !== b.schemaNs) {
      flashInspectorError(`connect: ${a.protocol} needs a client and a server`);
      return;
    }
    const [clientId, serverId] = a.role === "client" ? [a.id, b.id] : [b.id, a.id];
    try {
      sim.add_connection(clientId, serverId);
    } catch (err) {
      flashInspectorError(String((err as Error).message ?? err));
      return;
    }
    selectedId = clientId;
    selectedConnId = null;
    redraw();
  }

  function drawWires() {
    for (const l of [...wireSvg.querySelectorAll("line")]) {
      if (!l.classList.contains("wire-drag")) l.remove();
    }
    if (!model || !sim) return;
    for (const conn of model.connections) {
      if (!nodeEl(conn.clientId) || !nodeEl(conn.serverId)) continue;
      const a = portAnchor(conn.clientId);
      const b = portAnchor(conn.serverId);
      const refused = !!sim.connection_error(conn.id) || sim.connection_dead(conn.id);
      let cls = refused ? "wire-refused" : "wire-live";
      if (!refused && faultsActive(conn.faults)) cls = "wire-faulty";

      const hit = document.createElementNS(SVGNS, "line");
      hit.setAttribute("class", "wire-hit");
      const vis = document.createElementNS(SVGNS, "line");
      vis.setAttribute("class", cls + (conn.id === selectedConnId ? " wire-selected" : ""));
      for (const ln of [hit, vis]) {
        ln.setAttribute("x1", String(a.x));
        ln.setAttribute("y1", String(a.y));
        ln.setAttribute("x2", String(b.x));
        ln.setAttribute("y2", String(b.y));
        if (!lesson) ln.addEventListener("click", () => selectConn(conn.id));
      }
      wireSvg.append(hit, vis);
    }
  }

  /** Where a wire attaches for an instance: the centre of its `.node-port` dot
   *  (or the row itself in the embed view, which has no port), in the same
   *  canvas coordinate space `canvasPoint` produces. */
  function portAnchor(instanceId: string): { x: number; y: number } {
    const row = nodeEl(instanceId);
    const el = row?.querySelector<HTMLElement>(".node-port") ?? row;
    if (!el) return { x: 0, y: 0 };
    const r = el.getBoundingClientRect();
    const cr = canvasEl.getBoundingClientRect();
    return {
      x: r.left + r.width / 2 - cr.left + canvasEl.scrollLeft,
      y: r.top + r.height / 2 - cr.top + canvasEl.scrollTop,
    };
  }

  // ── frame-log sources ────────────────────────────────────────────────
  function logSources(): LogSource[] {
    if (!model || !sim) return [];
    return model.connections.map((conn) => ({
      connId: conn.id,
      label: `${inst(conn.clientId)?.name ?? conn.clientId}→${inst(conn.serverId)?.name ?? conn.serverId}`,
      error: sim!.connection_error(conn.id) ?? null,
    }));
  }

  // ── clock bar ────────────────────────────────────────────────────────
  function clockBar(): ClockBar {
    return {
      mode: model?.clockMode ?? "real",
      seed: model?.seed ?? 1,
      stepped: (model?.clockMode ?? "real") === "stepped",
      now: sim?.now() ?? 0,
      pending: sim?.pending() ?? 0,
      playing: playHandle !== null,
      recording: sim?.recording() ?? false,
      hasRecording: lastRecording !== null,
      onMode: (mode) => {
        if (!sim) return;
        pause();
        sim.set_clock_mode(mode);
        redraw();
      },
      onSeed: (seed) => {
        sim?.set_seed(seed);
        redraw();
      },
      onShare: () => {
        if (!sim) return "";
        const frag = `#s=${sim.link()}`;
        try {
          const url = location.origin + location.pathname + location.search + frag;
          location.hash = frag;
          void navigator.clipboard?.writeText(url);
          return url;
        } catch {
          return frag;
        }
      },
      onRecord: (on) => {
        if (!sim) return;
        if (on) sim.record_start();
        else lastRecording = JSON.parse(sim.record_stop()) as Recording;
        paintClock();
      },
      onReplay: () => {
        if (lastRecording) void replayInView(lastRecording);
      },
      onExport: () => {
        if (!lastRecording) return;
        try {
          const blob = new Blob([JSON.stringify(lastRecording, null, 2)], {
            type: "application/json",
          });
          const a = document.createElement("a");
          a.href = URL.createObjectURL(blob);
          a.download = `sim-recording-${Date.now()}.json`;
          a.click();
          setTimeout(() => URL.revokeObjectURL(a.href), 1000);
        } catch {
          /* no blob URL (tests) */
        }
      },
      onImport: (json) => {
        try {
          const rec = JSON.parse(json) as Recording;
          if (rec && rec.v === 1 && Array.isArray(rec.events)) {
            lastRecording = rec;
            void replayInView(rec);
          }
        } catch {
          flashInspectorError("import: not a recording");
        }
      },
      onStep: () => {
        if (!sim) return;
        sim.step();
        afterAdvance();
      },
      onPlay: () => play(),
      onPause: () => pause(),
      onSpeed: (x) => (speed = x),
    };
  }

  function play() {
    if (playHandle !== null || !sim) return;
    playHandle = setInterval(() => {
      if (!sim) return pause();
      sim.advance(32 * speed);
      afterAdvance();
      if (sim.pending() === 0) pause();
    }, 32);
    paintClock();
  }
  function pause() {
    if (playHandle !== null) {
      clearInterval(playHandle);
      playHandle = null;
    }
    paintClock();
  }

  /** Poll for settled calls + new frames after the clock moved. */
  function afterAdvance() {
    settlePending();
    flog.poll();
    paintClock();
  }

  function errorName(throws: ThrowShape[], ordinal: number): string | undefined {
    return throws.find((t) => t.ordinal === ordinal)?.name;
  }

  function settlePending() {
    let wireChanged = false;
    for (const [id, p] of [...pendingCalls]) {
      const raw = sim?.result(id);
      if (!raw) continue;
      pendingCalls.delete(id);
      const r = JSON.parse(raw) as {
        status: string;
        value?: unknown;
        ordinal?: number;
        body?: unknown;
        message?: string;
      };
      p.out.className = "call-out mono";
      if (r.status === "ok") {
        p.out.textContent =
          r.value === null || r.value === undefined ? "(no reply)" : JSON.stringify(r.value, null, 2);
        p.out.classList.add("ok");
      } else if (r.status === "err") {
        const name = errorName(p.throws, r.ordinal ?? 0);
        p.out.textContent = `${name ?? "error " + r.ordinal} ${JSON.stringify(r.body)}`;
        p.out.classList.add("err");
      } else if (r.status === "timeout") {
        p.out.textContent = "timeout";
        p.out.classList.add("err");
        wireChanged = true;
      } else if (r.status === "fault") {
        // All the caller learns: the provider failed, and no declared error
        // covers it. Why is on the reply frame, not the wire.
        p.out.textContent = "provider fault";
        p.out.title = "the provider failed with no declared error — expand the reply frame for why";
        p.out.classList.add("err");
      } else {
        p.out.textContent = r.message ?? "undecodable";
        p.out.classList.add("err");
      }
    }
    if (wireChanged) drawWires();
  }

  async function replayInView(rec: Recording) {
    if (!sim) return;
    pause();
    sim.load_replay(JSON.stringify(rec), shapeJson);
    selectedId = null;
    selectedConnId = null;
    selectedNodeId = null;
    refresh();
    renderPalette();
    flog.setSources(logSources(), frameApi);
    paintClock();
    renderCanvas();
    renderInspector();
  }

  function disconnect(connId: string) {
    if (!sim) return;
    sim.remove_connection(connId);
    if (selectedConnId === connId) selectedConnId = null;
    redraw();
  }

  function openPartnersFor(i: ModelInstance): ModelInstance[] {
    if (!model) return [];
    const want: Role = i.role === "client" ? "server" : "client";
    const already = new Set(
      connsFor(i.id).map((c) => (c.clientId === i.id ? c.serverId : c.clientId)),
    );
    return model.instances.filter(
      (x) =>
        x.role === want &&
        x.protocol === i.protocol &&
        x.schemaNs === i.schemaNs &&
        !already.has(x.id),
    );
  }

  // ── inspector ────────────────────────────────────────────────────────
  function renderInspector() {
    inspectorEl.replaceChildren();
    if (!model || !sim || !shape) return;

    if (selectedConnId) {
      renderConnInspector(selectedConnId);
      return;
    }
    if (selectedNodeId) {
      renderNodeInspector(selectedNodeId);
      return;
    }

    const sel = selectedId ? inst(selectedId) : null;
    if (!sel) {
      inspectorEl.append(muted("select a box, an instance, or a connection"));
      return;
    }
    const found = findProtocol(shape, sel.schemaNs, sel.protocol);
    if (!found) {
      inspectorEl.append(muted(`${sel.protocol} is no longer compiled`));
      return;
    }

    const box = node(sel.nodeId);
    if (box && !lesson) {
      const crumb = document.createElement("button");
      crumb.className = "insp-crumb";
      crumb.textContent = `▸ in box ${box.label}`;
      crumb.title = "select the box";
      crumb.addEventListener("click", () => selectNode(box.id));
      inspectorEl.append(crumb);
    }

    const mkPanel = (name: string) => {
      const p = div("insp-tabpanel");
      p.dataset.tab = name;
      return p;
    };

    // ── instance ──
    const instPanel = mkPanel("instance");
    instPanel.append(
      facts([
        ["name", sel.name],
        ["protocol", sel.protocol],
        ["role", sel.role],
        ["envelope", found.protocol.envelope],
        ...(shape?.connection ? [["handshake", handshakeLabel(shape.connection)] as [string, string]] : []),
      ]),
    );
    const hash = document.createElement("button");
    hash.className = "hash-copy mono";
    hash.textContent = sel.irHash;
    hash.title = "copy ir_hash";
    hash.addEventListener("click", () => void navigator.clipboard?.writeText(sel.irHash));
    instPanel.append(row("ir_hash", hash));
    if (sel.irHash !== found.schema.ir_hash) {
      instPanel.append(
        button("resync — schema changed", "danger", () => {
          sim!.resync_instance(sel.id);
          redraw();
        }),
      );
    }
    instPanel.append(
      button("remove instance", "danger", () => {
        sim!.remove_instance(sel.id);
        if (selectedId === sel.id) selectedId = null;
        redraw();
      }),
    );

    // ── connections ──
    const connPanel = mkPanel("connections");
    const conns = connsFor(sel.id);
    if (conns.length === 0) connPanel.append(muted("none"));
    for (const conn of conns) {
      const otherId = conn.clientId === sel.id ? conn.serverId : conn.clientId;
      const other = inst(otherId);
      const err = sim.connection_error(conn.id);
      const dead = sim.connection_dead(conn.id);
      const r = div("conn-row");
      const bad = !!err || dead;
      const dot = document.createElement("span");
      dot.className = `conn-dot ${bad ? "err" : "ok"}`;
      dot.textContent = "●";
      const name = document.createElement("button");
      name.className = "conn-name";
      name.textContent = `${conn.clientId === sel.id ? "→" : "←"} ${other?.name ?? otherId}`;
      name.title = err
        ? `refused · ${err}`
        : dead
          ? "timed out"
          : faultsActive(conn.faults)
            ? "faults active"
            : "inspect connection";
      name.addEventListener("click", () => selectConn(conn.id));
      const x = document.createElement("button");
      x.className = "conn-x";
      x.textContent = "✕";
      x.title = "disconnect";
      x.addEventListener("click", () => disconnect(conn.id));
      r.append(dot, name, x);
      connPanel.append(r);
      if (err) connPanel.append(muted(`connection refused · ${err}`, "err"));
    }
    const open = openPartnersFor(sel);
    if (open.length) {
      const addSel = document.createElement("select");
      addSel.className = "connect-sel";
      addSel.append(opt("", "+ connect to…", true));
      for (const p of open) addSel.append(opt(p.id, p.name));
      addSel.addEventListener("change", () => {
        const otherId = selValue(addSel);
        const other = otherId ? inst(otherId) : null;
        if (other) tryConnect(sel, other);
      });
      connPanel.append(row("add", addSel));
    }

    const latency = document.createElement("input");
    latency.type = "number";
    latency.min = "0";
    latency.step = "10";
    latency.value = String(model.latencyMs);
    latency.title = "applies to every connection";
    latency.addEventListener("change", () => {
      sim!.set_latency(Math.max(0, Number(latency.value) || 0));
      redraw();
    });
    connPanel.append(row("latency ms", latency));

    const timeout = document.createElement("input");
    timeout.type = "number";
    timeout.min = "0";
    timeout.step = "100";
    timeout.value = String(model.callTimeoutMs);
    timeout.title = "how long a client waits before a timeout; 0 = forever";
    timeout.addEventListener("change", () => {
      sim!.set_call_timeout(Math.max(0, Number(timeout.value) || 0));
      redraw();
    });
    connPanel.append(row("call timeout ms", timeout));

    // ── behaviours (server) ──
    const behPanel = sel.role === "server" ? mkPanel("behaviours") : null;
    if (behPanel) {
      found.protocol.functions.forEach((fn, idx) => {
        if (idx > 0) behPanel.append(sep());
        behPanel.append(behaviorRow(sel, fn.name));
      });
    }

    // ── call (connected client) ──
    const callPanel =
      sel.role === "client" && connsFor(sel.id).some((c) => live(c.id)) ? mkPanel("call") : null;
    if (callPanel) callPanel.append(renderCallForm(sel));

    // A lesson keeps what its reader acts on: a server's behaviours and a
    // client's calls.
    const panels: HTMLElement[] = (
      lesson ? [behPanel, callPanel] : [instPanel, connPanel, behPanel, callPanel]
    ).filter((p): p is HTMLDivElement => p !== null);
    if (panels.length === 0) {
      inspectorEl.append(muted(`${sel.name} has nothing to do here yet`));
      return;
    }
    if (!panels.some((p) => p.dataset.tab === inspectorTab)) inspectorTab = panels[0].dataset.tab!;

    const tabs = div("insp-tabs");
    for (const p of panels) {
      const name = p.dataset.tab!;
      const b = document.createElement("button");
      b.className = "insp-tab";
      b.dataset.tab = name;
      b.textContent = name;
      b.classList.toggle("active", name === inspectorTab);
      b.addEventListener("click", () => {
        inspectorTab = name;
        for (const t of tabs.children) {
          t.classList.toggle("active", (t as HTMLElement).dataset.tab === name);
        }
        for (const pp of panels) pp.hidden = pp.dataset.tab !== name;
      });
      tabs.append(b);
    }
    for (const p of panels) p.hidden = p.dataset.tab !== inspectorTab;
    inspectorEl.append(tabs, ...panels);
  }

  /** The box itself: its name, the instances it hosts (each selectable), a way
   *  to add another (→ a gateway), and a cascading delete. */
  function renderNodeInspector(nodeId: string) {
    const nd = node(nodeId);
    if (!nd || !shape) {
      selectedNodeId = null;
      inspectorEl.append(muted("box is gone"));
      return;
    }

    inspectorEl.append(section("box"));
    const name = document.createElement("input");
    name.className = "box-name mono";
    name.value = nd.label;
    name.spellcheck = false;
    name.title = "the box's name on the canvas";
    const commitName = () => {
      const v = name.value.trim();
      if (v && v !== nd.label && sim) {
        sim.rename_node(nd.id, v);
        redrawSoft();
      }
    };
    name.addEventListener("change", commitName);
    name.addEventListener("keydown", (e) => {
      if ((e as KeyboardEvent).key === "Enter") name.blur();
    });
    inspectorEl.append(row("name", name));

    inspectorEl.append(section("instances"));
    if (nd.instanceIds.length === 0) inspectorEl.append(muted("empty — add one below"));
    for (const id of nd.instanceIds) {
      const i = inst(id);
      if (!i) continue;
      const r = div("conn-row");
      const pick = document.createElement("button");
      pick.className = `conn-name box-inst role-${i.role}`;
      pick.textContent = `${i.name} · ${i.protocol} ${i.role}`;
      pick.title = "select this instance";
      pick.addEventListener("click", () => select(i.id));
      r.append(pick);
      inspectorEl.append(r);
    }

    const addSel = document.createElement("select");
    addSel.className = "add-inst-sel";
    addSel.append(opt("", "+ add instance to this box…", true));
    for (const schema of shape.schemas) {
      for (const p of schema.protocols) {
        for (const role of ["server", "client"] as Role[]) {
          addSel.append(opt(`${schema.namespace}|${p.name}|${role}`, `${p.name} · ${role}`));
        }
      }
    }
    addSel.addEventListener("change", () => {
      const v = selValue(addSel);
      if (!v) return;
      const [schemaNs, protocol, role] = v.split("|");
      sim!.add_instance(JSON.stringify({ schemaNs, protocol, role, nodeId: nd.id }));
      redraw(); // stay on the box — you're building it up
    });
    inspectorEl.append(row("add", addSel));

    inspectorEl.append(
      button("remove box", "danger", () => {
        const n = nd.instanceIds.length;
        const msg =
          n > 0
            ? `Remove "${nd.label}" and its ${n} instance${n > 1 ? "s" : ""}?`
            : `Remove "${nd.label}"?`;
        if (typeof window.confirm === "function" && !window.confirm(msg)) return;
        for (const id of [...nd.instanceIds]) sim!.remove_instance(id);
        selectedNodeId = null;
        redraw();
      }),
    );
  }

  function renderConnInspector(connId: string) {
    const conn = model!.connections.find((c) => c.id === connId);
    if (!conn || !sim) {
      selectedConnId = null;
      inspectorEl.append(muted("connection is gone"));
      return;
    }
    const client = inst(conn.clientId);
    const server = inst(conn.serverId);
    const err = sim.connection_error(conn.id);
    const dead = sim.connection_dead(conn.id);
    const resolvedEnvelope =
      conn.envelope === "auto"
        ? (findProtocol(shape!, server?.schemaNs ?? "", server?.protocol ?? "")?.protocol.envelope ?? "?")
        : conn.envelope;
    const status = document.createElement("span");
    const dot = document.createElement("span");
    dot.className = `conn-dot ${err || dead ? "err" : "ok"}`;
    dot.textContent = "●";
    status.append(dot, ` ${err ? `refused · ${err}` : dead ? "timed out" : "live"}`);
    inspectorEl.append(
      section("connection"),
      facts([
        ["client", client?.name ?? conn.clientId],
        ["server", server?.name ?? conn.serverId],
        ["status", status],
      ]),
    );
    if (err) inspectorEl.append(muted(`connection refused · ${err}`, "err"));
    else if (dead) {
      inspectorEl.append(muted("timed out — the client is desynced", "err"));
      inspectorEl.append(
        button("reconnect", "primary", () => {
          sim!.set_seed(model!.seed); // no-op knob that forces an engine rebuild
          redraw();
        }),
      );
    }

    // ── transport (2g) ── envelope / wire format; `compare` on the CALL tab
    // runs the same call over every combo these two produce.
    inspectorEl.append(section("transport"));
    const envelopeSel = document.createElement("select");
    envelopeSel.title = "auto follows the protocol's declared envelope";
    for (const v of ["auto", "comline.call@3", "comline.call@2", "comline.call@1", "jsonrpc@1"] as const) {
      envelopeSel.append(opt(v, v, v === conn.envelope));
    }
    const wireSel = document.createElement("select");
    wireSel.title = "the jsonrpc@1 envelope is JSON-only; packed is the default";
    for (const v of ["packed", "json", "msgpack"] as const) wireSel.append(opt(v, v, v === conn.wireFormat));
    const syncWireFormat = () => {
      wireSel.disabled = selValue(envelopeSel) === "jsonrpc@1";
      if (wireSel.disabled) {
        // clear every option first, then select exactly one — some DOM
        // implementations mis-track the selection if true/false interleave
        for (const o of wireSel.options) o.selected = false;
        const json = [...wireSel.options].find((o) => o.value === "json");
        if (json) json.selected = true;
      }
    };
    syncWireFormat();
    const pushTransport = () => {
      syncWireFormat();
      sim!.set_transport(conn.id, selValue(envelopeSel), selValue(wireSel));
      redraw();
    };
    envelopeSel.addEventListener("change", pushTransport);
    wireSel.addEventListener("change", pushTransport);
    inspectorEl.append(row("envelope", envelopeSel), row("wire format", wireSel));
    if (conn.envelope === "auto") {
      inspectorEl.append(muted(`auto → ${resolvedEnvelope} for this protocol`));
    }
    const handshake = shape?.connection;
    if (handshake) {
      inspectorEl.append(facts([["handshake", handshakeLabel(handshake)]]));
      if (handshake.hello) inspectorEl.append(muted(PROVISIONAL));
    }

    inspectorEl.append(section("faults"));
    inspectorEl.append(faultControls(conn));

    inspectorEl.append(
      button("disconnect", "danger", () => disconnect(conn.id)),
      button("select client", "", () => select(conn.clientId)),
    );
  }

  /** Live sliders / toggles for one connection's faults. Each edit pushes the
   *  whole spec to `sim.set_faults`; it takes effect on the next frame. */
  function faultControls(conn: ModelConn): HTMLElement {
    const wrap = div("fault-ctls");
    const f = { ...conn.faults };
    const touched = () => {
      sim?.set_faults(conn.id, JSON.stringify(f));
      refresh();
      drawWires();
    };

    const pct = (label: string, get: () => number, set: (v: number) => void) => {
      const inp = document.createElement("input");
      inp.type = "range";
      inp.min = "0";
      inp.max = "100";
      inp.step = "5";
      inp.value = String(Math.round(get() * 100));
      const out = document.createElement("span");
      out.className = "fault-val mono";
      out.textContent = `${inp.value}%`;
      inp.addEventListener("input", () => {
        set(Number(inp.value) / 100);
        out.textContent = `${inp.value}%`;
        touched();
      });
      const r = div("insp-row");
      const l = document.createElement("span");
      l.className = "insp-label";
      l.textContent = label;
      r.append(l, inp, out);
      return r;
    };
    const num = (label: string, get: () => number, set: (v: number) => void, step = "10") => {
      const inp = document.createElement("input");
      inp.type = "number";
      inp.min = "0";
      inp.step = step;
      inp.value = String(get());
      inp.addEventListener("change", () => {
        set(Math.max(0, Number(inp.value) || 0));
        touched();
      });
      const r = div("insp-row");
      const l = document.createElement("span");
      l.className = "insp-label";
      l.textContent = label;
      r.append(l, inp);
      return r;
    };

    const applyTo = document.createElement("select");
    for (const v of ["both", "requests", "responses"] as const) {
      applyTo.append(opt(v, v, v === f.applyTo));
    }
    applyTo.addEventListener("change", () => {
      f.applyTo = selValue(applyTo) as Faults["applyTo"];
      touched();
    });

    const partition = document.createElement("input");
    partition.type = "checkbox";
    partition.checked = f.partition;
    partition.addEventListener("change", () => {
      f.partition = partition.checked;
      touched();
    });
    const pRow = div("insp-row");
    const pl = document.createElement("span");
    pl.className = "insp-label";
    pl.textContent = "partition";
    pRow.append(pl, partition);

    wrap.append(
      row("apply to", applyTo),
      pct("drop", () => f.dropProb, (v) => (f.dropProb = v)),
      pct("corrupt", () => f.corruptProb, (v) => (f.corruptProb = v)),
      num("delay min ms", () => f.delayMin, (v) => (f.delayMin = v)),
      num("delay max ms", () => f.delayMax, (v) => (f.delayMax = v)),
      num("reorder window", () => f.reorderWindow, (v) => (f.reorderWindow = v), "1"),
      pRow,
    );
    return wrap;
  }

  function behaviorRow(i: ModelInstance, fnName: string): HTMLElement {
    const setting = () => inst(i.id)?.behaviors[fnName] ?? { kind: "reply", config: {} };
    const catalog = (
      JSON.parse(sim!.behavior_catalog(i.schemaNs, i.protocol, fnName)) as {
        kind: string;
        label: string;
        applies: boolean;
      }[]
    )
      // `script` lazy-loads its wasm on first pick, so it needs a loader
      .filter((e) => e.applies && (e.kind !== "script" || loadScripted !== null))
      .filter((e) => !offered || offered.has(e.kind) || e.kind === setting().kind);

    const wrap = div("behavior-row");
    const head = div("behavior-head");
    const name = document.createElement("span");
    name.className = "behavior-fn mono";
    name.textContent = fnName;
    const sel = document.createElement("select");
    sel.className = "behavior-kind";
    for (const e of catalog) sel.append(opt(e.kind, e.label, e.kind === setting().kind));
    head.append(name, sel);
    wrap.append(head);

    const cfgHost = div("behavior-cfg-host");
    wrap.append(cfgHost);

    const renderConfig = () => {
      cfgHost.replaceChildren();
      if (setting().kind === "forward") {
        cfgHost.append(forwardConfig(i, fnName));
        return;
      }
      if (setting().kind === "script") {
        cfgHost.append(scriptConfig(i, fnName));
        return;
      }
      if (setting().kind === "fault") {
        // Nothing to configure: a fault has no ordinal and no body.
        cfgHost.append(
          muted(
            "Fails every call with no declared error. The caller sees a provider fault, not one of this function's errors.",
            "behavior-hint",
          ),
        );
        return;
      }
      const cfg = document.createElement("textarea");
      cfg.className = "behavior-config mono";
      cfg.rows = 3;
      cfg.spellcheck = false;
      cfg.value = JSON.stringify(setting().config, null, 1);
      cfg.addEventListener("change", () => {
        try {
          JSON.parse(cfg.value || "{}");
          cfg.classList.remove("bad");
          sim!.set_behavior(i.id, fnName, setting().kind, cfg.value || "{}");
          refresh();
        } catch {
          cfg.classList.add("bad");
        }
      });
      cfgHost.append(cfg);
    };

    sel.addEventListener("change", async () => {
      const kind = selValue(sel);
      if (kind === "script" && !scripted) {
        // First `script` pick: pull the scripted wasm and re-seat the session
        // on it. If it fails to load, roll the picker back and bail.
        if (!(await ensureScripted())) {
          sel.value = setting().kind;
          return;
        }
        pendingCalls.clear();
        sim!.set_behavior(i.id, fnName, "script", JSON.stringify({ source: DEFAULT_SCRIPT }));
        refresh();
        redraw();
        return;
      }
      const config = kind === "script" ? JSON.stringify({ source: DEFAULT_SCRIPT }) : "{}";
      sim!.set_behavior(i.id, fnName, kind, config); // other configs default engine-side
      refresh();
      renderConfig();
      redrawSoft();
    });
    renderConfig();
    return wrap;
  }

  /** The Rhai source box for a `Script` behaviour. `params` (the decoded
   *  request) and a persistent `state` map are in scope; the last expression is
   *  the reply, `throw` raises an error. */
  function scriptConfig(i: ModelInstance, fnName: string): HTMLElement {
    const wrap = div("script-cfg");
    const src = () =>
      ((inst(i.id)?.behaviors[fnName]?.config ?? {}) as { source?: string }).source ?? DEFAULT_SCRIPT;
    const ta = document.createElement("textarea");
    ta.className = "behavior-config script mono";
    ta.rows = 6;
    ta.spellcheck = false;
    ta.value = src();
    ta.addEventListener("change", () => {
      sim!.set_behavior(i.id, fnName, "script", JSON.stringify({ source: ta.value }));
      refresh();
    });
    wrap.append(ta);
    return wrap;
  }

  /** The two-select editor for a `Forward` behaviour. */
  function forwardConfig(i: ModelInstance, fnName: string): HTMLElement {
    const wrap = div("forward-cfg");
    const cfg = () =>
      (inst(i.id)?.behaviors[fnName]?.config ?? {}) as { viaConnectionId?: string; targetFn?: string };
    const push = (next: { viaConnectionId?: string; targetFn?: string }) => {
      sim!.set_behavior(i.id, fnName, "forward", JSON.stringify({ ...cfg(), ...next }));
      refresh();
    };

    const viaSel = document.createElement("select");
    viaSel.className = "forward-via";
    viaSel.append(opt("", "via connection…", !cfg().viaConnectionId));
    for (const conn of model!.connections) {
      const c = inst(conn.clientId);
      const s = inst(conn.serverId);
      viaSel.append(
        opt(
          conn.id,
          `${c?.name ?? conn.clientId} → ${s?.name ?? conn.serverId}`,
          conn.id === cfg().viaConnectionId,
        ),
      );
    }

    const fnHost = div("forward-fn-host");
    const renderFnSel = () => {
      fnHost.replaceChildren();
      const conn = model!.connections.find((x) => x.id === selValue(viaSel));
      const s = conn && inst(conn.serverId);
      const found = s && findProtocol(shape!, s.schemaNs, s.protocol);
      if (!found) return;
      const fnSel = document.createElement("select");
      fnSel.className = "forward-fn";
      found.protocol.functions.forEach((f, idx) =>
        fnSel.append(opt(f.name, f.name, f.name === cfg().targetFn || (idx === 0 && !cfg().targetFn))),
      );
      fnSel.addEventListener("change", () => push({ targetFn: selValue(fnSel) }));
      if (!cfg().targetFn) push({ targetFn: found.protocol.functions[0]?.name });
      fnHost.append(row("fn", fnSel));
    };

    viaSel.addEventListener("change", () => {
      push({ viaConnectionId: selValue(viaSel) });
      renderFnSel();
    });
    renderFnSel();
    wrap.append(row("via", viaSel), fnHost);
    return wrap;
  }

  /** The CALL tab: an optional `via` connection picker, then one block per
   *  protocol function — each with its own args, send button and reply. */
  function renderCallForm(i: ModelInstance): HTMLElement {
    const found = findProtocol(shape!, i.schemaNs, i.protocol)!;
    const wrap = div("call-form");

    const liveConns = connsFor(i.id).filter((c) => live(c.id));
    let connSel: HTMLSelectElement | null = null;
    if (liveConns.length > 1) {
      connSel = document.createElement("select");
      connSel.className = "call-conn";
      liveConns.forEach((c, idx) =>
        connSel!.append(opt(c.id, `→ ${inst(c.serverId)?.name ?? c.serverId}`, idx === 0)),
      );
      wrap.append(row("via", connSel));
    }
    const pickConn = () => (connSel ? selValue(connSel) || liveConns[0]?.id : liveConns[0]?.id);

    // one self-contained block per function: its args, send + compare buttons,
    // the reply, and (2g) how it looks over every envelope/codec — separated by
    // a short centred rule
    const block = (fn: FnShape) => {
      const b = div("call-block");
      const name = document.createElement("div");
      name.className = "call-fn-name mono";
      name.textContent = fn.name;
      b.append(name);

      const form = argsForm(fn.args, found.schema);
      const host = div("call-args");
      host.append(form.el);
      b.append(host);

      const out = div("call-out mono");
      const compareOut = div("compare-out");

      const btns = div("call-btns");
      btns.append(
        button("send", "primary", () => {
          const connId = pickConn();
          if (!connId || !sim) return;
          out.className = "call-out mono";
          let params: unknown;
          try {
            params = form.read();
          } catch (e) {
            out.textContent = (e as Error).message;
            out.classList.add("err");
            return;
          }
          out.textContent = "…";
          let id: number;
          try {
            id = sim.call(connId, fn.name, JSON.stringify(params));
          } catch (e) {
            out.textContent = String((e as Error).message ?? e);
            out.classList.add("err");
            return;
          }
          pendingCalls.set(id, { out, throws: fn.throws });
          if (clockMode === "real") sim.run();
          afterAdvance();
        }),
        button("compare", "", () => {
          const connId = pickConn();
          if (!connId || !sim) return;
          let params: unknown;
          try {
            params = form.read();
          } catch (e) {
            compareOut.replaceChildren(muted((e as Error).message, "err"));
            return;
          }
          let raw: string;
          try {
            raw = sim.compare(connId, fn.name, JSON.stringify(params));
          } catch (e) {
            compareOut.replaceChildren(muted(String((e as Error).message ?? e), "err"));
            return;
          }
          renderCompare(compareOut, JSON.parse(raw) as Record<string, CompareEntry>);
        }),
      );
      btns.lastElementChild!.setAttribute(
        "title",
        "run this call over every envelope/codec combo and compare the replies",
      );
      // comparing envelopes and codecs is a sandbox tool, not a lesson's
      if (lesson) btns.lastElementChild!.remove();
      b.append(btns, out, compareOut);
      return b;
    };

    found.protocol.functions.forEach((fn, idx) => {
      if (idx > 0 || connSel) wrap.append(sep());
      wrap.append(block(fn));
    });
    return wrap;
  }

  function flashInspectorError(msg: string) {
    const p = muted(msg, "err");
    inspectorEl.prepend(p);
    setTimeout(() => p.remove(), 4000);
  }

  // ── lifecycle ────────────────────────────────────────────────────────
  /** Full re-render: model, frame-log sources (clears the list), canvas,
   *  inspector, clock bar. */
  function redraw() {
    refresh();
    if (selectedId && !inst(selectedId)) selectedId = null;
    if (selectedConnId && !model?.connections.some((c) => c.id === selectedConnId)) {
      selectedConnId = null;
    }
    if (selectedNodeId && !model?.nodes.some((n) => n.id === selectedNodeId)) {
      selectedNodeId = null;
    }
    flog.setSources(logSources(), frameApi);
    paintClock();
    renderCanvas();
    renderInspector();
  }
  /** Like `redraw` but keeps the frame-log list (a behaviour edit doesn't
   *  reset the wire). */
  function redrawSoft() {
    refresh();
    renderCanvas();
    renderInspector();
    paintClock();
  }

  return {
    el,
    setShape(shapeObj, serialized) {
      shape = shapeObj;
      shapeJson = JSON.stringify(shapeObj);
      try {
        if (serialized) sim = new SimClass(shapeJson, serialized);
        else if (!sim) sim = new SimClass(shapeJson);
        else sim.set_shape(shapeJson);
      } catch {
        sim = new SimClass(shapeJson);
      }
      selectedConnId = null;
      selectedNodeId = null;
      refresh();
      const wanted = opts.select;
      selectedId = wanted
        ? (model?.instances.find((i) => i.id === wanted || i.name === wanted)?.id ?? null)
        : null;
      renderPalette();
      redraw();
      // A restored link may carry `script` behaviours the lean wasm only stubs —
      // upgrade in the background, then re-render on the real engine.
      if (!scripted && sessionHasScript()) void ensureScripted().then(redraw);
    },
    serialize() {
      return sim ? sim.link() : "";
    },
    record(on) {
      if (!sim) return null;
      if (on) {
        sim.record_start();
        paintClock();
        return null;
      }
      lastRecording = JSON.parse(sim.record_stop()) as Recording;
      paintClock();
      return lastRecording;
    },
    async replay(rec) {
      lastRecording = rec;
      await replayInView(rec);
    },
    destroy() {
      pause();
      window.removeEventListener("resize", onResize);
      sim?.free();
      sim = null;
    },
  };
}

// ── tiny DOM helpers ───────────────────────────────────────────────────
function div(cls: string): HTMLDivElement {
  const d = document.createElement("div");
  d.className = cls;
  return d;
}
function labelled(area: string, content: HTMLElement): HTMLElement {
  content.dataset.area = area;
  return content;
}
function section(text: string): HTMLElement {
  const h = document.createElement("div");
  h.className = "insp-section";
  h.textContent = text;
  return h;
}
/** A short, centred rule between repeated blocks (call fns, behaviour rows). */
function sep(): HTMLHRElement {
  const h = document.createElement("hr");
  h.className = "insp-sep";
  return h;
}
function row(label: string, control: HTMLElement): HTMLElement {
  const r = div("insp-row");
  const l = document.createElement("span");
  l.className = "insp-label";
  l.textContent = label;
  r.append(l, control);
  return r;
}
function facts(pairs: [string, string | Node][]): HTMLElement {
  const f = div("insp-facts");
  for (const [k, v] of pairs) {
    const kv = div("fact");
    const kk = document.createElement("span");
    kk.className = "insp-label";
    kk.textContent = k;
    const vv = document.createElement("span");
    vv.className = "fact-v";
    if (typeof v === "string") vv.textContent = v;
    else vv.append(v);
    kv.append(kk, vv);
    f.append(kv);
  }
  return f;
}
function muted(text: string, extra = ""): HTMLElement {
  const p = document.createElement("p");
  p.className = `muted pad ${extra}`.trim();
  p.textContent = text;
  return p;
}
function button(text: string, variant: string, onClick: () => void): HTMLButtonElement {
  const b = document.createElement("button");
  b.className = `sim-btn ${variant}`;
  b.textContent = text;
  b.addEventListener("click", onClick);
  return b;
}
/** 2g — `Sim.compare()` sends this exact call again over a throwaway
 *  connection for every `envelope × wire-codec` combination the protocol
 *  supports (e.g. `comline.call@3/json`, `jsonrpc@1/json`) and reports each
 *  one's decoded reply. They're expected to always agree — the wire shouldn't
 *  change what the call means — so a mismatch is a bug in one of the
 *  envelopes or codecs, not a legitimate difference. Renders that verdict as
 *  one plain-language sentence, then a table of combo → wire bytes → the
 *  decoded reply (or error/timeout) each one produced. */
function renderCompare(host: HTMLElement, combos: Record<string, CompareEntry>): void {
  host.replaceChildren();
  const entries = Object.entries(combos);
  if (!entries.length) {
    host.append(muted("no envelope/codec combo applies here"));
    return;
  }
  const outcomeText = (r: CallOutcome): string => {
    if (r.status === "ok") {
      return r.value === null || r.value === undefined ? "(no reply)" : JSON.stringify(r.value);
    }
    if (r.status === "err") return `err ${r.ordinal} · ${JSON.stringify(r.body)}`;
    if (r.status === "timeout") return "timeout";
    if (r.status === "fault") return "provider fault";
    return r.message ?? r.status;
  };
  const canon = entries.map(([, v]) => JSON.stringify(v.result));
  const agree = canon.every((c) => c === canon[0]);

  const note = document.createElement("p");
  note.className = `compare-note ${agree ? "ok" : "err"}`;
  note.textContent = agree
    ? `✓ same reply on all ${entries.length} envelope/codec combinations below`
    : "⚠ this call decoded a different reply depending on envelope/codec — a bug in one of them, below";
  host.append(note);

  const table = document.createElement("table");
  table.className = "compare-table";
  const thead = document.createElement("thead");
  const headRow = document.createElement("tr");
  for (const [label, hint] of [
    ["envelope / codec", "the envelope this run of the call went in on the wire and how its values were encoded"],
    ["wire bytes", "size of the request + response on the wire for this combo (the handshake isn't counted)"],
    ["reply", "the decoded reply this combo produced — or its error / timeout"],
  ] as const) {
    const th = document.createElement("th");
    th.textContent = label;
    th.title = hint;
    headRow.append(th);
  }
  thead.append(headRow);
  const tbody = document.createElement("tbody");
  entries.forEach(([combo, v], i) => {
    const r = document.createElement("tr");
    if (!agree && canon[i] !== canon[0]) r.classList.add("mismatch");
    const bytes = v.frames
      .filter((f) => f.kind !== "handshake")
      .reduce((n, f) => n + f.bytes.length, 0);
    for (const text of [combo, `${bytes} B`, outcomeText(v.result)]) {
      const c = document.createElement("td");
      c.textContent = text;
      r.append(c);
    }
    tbody.append(r);
  });
  table.append(thead, tbody);
  host.append(table);
}
function selValue(sel: HTMLSelectElement): string {
  return (
    sel.value ||
    [...sel.options].find((o) => o.selected)?.value ||
    sel.options[0]?.value ||
    ""
  );
}
function opt(value: string, text: string, selected = false): HTMLOptionElement {
  const o = document.createElement("option");
  o.value = value;
  o.textContent = text;
  if (selected) o.selected = true;
  return o;
}

/** A playground package has no history: its wire numbers and lines are a first version's. */
const PROVISIONAL =
  "wire numbers and lines are a first version's — provisional, as a first build's are until `comline package release`";

/** `comline.handshake@2 (exchange = offer, ...)`, or the handshake's name alone. */
function handshakeLabel(c: { handshake: string; params?: Record<string, string> }): string {
  const params = Object.entries(c.params ?? {});
  return params.length ? `${c.handshake} (${params.map(([k, v]) => `${k} = ${v}`).join(", ")})` : c.handshake;
}
