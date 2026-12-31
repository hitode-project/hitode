export type ComponentId = "vc140-mfc" | "wine-mono" | "wine-x64";

export interface RuntimeComponent {
  id: ComponentId;
  name: string;
  /** The missing module, for a component found by its module. */
  dll?: string;
}

const COMPONENTS: readonly { id: ComponentId; name: string; dlls: readonly string[] }[] = [
  {
    id: "vc140-mfc",
    name: "Microsoft Visual C++ 2015–2022",
    dlls: ["mfc140u.dll", "mfc140.dll", "mfcm140u.dll", "mfcm140.dll"],
  },
  // The .NET / CLR runtime shim, which only Wine Mono makes useful.
  { id: "wine-mono", name: "Wine Mono", dlls: ["mscoree.dll"] },
  { id: "wine-x64", name: "Wine x86_64", dlls: [] },
];

/** The product name of a component; an unknown one is shown by its ID. */
export function componentName(id: string): string {
  return COMPONENTS.find((entry) => entry.id === id)?.name ?? id;
}

/** Recognizes a missing DLL served by a known redistributable component. */
export function componentForDll(dll: string): RuntimeComponent | null {
  const name = dll.trim();
  const entry = COMPONENTS.find((entry) => entry.dlls.includes(name.toLowerCase()));
  return entry ? { id: entry.id, name: entry.name, dll: name } : null;
}

/** The component that a host `missing_dll:` or `missing_component:` error asks for. */
export function missingRuntimeComponent(message: string): RuntimeComponent | null {
  const dll = /^missing_dll:(.+)$/.exec(message)?.[1];
  if (dll) return componentForDll(dll);
  const id = /^missing_component:([a-z0-9-]+)(?::|$)/.exec(message)?.[1];
  const entry = COMPONENTS.find((entry) => entry.id === id);
  return entry ? { id: entry.id, name: entry.name } : null;
}

/** Whether the host can continue only in a new process, as its Wine server keeps one prefix. */
export function needsRestart(message: string): boolean {
  return message.startsWith("restart_required:");
}
