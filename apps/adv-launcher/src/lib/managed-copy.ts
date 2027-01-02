type ManagedPath = { container: string; id: string; suffix: string };

function managedPath(value: string): ManagedPath | null {
  if (!value.startsWith("/")) return null;
  const containerMarker = "/Containers/Data/Application/";
  const containerIndex = value.indexOf(containerMarker);
  const importsMarker = "/Library/Application Support/org.hitode.launcher/imports/";
  const importsIndex = value.indexOf(importsMarker);
  if (containerIndex < 0 || importsIndex < 0 || importsIndex <= containerIndex) return null;

  const containerStart = containerIndex + containerMarker.length;
  const containerEnd = value.indexOf("/", containerStart);
  if (containerEnd <= containerStart || !value.startsWith(importsMarker, containerEnd)) return null;
  const tail = value.slice(importsIndex + importsMarker.length);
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

export function containsManagedCopy(folder: string, path: string) {
  if (path === folder || path.startsWith(folder + "/")) return true;
  const game = managedPath(path);
  const copy = managedPath(folder);
  return game !== null && copy !== null && pathsShareCopy(copy, game);
}

export function isStaleManagedCopy(folder: string, path: string) {
  const game = managedPath(path);
  const copy = managedPath(folder);
  return game !== null && copy !== null
    && game.container !== copy.container
    && pathsShareCopy(copy, game);
}
