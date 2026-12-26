const FOCUSABLE = "a[href], button, input, select, textarea, summary, [tabindex]";
const LAYER = 'dialog, [role="dialog"], [role="alertdialog"], [role="menu"], [aria-modal="true"]';

/** Library-wide shortcuts must not move focus out of a foreground layer. */
export function libraryShortcutsBlocked(): boolean {
  return !!document.querySelector('.add-game .options, dialog[open], [role="dialog"], [aria-modal="true"], [role="menu"], .intro-source-menu');
}

/** Where focus goes back to when a dialog closes, best first. */
const openers = new WeakMap<Element, HTMLElement[]>();
let left: EventTarget | null = null;
if (typeof document !== "undefined") document.addEventListener("focusout", (event) => (left = event.target), true);

function visible(el: HTMLElement): boolean {
  if (typeof el.checkVisibility === "function") {
    return el.checkVisibility({ visibilityProperty: true });
  }
  return el.getClientRects().length > 0 && getComputedStyle(el).visibility !== "hidden";
}

function reachable(el: HTMLElement): boolean {
  return el.isConnected && !el.closest("[inert]") && !el.matches(":disabled") && visible(el);
}

function tabStops(node: HTMLElement): HTMLElement[] {
  return [...node.querySelectorAll<HTMLElement>(FOCUSABLE)].filter((el) => el.tabIndex >= 0 && reachable(el));
}

/** The focused element, then what opened the layers it sits in: a menu item is gone once its dialog closes. */
function openersOf(node: Element): HTMLElement[] {
  // A dialog may already have taken focus when this runs.
  const now = document.activeElement;
  const active = node.contains(now) ? left : now;
  if (!(active instanceof HTMLElement) || active === document.body) return [];
  const found = [active];
  for (let layer = active.closest(LAYER); layer; layer = layer.parentElement?.closest(LAYER) ?? null) {
    found.push(...(openers.get(layer) ?? []));
  }
  return found;
}

/** Hands focus back when a layer closes. Attach it to the layer, or call what it returns once it has closed. */
export function returnFocus(node: HTMLElement): () => void {
  const back = openersOf(node);
  openers.set(node, back);

  function restore(): void {
    const active = document.activeElement;
    if (active && active !== document.body && !node.contains(active)) return;
    const layers = [...document.querySelectorAll<HTMLElement>('[aria-modal="true"]')];
    const target = back.find(reachable) ?? layers.filter((layer) => layer !== node && reachable(layer)).at(-1);
    target?.focus({ preventScroll: true });
  }

  // Svelte makes a layer inert as it starts to leave. Focus goes back then,
  // not after the motion.
  const leaving = new MutationObserver(() => {
    if (node.inert) restore();
  });
  leaving.observe(node, { attributeFilter: ["inert"] });
  return () => {
    leaving.disconnect();
    restore();
    // What lies behind may be inert until the same update ends.
    queueMicrotask(restore);
  };
}

/**
 * Also keeps Tab inside, as the native `<dialog>` does by itself. Attach it to
 * the element that holds the content.
 */
export function dialogFocus(node: HTMLElement): () => void {
  const release = returnFocus(node);

  function onkeydown(event: KeyboardEvent): void {
    if (event.key !== "Tab" || event.defaultPrevented || node.closest("[inert]")) return;
    const active = document.activeElement;
    // A layer opened over this one looks after itself.
    if (active && !node.contains(active) && active.closest(LAYER)?.contains(node) === false) return;
    const stops = tabStops(node);
    const inside = active !== node && node.contains(active);
    const edge = event.shiftKey ? stops[0] : stops.at(-1);
    if (inside && active !== edge) return;
    if (active === node && !event.shiftKey) return;
    event.preventDefault();
    (event.shiftKey ? stops.at(-1) : stops[0])?.focus();
  }

  document.addEventListener("keydown", onkeydown);
  return () => {
    document.removeEventListener("keydown", onkeydown);
    release();
  };
}
