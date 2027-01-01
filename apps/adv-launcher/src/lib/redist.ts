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

/** What the player reads before a component is downloaded. */
export const COMPONENT_SOURCES: Record<ComponentId, string> = {
  "vc140-mfc": "从微软官方获取并安装到共享环境，所有游戏只需一次。",
  "wine-mono": "从 WineHQ 官方获取（约 38 MB），所有游戏只需一次。",
  "wine-x64": "从 Hitode 的 GitHub 发布页获取（约 27 MB），所有游戏只需一次。64 位游戏与其他游戏共用同一个 C 盘。",
};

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
