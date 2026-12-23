import { tick } from "svelte";

/**
 * The game last chosen in the library, for every layout alike. Coming back
 * from another page returns to it. It is kept until the launcher closes.
 */
export const lastGame = $state<{ id: string | null; open: boolean }>({ id: null, open: false });

/** Brings the last game into view once the page has its place back. */
export function showLastGame(scroller: HTMLElement | undefined): void {
  const id = lastGame.id;
  if (!id || !scroller) return;
  // The navigator puts the page back to where it was scrolled before this runs.
  void tick().then(() => {
    const card = scroller.querySelector<HTMLElement>(`[data-id="${CSS.escape(id)}"]`);
    if (!card) return;
    const view = scroller.getBoundingClientRect();
    const rect = card.getBoundingClientRect();
    // A card cut at the edge stays: the page is where the player left it.
    const seen = Math.min(rect.bottom, view.bottom) - Math.max(rect.top, view.top);
    if (seen >= Math.min(rect.height, view.height) / 2) return;
    scroller.scrollTop += rect.top + rect.height / 2 - (view.top + view.height / 2);
  });
}
