import { flushSync } from "svelte";
import { hostInfo, inTauri } from "./bridge";

let motionToken = 0;

/** Sets `data-motion` for a View Transition and returns a cleanup guarded against newer transitions. */
export function claimMotion(motion: string): () => void {
  const root = document.documentElement;
  const token = ++motionToken;
  root.dataset.motion = motion;
  return () => {
    if (token === motionToken) delete root.dataset.motion;
  };
}

function guessPlatform(): string {
  const ua = navigator.userAgent;
  if (/Android/.test(ua)) return "android";
  if (/iPhone|iPad/.test(ua)) return "ios";
  // iPadOS's web view says it is a Mac; only an iPad has a touch screen among them.
  if (/Mac/.test(ua) && navigator.maxTouchPoints > 1) return "ios";
  if (/Mac/.test(ua)) return "macos";
  if (/Windows/.test(ua)) return "windows";
  return "linux";
}

/**
 * Where the launcher runs. Touch (Android, iOS, or `?phone` in the URL while
 * developing, which also simulates the status bar and home indicator insets)
 * decides input and the in-game overlay. The window decides the layout: the
 * phone layout below 600 px on a desktop, and on touch unless the window is
 * at least 760 × 600 px, so a split screen, a slide-over window or a folded
 * phone falls back to it while a tablet or an unfolded phone gets the sidebar.
 */
class Device {
  platform = $state(guessPlatform());
  version = $state("browser preview");
  /** A native game view is attached under the webview. */
  gameView = $state(false);
  windowsNative = $state(false);
  nativeLaunch = $state(false);
  saveSets = $state(!inTauri);
  saveSync = $state(!inTauri);
  readonly canLaunch = $derived(!inTauri || this.nativeLaunch || this.gameView);
  readonly embedded = $derived(!inTauri || this.gameView);
  /** A Samsung device with an S Pen; a Bluetooth one can send air actions. */
  penAirActions = $state(false);
  /** An iPad, where Apple Pencil can double tap and squeeze. */
  pencilShortcuts = $state(false);
  readonly simulated = new URLSearchParams(location.search).has("phone");
  readonly touch = $derived(this.platform === "android" || this.platform === "ios" || this.simulated);
  #narrow = $state(false);
  #roomy = $state(false);
  #resizePending = false;
  readonly phone = $derived(this.touch ? !this.#roomy : this.#narrow);

  constructor() {
    const narrow = matchMedia("(max-width: 599px)");
    const roomy = matchMedia("(min-width: 760px) and (min-height: 600px)");
    this.#narrow = narrow.matches;
    this.#roomy = roomy.matches;
    const resize = () => this.#resize(narrow, roomy);
    narrow.addEventListener("change", resize);
    roomy.addEventListener("change", resize);
    if (inTauri) {
      const load = () => {
        hostInfo().then(
          (info) => {
            this.platform = info.platform;
            this.version = info.version;
            this.gameView = info.gameView;
            this.windowsNative = !!info.windowsNative;
            this.nativeLaunch = !!info.nativeLaunch;
            this.saveSets = info.saveSets ?? info.gameView;
            this.saveSync = info.saveSync ?? info.gameView;
            this.penAirActions = info.penAirActions ?? false;
            this.pencilShortcuts = info.pencilShortcuts ?? false;
          },
          (error) => {
            console.error("host_info failed", error);
          },
        );
      };
      load();
      document.addEventListener("visibilitychange", () => {
        if (!document.hidden && this.version === "browser preview") load();
      });
    }
  }

  /**
   * Applies a window size change, crossfading when it swaps the layout. The
   * game screen changes at once: it is transparent over the native game view.
   */
  #resize(narrow: MediaQueryList, roomy: MediaQueryList): void {
    // A single resize can cross both breakpoints. Read the latest values
    // when the snapshot is ready, even if the user already resized again.
    if (this.#resizePending) return;
    const apply = () => {
      this.#narrow = narrow.matches;
      this.#roomy = roomy.matches;
    };
    const root = document.documentElement;
    const swaps = (this.touch ? !roomy.matches : narrow.matches) !== this.phone;
    if (!swaps || !document.startViewTransition || root.dataset.screen === "game") {
      apply();
      return;
    }
    const releaseMotion = claimMotion("fade");
    this.#resizePending = true;
    const transition = document.startViewTransition(() => {
      this.#resizePending = false;
      apply();
      flushSync();
    });
    const done = () => {
      this.#resizePending = false;
      releaseMotion();
    };
    void transition?.ready.catch(() => {});
    void transition?.finished.then(done, done);
  }
}

export const device = new Device();
