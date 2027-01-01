import { Channel } from "@tauri-apps/api/core";
import { globalLocaleEmulator } from "./windows-tools";
import { playback } from "./playback";
import { gameFilter } from "./upscaling.svelte";
import { call, invokeHost } from "./bridge";
import { loadGameSetup } from "./fake-settings";
import { pickStorageFolder, takePreparedFolder, type FolderPickOptions } from "./storage";

export type Codepage = 932 | 936 | 950;
export interface PlaySession { ended: number; seconds: number }
export interface LastRun { ended: number; summary: RunSummary | null; error: string | null }
export interface Novel {
  id: string; title: string; alttitle: string | null; aliases: string[]; released: string | null;
  description: string | null; developers: { name: string }[];
  image: { thumbnail: string; sexual: number } | null; cover?: string | null;
}
/** A work as Bangumi or NextMoe describes it. */
export interface Work {
  source: "bangumi" | "nextmoe";
  id: string;
  /** The original title, and the Chinese one when it differs. */
  title: string; translated: string | null; aliases: string[]; released: string | null;
  developers: { name: string }[];
  intros: { lang: string; text: string; machine?: boolean }[];
  image: { thumbnail: string; sexual: number } | null; cover?: string | null;
  banner_image?: { thumbnail: string; sexual: number } | null;
  bannerImage?: { thumbnail: string; sexual: number } | null;
  banner?: string | null;
  /** Entries this source names for the same work elsewhere. */
  vndb?: string; bangumi?: string; steam?: string;
}
export interface LibraryGame {
  customCover?: string | null;
  immersiveCover?: string | null;
  vndb: Novel | null;
  /** The same work at other sources, or all there is without a VNDB entry. */
  works?: Work[];
  id: string; title: string; folder: string; exe: string; codepage: Codepage;
  addedAt: number; lastPlayed: number | null; playSeconds: number;
  favorite: boolean; nsfw: boolean; sessions: PlaySession[];
  offline: "disk" | "missing" | "unlinked" | null;
  /** Sent with the list and with replies that can change the folder; false elsewhere. */
  external: boolean;
  daily: Record<string, number>; lastRun: LastRun | null;
  /** Until its setup has run: the setup on the game's first disc. */
  setup?: string;
  /** The folder its setup installed into, behind `C:\Program Files`. */
  programFiles?: string;
}
export interface PlayRecord {
  customCover?: string | null;
  immersiveCover?: string | null;
  id: string; title: string; vndb: Novel | null; works?: Work[]; exe: string; codepage: Codepage;
  lastPlayed: number | null; playSeconds: number; favorite: boolean; nsfw: boolean;
  sessions: PlaySession[]; daily: Record<string, number>; archivedAt: number;
}
export interface DiscInspection {
  label: string; bytes: number; programs: string[]; codepage: Codepage;
}
export interface ExeCandidate {
  path: string; size: number; arch: "x86" | "x64" | "other"; codepage: Codepage;
  inLibrary: string | null;
}
export interface FolderInspection {
  folder: string; title: string; exes: ExeCandidate[];
  suggested: number | null; inLibrary: string | null;
  linkGameId?: string | null; linkGameTitle?: string | null; linkGameExe?: string | null;
  registryFiles?: string[];
}
export interface RegistryImportResult {
  entries: number; normalizedWow64: number;
}
export interface ScanFound {
  folder: string; relative: string; depth: number; title: string;
  exe: ExeCandidate | null; exes: ExeCandidate[]; setup: boolean; inLibrary: string | null;
  linkGameId?: string | null; linkGameTitle?: string | null; linkGameExe?: string | null;
}
export interface GamePatch {
  title?: string; codepage?: Codepage; favorite?: boolean; nsfw?: boolean;
  folder?: string; exe?: string;
}
export interface RunSummary {
  run?: import("./report").ReportRun | null;
  graphics?: import("./report").ReportGraphics | null;
  settings?: import("./report").ReportSettings | null;
  timeline?: import("./report").ReportTimeline | null;
  failure: import("./report").ReportFailure | null;
  hang?: import("./report").ReportHang | null;
  diagnostics?: import("./report").ReportDiagnostics | null;
  perf: import("./report").ReportPerf | null;
  /** Missing in summaries saved before API gaps were recorded. */
  api_gaps?: import("./report").ReportApiGaps | null;
}
export interface NativeFinished {
  gameId: string;
  exitCode: number;
  summary: null;
}
export type GameFinished =
  | { gameId: string; exitCode: number; summary: RunSummary; registry?: RegistryImportResult; missingFonts?: string[] }
  | { gameId: string; error: string; summary: RunSummary };

export async function libraryPickFolder(options?: FolderPickOptions): Promise<string | null> {
  const prepared = takePreparedFolder();
  if (prepared) return prepared;
  const folder = await pickStorageFolder(options);
  if (folder !== undefined) return folder;
  return call("library_pick_folder", {}, null);
}
export function libraryList(): Promise<LibraryGame[]> {
  return call("library_list", {}, []);
}
export function libraryInspect(folder: string): Promise<FolderInspection | null> {
  return call("library_inspect", { folder }, null);
}
export function libraryScan(root: string, depth: number): Promise<ScanFound[]> {
  return call("library_scan", { root, depth }, []);
}
export function libraryAdd(
  folder: string,
  exe: string,
  codepage: Codepage,
  title: string,
  linkGameId?: string | null,
): Promise<LibraryGame | null> {
  return call("library_add", { folder, exe, codepage, title, ...(linkGameId !== undefined ? { linkGameId } : {}) }, null);
}
export function libraryInspectDisc(path: string): Promise<DiscInspection | null> {
  return call("library_inspect_disc", { path }, null);
}
export function libraryAddInstall(target: string | null, setup: string, codepage: Codepage, title: string): Promise<LibraryGame | null> {
  return call("library_add_install", { target, setup, codepage, title }, null);
}
/** Folders setups installed programs into, outside every game's folder. */
export function libraryInstalled(id: string): Promise<{ name: string; folder: string }[]> {
  return call("library_installed", { id }, []);
}
export function libraryUpdate(id: string, patch: GamePatch): Promise<LibraryGame | null> {
  return call("library_update", { id, patch }, null);
}
export function libraryRemove(id: string): Promise<LibraryGame | null> {
  return call("library_remove", { id }, null);
}
export function libraryReorder(ids: string[]): Promise<void> {
  return call("library_reorder", { ids }, undefined);
}
/** A light haptic tick for a step under the finger. */
export function hapticTick(): void {
  void call("haptic_tick", {}, undefined);
}
export function libraryRestore(game: LibraryGame, index: number): Promise<void> {
  return call("library_restore", { game, index }, undefined);
}
export function libraryRecords(): Promise<PlayRecord[]> {
  return call("library_records", {}, []);
}
export function libraryReimport(recordId: string, folder: string, exe: string, codepage: Codepage): Promise<LibraryGame | null> {
  return call("library_reimport", { recordId, folder, exe, codepage }, null);
}
export function libraryDeleteRecord(id: string): Promise<void> {
  return call("library_delete_record", { id }, undefined);
}
/** Sends a line to the running script, as Enter does. */
export function scriptInput(line: string): Promise<void> {
  return call("script_input", { line }, undefined);
}
export async function startNativeGame(id: string, main: string, exe?: string): Promise<void> {
  const setup = loadGameSetup(id, 932);
  const file = exe ?? main;
  const options = setup.nativeLaunch?.[file];
  return call("start_game", {
    id, exe,
    launchArguments: setup.launchArguments?.[file],
    workingDirectory: options?.workingDirectory || undefined,
    localeEmulator: options?.localeEmulator || (options?.useGlobalLocale ? await globalLocaleEmulator() : undefined),
    localeProfile: options?.localeProfile || undefined,
  }, undefined);
}

export function startGame(id: string, exe?: string): Promise<void> {
  const launchArguments = exe ? undefined : loadGameSetup(id, 932).launchArguments;
  return call("start_game", { id, filter: gameFilter(id), playback: { ...playback(id, exe), launchArguments } }, undefined);
}
/** Pause or resume the running game, e.g. while the pause menu or report page is open. */
export function pauseGame(paused: boolean): Promise<void> {
  return call("pause_game", { paused }, undefined);
}
/** Captures a live read-only report snapshot from the currently running session, if any. */
export function liveReportSummary(): Promise<RunSummary | null> {
  return call("live_report_summary", {}, null);
}
/** Asks the running game to close, or with `force` ends it at once. */
export function stopGame(force = false): Promise<void> {
  return call("stop_game", { force }, undefined);
}
/** Opens drive C: of the Wine prefix, where games' other saved data is. */
export function revealDrive(): Promise<void> {
  return call("reveal_drive", {}, undefined);
}
/** Imports a `.reg` file or executes a registry restore `.bat`/`.cmd` script for a game. */
export function importRegistry(id: string, path: string, discs: string[]): Promise<RegistryImportResult | null> {
  return call("import_registry", { id, path, discs }, null);
}
/** How far the installation of a component is; `total` is null when the server does not say. */
export type InstallStep = { stage: "download"; bytes: number; total: number | null } | { stage: "install" };
/** Whether an archive component, so not a DLL one, is ready to use. */
export function runtimeComponentInstalled(id: string): Promise<boolean> {
  return call("runtime_component_installed", { id }, true);
}
/** Downloads and installs a runtime component. DLLs go into the shared drive C:. */
export function installRuntimeComponent(id: string, onStep: (step: InstallStep) => void): Promise<string[]> {
  const progress = new Channel<InstallStep>();
  progress.onmessage = onStep;
  return invokeHost("install_runtime_component", { id, progress });
}
/** Stops the download that runs, which then fails with `cancelled`. */
export function cancelRuntimeComponent(): Promise<void> {
  return call("cancel_runtime_component", {}, undefined);
}
/** Installs a runtime component from a local installer, archive or 32-bit DLL. */
export function importRuntimeComponent(id: string, path: string): Promise<string[]> {
  return call("import_runtime_component", { id, path }, []);
}
/** Removes a downloaded component. Games that need it offer to install it again. */
export function removeRuntimeComponent(id: string): Promise<void> {
  return call("remove_runtime_component", { id }, undefined);
}
/** Picks a local redistributable installer, component archive or 32-bit DLL file. */
export function pickComponentFile(): Promise<string | null> {
  return call("pick_game_file", { kind: "component" }, null);
}
export function revealPath(path: string): Promise<void> {
  return call("reveal_path", { path }, undefined);
}
