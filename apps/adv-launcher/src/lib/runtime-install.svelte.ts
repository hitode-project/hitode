import { preview } from "./bridge";
import { device } from "./device.svelte";
import { gameStorage } from "./game-storage.svelte";
import { cancelRuntimeComponent, importRuntimeComponent, installRuntimeComponent, runtimeComponentInstalled, type InstallStep } from "./host";
import type { ComponentId } from "./redist";

const MB = 1_048_576;
const PREVIEW_BYTES: Record<ComponentId, number> = { "vc140-mfc": 13 * MB, "wine-mono": 38 * MB, "wine-x64": 27 * MB };

/** The installation of a downloadable component, for whichever page waits for it. */
class RuntimeInstall {
  /** How far the running one is; null while there is none. */
  step = $state.raw<InstallStep | null>(null);
  #run = 0;
  #stop: (() => void) | null = null;
  /** The host handles one at a time, and a stopped one may take a moment to end. */
  #last: Promise<unknown> = Promise.resolve();

  /** Downloads the component, or takes it from `file`. False when the player stopped it. */
  async install(id: ComponentId, file?: string): Promise<boolean> {
    this.cancel();
    const run = ++this.#run;
    const show = (step: InstallStep) => { if (run === this.#run) this.step = step; };
    show(file ? { stage: "install" } : { stage: "download", bytes: 0, total: null });
    const stopped = new Promise<false>((resolve) => (this.#stop = () => resolve(false)));
    const done = this.#last.then(async () => {
      if (run !== this.#run) return false;
      if (preview) return this.#pretend(id, show, () => run !== this.#run);
      await (file ? importRuntimeComponent(id, file) : installRuntimeComponent(id, show));
      return true;
    });
    this.#last = done.catch(() => {});
    try {
      return await Promise.race([done, stopped]);
    } finally {
      // A late report must not bring the progress back.
      if (run === this.#run) this.#end();
    }
  }

  /** Stops a download. One that is being unpacked finishes. */
  cancel(): void {
    if (this.step?.stage !== "download") return;
    const stop = this.#stop;
    this.#end();
    stop?.();
    void cancelRuntimeComponent().catch(() => {});
  }

  #end(): void {
    this.#run++;
    this.#stop = null;
    this.step = null;
  }

  async #pretend(id: ComponentId, show: (step: InstallStep) => void, stopped: () => boolean): Promise<boolean> {
    const total = PREVIEW_BYTES[id];
    for (let part = 0; part <= 40; part++) {
      if (stopped()) return false;
      show({ stage: "download", bytes: (total * part) / 40, total });
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
    show({ stage: "install" });
    await new Promise((resolve) => setTimeout(resolve, 800));
    const { summary } = gameStorage;
    if (summary && id === "wine-x64") {
      const components = [...summary.components, { id, version: "11.0", bytes: 111 * MB }];
      gameStorage.summary = { ...summary, components };
    }
    return true;
  }
}

export const runtimeInstall = new RuntimeInstall();

/** Asks for the Win64 half of Wine as 64-bit programs enter the library (ComponentPrompt). */
class Win64Prompt {
  /** How many of the chosen programs need it. */
  request = $state.raw<{ programs: number; resolve: (add: boolean) => void } | null>(null);

  /** Whether to go on and add the programs, with the component or without it. */
  async ask(programs: number): Promise<boolean> {
    if (!programs || device.windowsNative || !device.canLaunch) return true;
    // A host that cannot tell asks again when the game starts.
    const ready = preview
      ? !!gameStorage.summary?.components.some((component) => component.id === "wine-x64")
      : await runtimeComponentInstalled("wine-x64").catch(() => true);
    if (ready) return true;
    return new Promise((resolve) => {
      this.request = { programs, resolve: (add) => { this.request = null; resolve(add); } };
    });
  }
}

export const win64Prompt = new Win64Prompt();
