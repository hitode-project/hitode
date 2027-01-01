import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

/** Whether the page runs inside the Tauri shell (false in a plain browser during `pnpm dev`). */
export const inTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

/**
 * Controls the host does not back yet show only in the browser preview, so the
 * app never offers a setting that does nothing.
 */
export const preview = !inTauri;

/** Windows delegates executable support to the native loader. Elsewhere a launch
 * asks for the components that a 64-bit or .NET program still needs. */
export function acceptsProgram(arch: string, windowsNative: boolean): boolean {
  return windowsNative || arch === "x86" || arch === "x64";
}

export interface HostInfo {
  version: string;
  /** "macos", "windows", "linux", "android", "ios". */
  platform: string;
  /** A native game view is attached under the webview. */
  gameView: boolean;
  windowsNative?: boolean;
  nativeLaunch?: boolean;
  saveSets?: boolean;
  saveSync?: boolean;
  /** A Samsung device, whose Bluetooth S Pen can send air actions. */
  penAirActions?: boolean;
  pencilShortcuts?: boolean;
  /** iOS: the signature names another bundle identifier, so Files may ignore folder picks. */
  signedForAnotherApp?: boolean;
}

const ACL_PATTERNS = ["not allowed by ACL", "not allowed on window", "not allowed on origin", "not allowed. "];
const STARTUP_DELAYS_MS = [16, 32, 64, 128, 250, 500, 1000];

/** Whether `error` is a Tauri IPC capability / origin rejection (release or debug). */
export function isAclError(error: unknown): boolean {
  const text = String(error);
  return ACL_PATTERNS.some((pattern) => text.includes(pattern));
}

export interface BridgeDeps {
  inTauri: boolean;
  invoke: <T>(command: string, args?: Record<string, unknown>) => Promise<T>;
  listen: <T>(name: string, handler: (payload: T) => void) => Promise<() => void>;
  wait?: ((ms: number) => Promise<void>) | undefined;
  onError?: ((message: string, error: unknown) => void) | undefined;
}

/** Keep related commands in order across concurrent webview requests.
 * Each caller owns its queue, so unrelated UI operations never wait. */
export function commandQueue() {
  let previous: Promise<unknown> = Promise.resolve();
  return function enqueue<T>(send: () => Promise<T>) {
    const next = previous.then(send, send);
    previous = next;
    return next;
  };
}

/**
 * On Android, wry's `RustWebViewClient.currentUrl` starts as `"about:blank"`
 * until UI-thread `onPageStarted` runs. IPC calls sent during initial module
 * evaluation can arrive first on the JavaBridge thread and fail Tauri's
 * local-origin ACL check. Retrying ACL rejections until the first IPC call or
 * listener succeeds covers that startup race without delaying real permission
 * errors later in the session.
 */
export function createHostBridge(deps: BridgeDeps) {
  const wait = deps.wait ?? ((ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms)));
  const onError = deps.onError ?? ((message: string, error: unknown) => console.error(message, error));
  let ready = false;
  let cachedInfo: HostInfo | null = null;
  let pendingInfo: Promise<HostInfo> | null = null;

  async function runWithStartupRetry<T>(operation: () => Promise<T>, cancelled?: () => boolean): Promise<T> {
    for (let attempt = 0; ; attempt++) {
      try {
        const result = await operation();
        ready = true;
        return result;
      } catch (error) {
        const delay = !ready && !cancelled?.() && isAclError(error) ? STARTUP_DELAYS_MS[attempt] : undefined;
        if (delay === undefined) throw error;
        await wait(delay);
        if (cancelled?.()) throw error;
      }
    }
  }

  function invokeHost<T>(command: string, args?: Record<string, unknown>): Promise<T> {
    if (!deps.inTauri) return Promise.reject(new Error("not in Tauri"));
    return runWithStartupRetry(() => (args === undefined ? deps.invoke<T>(command) : deps.invoke<T>(command, args)));
  }

  async function call<T>(command: string, args: Record<string, unknown>, fallback: T): Promise<T> {
    if (!deps.inTauri) return fallback;
    return invokeHost<T>(command, args);
  }

  function hostInfo(): Promise<HostInfo> {
    if (!deps.inTauri) return Promise.reject(new Error("not in Tauri"));
    if (cachedInfo) return Promise.resolve(cachedInfo);
    pendingInfo ??= invokeHost<HostInfo>("host_info").then(
      (info) => {
        cachedInfo = info;
        pendingInfo = null;
        return info;
      },
      (error) => {
        pendingInfo = null;
        throw error;
      },
    );
    return pendingInfo;
  }

  function subscribeHost<T = unknown>(name: string, handler: (payload: T) => void) {
    if (!deps.inTauri) return { ready: Promise.resolve(), close() {} };
    let unlisten: (() => void) | null = null;
    let dropped = false;
    const listening = runWithStartupRetry(
      () =>
        deps.listen<T>(name, (payload) => {
          if (!dropped) handler(payload);
        }),
      () => dropped,
    ).then(
      (stop) => {
        if (dropped) stop();
        else unlisten = stop;
      },
      (error) => {
        if (!dropped) throw error;
      },
    );
    return {
      ready: listening,
      close() {
        dropped = true;
        unlisten?.();
      },
    };
  }

  function onHostEvent<T = unknown>(name: string, handler: (payload: T) => void): () => void {
    const listener = subscribeHost(name, handler);
    void listener.ready.catch(error => onError(`listen(${name}) failed`, error));
    return listener.close;
  }

  return { invokeHost, call, hostInfo, subscribeHost, onHostEvent };
}

const bridge = createHostBridge({
  inTauri,
  invoke: <T>(command: string, args?: Record<string, unknown>) =>
    args === undefined ? invoke<T>(command) : invoke<T>(command, args),
  listen: <T>(name: string, handler: (payload: T) => void) => listen<T>(name, (event) => handler(event.payload)),
});

/** Invokes a Tauri command or plugin command, retrying startup local-origin ACL races. */
export function invokeHost<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  return bridge.invokeHost<T>(command, args);
}

/** Calls a launcher command; outside Tauri it resolves to `fallback` so pages work in a browser. */
export function call<T>(command: string, args: Record<string, unknown>, fallback: T): Promise<T> {
  return bridge.call<T>(command, args, fallback);
}

export function hostInfo(): Promise<HostInfo> {
  return bridge.hostInfo();
}

/** Await registration before starting a producer that can immediately emit its first result. */
export const subscribeHost = bridge.subscribeHost;

/** Subscribes to an event the Rust side emits (e.g. "pause" from the menu); a no-op outside Tauri. */
export function onHostEvent<T = unknown>(name: string, handler: (payload: T) => void): () => void {
  return bridge.onHostEvent<T>(name, handler);
}
