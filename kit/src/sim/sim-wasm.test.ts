/// The engine lives in `ComlineProject/simulator` (Rust → WASM), pulled in as
/// the `comline-simulator` git dependency. This proves the wasm loads and its
/// `Sim` surface round-trips a call.

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { strict as assert } from "node:assert";
import { test } from "node:test";

import initEditor, { describe_project } from "../../pkg-editor/comline_playground_wasm.js";
import initSim, { Sim } from "comline-simulator";

const simWasm = fileURLToPath(
  import.meta.resolve("comline-simulator/pkg/comline_simulator_bg.wasm"),
);

await initEditor(
  readFileSync(fileURLToPath(new URL("../../pkg-editor/comline_playground_wasm_bg.wasm", import.meta.url))),
);
await initSim(readFileSync(simWasm));

const CHAT = `struct Message {
    body: char[max 64]
    seq: u64
}

protocol Chat {
    function send(text: char[max 64]) -> Message;
}
`;

const spec = (role: "server" | "client") =>
  JSON.stringify({ schemaNs: "chat", protocol: "Chat", role });

test("the sim wasm instantiates and round-trips a call", () => {
  const shape = JSON.stringify(describe_project([{ path: "chat.ids", source: CHAT }]));
  const sim = new Sim(shape);

  const srv = sim.add_instance(spec("server"));
  const cli = sim.add_instance(spec("client"));
  const conn = sim.add_connection(cli, srv);

  const id = sim.call(conn, "send", JSON.stringify(["hi"]));
  sim.run();

  const result = JSON.parse(sim.result(id)!);
  assert.equal(result.status, "ok");
  assert.deepEqual(result.value, { body: "", seq: 0 }); // default seeded reply = zero value

  // Core's defaults: `comline.call@3` and `comline.handshake@2`, whose `offer` exchange is
  // three messages (hello, answer, verdict).
  const frames = JSON.parse(sim.frames(conn));
  assert.equal(frames.length, 5, "three comline.handshake@2 handshake frames, then request + response");
  assert.deepEqual(
    frames.slice(0, 3).map((f: { kind: string }) => f.kind),
    ["handshake", "handshake", "handshake"],
  );
  assert.equal(frames[3].kind, "request");
  assert.equal(frames[4].kind, "response");
});

test("a behaviour swap and a shareable link work through the facade", () => {
  const shape = JSON.stringify(describe_project([{ path: "chat.ids", source: CHAT }]));
  const sim = new Sim(shape);
  const srv = sim.add_instance(spec("server"));
  const cli = sim.add_instance(spec("client"));
  const conn = sim.add_connection(cli, srv);
  // `echo` replies with the arguments, which aren't a `Message`: comline.packed@1 (the
  // default) would fault the call, so this one speaks the self-describing JSON.
  sim.set_transport(conn, "auto", "json");

  sim.set_behavior(srv, "send", "echo", "{}");
  const id = sim.call(conn, "send", JSON.stringify(["echo me"]));
  sim.run();
  assert.deepEqual(JSON.parse(sim.result(id)!).value, ["echo me"]);

  const link = sim.link();
  const restored = new Sim(shape, link);
  assert.equal(JSON.parse(restored.session_json()).instances.length, 2);
});
