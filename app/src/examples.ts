/// What the Examples menu offers, in this order. The first is what a fresh
/// visit opens.
///
/// The examples are packages in ComlineProject/examples (the `comline-examples`
/// git dependency), each with its own title and description. What's here is only
/// what concerns the playground; `../examples.ts` puts the two together.

/** An example as the menu loads it. */
export interface Example {
  id: string;
  title: string;
  blurb: string;
  /** The file opened first, by its `name`. */
  entry: string;
  /** Its schemas, `entry` first. A `name` is a path under the package's `src/`. */
  files: { name: string; source: string }[];
}

interface MenuEntry {
  /** The example's directory in ComlineProject/examples. */
  id: string;
  /** What to try with it in the simulate view, after its own description. */
  hint?: string;
}

export const MENU: readonly MenuEntry[] = [
  { id: "chat" },
  { id: "keyvalue" },
  {
    id: "gateway",
    hint: "Host a Frontend server and a Backend client on one machine, and set lookup's behaviour to forward.",
  },
  { id: "telemetry", hint: "Good for the fault sliders." },
];

/** Examples left out of the menu on purpose: a test fails on one in neither list. */
export const NOT_IN_MENU: readonly string[] = [];
