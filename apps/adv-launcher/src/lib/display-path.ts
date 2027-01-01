/** Display only. File operations keep the original verbatim Windows path. */
export function displayWinPath(path = ""): string {
  if (!path.startsWith("\\\\?\\")) return path;
  const rest = path.slice(4);
  return /^UNC\\/i.test(rest) ? "\\\\" + rest.slice(4) : rest;
}
