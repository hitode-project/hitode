/** Encode the host's existing pairing URI verbatim. No remote image service,
 * protocol conversion or persistent cache. */
export async function pairingQr(uri: string): Promise<string> {
  if (!uri.startsWith("hitode-pair://v2?") || /[^\x21-\x7e]/.test(uri)) return "";
  const { default: qrCode } = await import("qrcode-generator");
  const code = qrCode(0, "M");
  code.addData(uri, "Byte");
  code.make();
  return code.createDataURL(5);
}

/** Preview only the address. The host verifies the code and fingerprint when pairing. */
export function pairingLink(text: string) {
  const uri = text.replace(/\s/g, "");
  const prefix = "hitode-pair://v2?";
  if (!uri.startsWith(prefix) || uri.length > 1024) return null;
  const fields = new URLSearchParams(uri.slice(prefix.length));
  if (["h", "p", "k", "fp"].some(key => fields.getAll(key).length !== 1)) return null;
  const host = fields.get("h") ?? "";
  const port = fields.get("p") ?? "";
  if (!/^[a-z0-9.:[\]-]+$/i.test(host) || !/^\d+$/.test(port) || +port < 1 || +port > 65535 ||
      !/^[0-9a-tv-z]{8}$/i.test(fields.get("k")?.replaceAll("-", "") ?? "") ||
      !/^[0-9a-f]{32}$/i.test(fields.get("fp") ?? "") || /[%+#]/.test(uri)) return null;
  return { uri, address: (host.includes(":") && !host.startsWith("[") ? "[" + host + "]" : host) + ":" + port };
}
