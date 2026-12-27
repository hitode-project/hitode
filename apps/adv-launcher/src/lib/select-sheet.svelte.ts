// Share one picker between Android and the Windows launcher. Keep native
// select values and events so form bindings and platform pickers elsewhere
// keep working.

import { device } from "./device.svelte";

export interface SheetOption {
  value: string;
  label: string;
  disabled: boolean;
}

export interface OpenSelect {
  title: string;
  options: SheetOption[];
  value: string;
  select: HTMLSelectElement;
  /** Opened from the keyboard, so focus starts on the current option. */
  keyboard: boolean;
}

// A wrapping label includes every option in its textContent. Read just
// the caption, including text nested in spans, without cloning the menu.
function caption(node: Node): string {
  if (node.nodeType === Node.TEXT_NODE) return node.textContent ?? "";
  if (!(node instanceof Element) || node.matches("select, option, input, textarea, button, svg, [hidden], [aria-hidden=true]")) return "";
  return Array.from(node.childNodes, caption).join("");
}

function labelText(label: Element | null): string {
  return label ? caption(label).replace(/\s+/g, " ").trim() : "";
}

function titleOf(select: HTMLSelectElement): string {
  const labelled = select.getAttribute("aria-labelledby");
  const byId = labelled
    ?.split(/\s+/)
    .map((id) => labelText(select.ownerDocument.getElementById(id)))
    .filter(Boolean)
    .join(" ");
  return byId || select.getAttribute("aria-label")?.trim() || Array.from(select.labels ?? [], labelText).filter(Boolean).join(" ");
}

function targetSelect(event: Event): HTMLSelectElement | null {
  const target = event.target;
  const select = target instanceof Element ? target.closest("select") : null;
  return select && !select.matches(":disabled") && !select.multiple && select.size <= 1 ? select : null;
}

class SelectSheet {
  open = $state<OpenSelect | null>(null);

  /** Starts intercepting selects; returns the cleanup. */
  install(): () => void {
    const intercepts = () => device.windowsNative || device.platform === "android" || device.simulated;
    // Blink's MenuListSelectType::DefaultEventHandler opens the popup on
    // mousedown, which a tap synthesizes too (GestureManager::HandleGestureTap),
    // and EventDispatcher skips default handlers of prevented events.
    const swallow = (event: Event) => {
      if (intercepts() && targetSelect(event)) event.preventDefault();
    };
    const onclick = (event: Event) => {
      const select = intercepts() ? targetSelect(event) : null;
      if (!select) return;
      event.preventDefault();
      this.show(select, false);
    };
    const onkeydown = (event: KeyboardEvent) => {
      const select = intercepts() ? targetSelect(event) : null;
      if (!select) return;
      // The keys MenuListSelectType opens its popup for: Space and Enter (on
      // keypress, which a prevented keydown never sends), Alt+Up/Down and F4.
      const opens =
        event.key === "Enter" ||
        event.key === " " ||
        (event.altKey && (event.key === "ArrowDown" || event.key === "ArrowUp")) ||
        (event.key === "F4" && !event.altKey && !event.ctrlKey);
      if (opens) {
        event.preventDefault();
        this.show(select, true);
      }
    };
    document.addEventListener("mousedown", swallow, true);
    document.addEventListener("mouseup", swallow, true);
    document.addEventListener("click", onclick, true);
    document.addEventListener("keydown", onkeydown, true);
    return () => {
      document.removeEventListener("mousedown", swallow, true);
      document.removeEventListener("mouseup", swallow, true);
      document.removeEventListener("click", onclick, true);
      document.removeEventListener("keydown", onkeydown, true);
    };
  }

  show(select: HTMLSelectElement, keyboard: boolean): void {
    if (select.matches(":disabled") || select.multiple || select.size > 1) return;
    this.open = {
      title: titleOf(select),
      options: [...select.options].map((o) => ({
        value: o.value,
        label: o.label || o.text,
        disabled: o.disabled || !!o.parentElement?.closest("optgroup:disabled"),
      })),
      value: select.value,
      select,
      keyboard,
    };
  }

  pick(value: string): void {
    const open = this.open;
    this.open = null;
    if (!open || !open.select.isConnected || open.select.matches(":disabled")) return;
    open.select.focus({ preventScroll: true });
    if (open.select.value === value || !Array.from(open.select.options).some(
      option => option.value === value && !option.matches(":disabled"),
    )) return;
    open.select.value = value;
    open.select.dispatchEvent(new Event("input", { bubbles: true }));
    open.select.dispatchEvent(new Event("change", { bubbles: true }));
  }

  close(): void {
    const open = this.open;
    this.open = null;
    open?.select.focus({ preventScroll: true });
  }
}

export const selectSheet = new SelectSheet();
