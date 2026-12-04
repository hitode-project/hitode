/** Mount a fixed overlay on document.body so ancestor contain/transform/overflow rules cannot trap or clip it. */
export function portal(node: HTMLElement) {
  document.body.appendChild(node);
  return {
    destroy() {
      node.remove();
    },
  };
}
