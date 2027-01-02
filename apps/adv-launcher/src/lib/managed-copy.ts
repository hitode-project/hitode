export function containsManagedCopy(folder: string, path: string) {
  if (path === folder || path.startsWith(folder + "/")) return true;
  const managedPath = (value: string) => {
    if (!value.includes("/Containers/Data/Application/")) return null;
    const marker = "/imports/";
    const index = value.lastIndexOf(marker);
    if (index < 0) return null;
    const expected = "/Library/Application Support/org.hitode.launcher";
    if (!value.slice(0, index).endsWith(expected)) return null;
    const tail = value.slice(index + marker.length);
    const slash = tail.indexOf("/");
    return slash < 0 ? { id: tail, suffix: "" } : { id: tail.slice(0, slash), suffix: tail.slice(slash + 1) };
  };
  const game = managedPath(path);
  const copy = managedPath(folder);
  return game !== null && copy !== null && game.id === copy.id
    && (copy.suffix === "" || game.suffix === copy.suffix || game.suffix.startsWith(copy.suffix + "/"));
}
