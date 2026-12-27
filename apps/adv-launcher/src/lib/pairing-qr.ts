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
