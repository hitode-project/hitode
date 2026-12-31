import assert from "node:assert/strict";
import test from "node:test";
import { componentForDll, componentName, missingRuntimeComponent, needsRestart } from "./redist.ts";

const mfc = { id: "vc140-mfc", name: "Microsoft Visual C++ 2015–2022" };
const mono = { id: "wine-mono", name: "Wine Mono" };

// spec: HOST-LIB-9
test("componentForDll matches the modules of a component regardless of case", () => {
  assert.deepEqual(componentForDll("mfc140u.dll"), { ...mfc, dll: "mfc140u.dll" });
  assert.deepEqual(componentForDll("MFC140.DLL"), { ...mfc, dll: "MFC140.DLL" });
  assert.deepEqual(componentForDll(" MSCOREE.DLL "), { ...mono, dll: "MSCOREE.DLL" });
  assert.equal(componentForDll("vcruntime140.dll"), null);
  assert.equal(componentForDll("d3d11.dll"), null);
});

// spec: HOST-LIB-9, HOST-LIB-16
test("missingRuntimeComponent reads the host errors that name a component", () => {
  assert.deepEqual(missingRuntimeComponent("missing_dll:mfc140u.dll"), { ...mfc, dll: "mfc140u.dll" });
  assert.deepEqual(missingRuntimeComponent("missing_dll:mscoree.dll"), { ...mono, dll: "mscoree.dll" });
  const wide = { id: "wine-x64", name: "Wine x86_64" };
  assert.deepEqual(missingRuntimeComponent("missing_component:wine-x64"), wide);
  assert.deepEqual(missingRuntimeComponent("missing_component:wine-x64: this program needs it"), wide);
  for (const other of [
    "missing_dll:unknown.dll",
    "missing_component:unknown",
    "missing_component:wine-x64-other",
    "failed: missing_component:wine-x64",
    "other error",
  ]) assert.equal(missingRuntimeComponent(other), null, other);
});

// spec: HOST-LIB-16
test("needsRestart recognizes a run that needs another process", () => {
  assert.equal(needsRestart("restart_required:wine-prefix: this process runs another prefix"), true);
  assert.equal(needsRestart("missing_component:wine-x64: this program needs it"), false);
});

test("componentName falls back to the ID", () => {
  assert.equal(componentName("wine-mono"), "Wine Mono");
  assert.equal(componentName("future"), "future");
});
