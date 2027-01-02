type ManagedPath = { container: string; id: string; suffix: string };

function managedPath(value: string): ManagedPath | null {
  if (!value.startsWith("/")) return null;
  const containerMarker = "/Containers/Data/Application/";
  const containerIndex = value.indexOf(containerMarker);
  if (containerIndex < 0) return null;
  if (value.slice(0, containerIndex).split("/").some((component) => component === "..")) return null;

  const containerStart = containerIndex + containerMarker.length;
  const containerEnd = value.indexOf("/", containerStart);
  const importsMarker = "/Library/Application Support/org.hitode.launcher/imports/";
  if (containerEnd <= containerStart || !value.startsWith(importsMarker, containerEnd)) return null;

  const tail = value.slice(containerEnd + importsMarker.length);
  const separator = tail.indexOf("/");
  const id = separator < 0 ? tail : tail.slice(0, separator);
  if (!/^[A-Za-z0-9_-]+$/.test(id)) return null;
  const suffix = separator < 0 ? "" : tail.slice(separator + 1);
  if (suffix !== "" && suffix.split("/").some((component) => component === "." || component === ".." || component === "")) {
    return null;
  }
  return {
    container: value.slice(containerStart, containerEnd),
    id,
    suffix,
  };
}

function pathsShareCopy(copy: ManagedPath, game: ManagedPath) {
  return copy.id === game.id
    && (copy.suffix === "" || game.suffix === copy.suffix || game.suffix.startsWith(copy.suffix + "/"));
}

export function isStaleManagedCopy(folder: string, path: string) {
  const game = managedPath(path);
  const copy = managedPath(folder);
  return game !== null && copy !== null
    && game.container !== copy.container
    && pathsShareCopy(copy, game);
}

export function isAssociatedManagedCopy(
  folder: string,
  game: { path: string; offline: string | null },
) {
  if (!game.offline) {
    return game.path === folder || game.path.startsWith(folder + "/");
  }
  return game.offline === "missing" && isStaleManagedCopy(folder, game.path);
}
