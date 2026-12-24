/**
 * The header moves the window and lies, unseen, over the top of a large cover.
 * A button that stands there could not be pressed, so the header leaves a gap
 * of its size. The button stays where it is.
 */
export function headerGap(button: HTMLElement): (() => void) | void {
  const header = button.closest(".showcase")?.querySelector<HTMLElement>("header");
  if (!header) return;
  let own = "";
  const measure = () => {
    const a = button.getBoundingClientRect(), b = header.getBoundingClientRect();
    if (header.style.clipPath === own) header.style.clipPath = "";
    own = "";
    if (a.top >= b.bottom || a.bottom <= b.top || a.left >= b.right || a.right <= b.left) return;
    const [x0, x1, y0, y1] = [a.left - b.left, a.right - b.left, a.top - b.top, a.bottom - b.top].map((v) => `${Math.round(v)}px`);
    // The outer edge lies far out, or the menus of the header would be cut off.
    const [near, far] = ["-200vmax", "200vmax"];
    header.style.clipPath = `polygon(evenodd, ${near} ${near}, ${far} ${near}, ${far} ${far}, ${near} ${far}, ${near} ${near}, ${x0} ${y0}, ${x1} ${y0}, ${x1} ${y1}, ${x0} ${y1}, ${x0} ${y0})`;
    own = header.style.clipPath;
  };
  const later = () => requestAnimationFrame(measure);
  const observer = new ResizeObserver(later);
  observer.observe(header);
  observer.observe(button.parentElement ?? button);
  window.addEventListener("resize", later);
  // The cover flies in and comes to rest.
  window.addEventListener("animationend", later, true);
  measure();
  return () => {
    observer.disconnect();
    window.removeEventListener("resize", later);
    window.removeEventListener("animationend", later, true);
    if (header.style.clipPath === own) header.style.clipPath = "";
  };
}
