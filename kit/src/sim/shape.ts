/// The shape of a compiled project as the simulator sees it — a 1:1 mirror of
/// the WASM `describe_project` output. Everything here is derived from the
/// frozen IR; nothing is re-implemented.

export interface ProjectShape {
  schemas: SchemaShape[];
  /** The package's connection, when its protocols run on one. */
  connection?: ConnectionShape;
}

/** The package connection: what every protocol on it shares. */
export interface ConnectionShape {
  /** Canonical: `comline.call@3` (core's default), `comline.call@2`, ... */
  envelope: string;
  /** Canonical: `comline.handshake@2` (core's default), `comline.handshake@1` or `none`. */
  handshake: string;
  /** `comline.handshake@2`'s four parameters, each as written or its default. */
  params?: Record<string, string>;
  /**
   * Under `comline.handshake@2`: the encoded `Hello` each end sends, hex. A playground
   * package has no history, so its numbers and lines are a first version's:
   * provisional, as a first build's are until `comline package release`.
   */
  hello?: string;
}

export interface SchemaShape {
  /** `::`-joined, e.g. `chat` or `wire::frame`. */
  namespace: string;
  /** `0x`-prefixed 16 hex digits — the value the generators emit as `IR_HASH`. */
  ir_hash: string;
  protocols: ProtocolShape[];
  errors: ErrorShape[];
  /** Every struct / enum in the schema, for the call form's nested inputs. */
  types: TypeDef[];
}

export interface ProtocolShape {
  name: string;
  envelope: "comline.call@1" | "comline.call@2" | "comline.call@3" | "jsonrpc@1";
  /** The number its frames carry on the connection (its wire number under `comline.call@3`). */
  number?: number;
  functions: FnShape[];
}

export interface FnShape {
  name: string;
  /** 0-based position in the protocol. */
  index: number;
  /** What its call carries on the wire: its wire number under `comline.call@3`, else its position. */
  call?: number;
  /** No return at all — a fire-and-forget `notify`. */
  oneway: boolean;
  args: ArgShape[];
  returns: TypeRef | null;
  throws: ThrowShape[];
}

export interface ArgShape {
  name: string;
  ty: TypeRef;
}

export interface ThrowShape {
  ordinal: number;
  /** The error's name, or `"<unresolved>"` for a bare `throws` slot. */
  name: string;
}

export interface ErrorShape {
  ordinal: number;
  name: string;
  message: string;
  fields: FieldShape[];
}

export interface FieldShape {
  name: string;
  ty: TypeRef;
  optional: boolean;
}

export type TypeDef =
  | { kind: "struct"; name: string; fields: FieldShape[] }
  | { kind: "enum"; name: string; variants: string[] }
  /** `type Name = target`: a name for another type. */
  | { kind: "alias"; name: string; of: TypeRef };

export type TypeRef =
  | { kind: "prim"; name: string }
  | { kind: "ref"; name: string }
  /** `len` is a fixed array's length (`u8[4]`); absent for `T[]`. */
  | { kind: "array"; of: TypeRef; len?: number; max?: number }
  | { kind: "unit" }
  | { kind: "union"; of: TypeRef[] };

// ── helpers ─────────────────────────────────────────────────────────────

/** The protocol named `name` in schema `ns`, or `undefined`. */
export function findProtocol(
  shape: ProjectShape,
  ns: string,
  name: string,
): { schema: SchemaShape; protocol: ProtocolShape } | undefined {
  const schema = shape.schemas.find((s) => s.namespace === ns);
  const protocol = schema?.protocols.find((p) => p.name === name);
  return schema && protocol ? { schema, protocol } : undefined;
}

/** A short label for a `TypeRef` (`u64`, `Message[]`, `u8[4]`, `A | B`, `()`). */
export function typeLabel(ty: TypeRef): string {
  switch (ty.kind) {
    case "unit":
      return "()";
    case "prim":
    case "ref":
      return ty.name;
    case "array":
      return `${typeLabel(ty.of)}[${ty.len ?? (ty.max === undefined ? "" : `max ${ty.max}`)}]`;
    case "union":
      return ty.of.map(typeLabel).join(" | ");
  }
}

/** A zero value for `ty`, for seeding "reply with value" and the call form.
 *  `ref` types recurse through `types`; unknown / recursive → `null`. */
export function zeroValue(ty: TypeRef, types: TypeDef[], seen: string[] = []): unknown {
  switch (ty.kind) {
    case "unit":
      return null;
    case "array":
      return Array.from({ length: ty.len ?? 0 }, () => zeroValue(ty.of, types, seen));
    case "union":
      return ty.of.length ? zeroValue(ty.of[0], types, seen) : null;
    case "prim":
      return zeroPrim(ty.name);
    case "ref": {
      if (seen.includes(ty.name)) return null;
      const def = types.find((t) => t.name === ty.name);
      if (!def) return null;
      if (def.kind === "alias") return zeroValue(def.of, types, [...seen, ty.name]);
      if (def.kind === "enum") return def.variants[0] ?? null;
      const obj: Record<string, unknown> = {};
      for (const f of def.fields) obj[f.name] = zeroValue(f.ty, types, [...seen, ty.name]);
      return obj;
    }
  }
}

function zeroPrim(name: string): unknown {
  if (name === "bool") return false;
  if (name === "string" || name === "str") return "";
  if (/^[us](8|16|32|64|128)$/.test(name) || name === "f32" || name === "f64" || name === "float") {
    return 0;
  }
  return null;
}
