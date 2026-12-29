<script lang="ts">
  import SelectFace from "../components/SelectFace.svelte";
  import SharedLibrary from "../components/SharedLibrary.svelte";
  import LibraryGrants from "../components/LibraryGrants.svelte";
  import SubtitleSyncSetting from "../components/SubtitleSyncSetting.svelte";
  import PlaytimeSync from "../components/PlaytimeSync.svelte";
  import ActionConfirmation, { type Confirmation } from "../components/ActionConfirmation.svelte";
  import { unfold } from "../lib/transitions";
  import { onMount, tick } from "svelte";
  import Subpage from "../components/Subpage.svelte";
  import RepositoryFields from "../components/RepositoryFields.svelte";
  import SettingsSwitch from "../components/SettingsSwitch.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { formatSaveTime } from "../lib/saves.svelte";
  import { call, inTauri } from "../lib/bridge";
  import { revealControl } from "../lib/reduced-motion";
  import { pairingLink, pairingQr, scannedPairingLink } from "../lib/pairing-qr";
  import {
    newRepository, repositoryBackend, repositoryDraft, repositorySecrets,
    type RepositoryDraft, type RepositoryKind,
  } from "../lib/repository";
  import {
    clearCloudConfig,
    cloudSync,
    configureCloud,
    configureRepository,
    discoverLanPeers,
    exportCloudBundle,
    exportCloudPassphrase,
    formatPlatform,
    generateCloudPassphrase,
    hasRetryablePending,
    importCloudBundle,
    lanSync,
    incomingPairing,
    pairLanPeer,
    scanPairingQr,
    removeLanPeer,
    removeRepository,
    renameSyncDevice,
    sameCloudBackendIdentity,
    setHubAccess,
    setLanSyncEnabled,
    startLanPairing,
    stopLanPairing,
    testCloudConnection,
    testRepository,
    type AdditionalRepository,
    type CloudBackendConfig,
    type CloudConfigureInput,
    type CloudStatusView,
    type DiscoveredPeer,
    type LanStatusView,
  } from "../lib/save-sync.svelte";

  let statusView = $state<LanStatusView | null>(null);
  let cloudView = $state<CloudStatusView | null>(null);
  const liveCloudView = $derived(cloudSync.status ?? cloudView);
  const repositories = $derived(cloudSync.repositories);
  let expanded = $state(false);
  type Editor = { mode: "primary" } | { mode: "add" } | { mode: "edit"; id: string };
  let editor = $state<Editor>({ mode: "primary" });
  const primary = $derived(editor.mode === "primary");
  const editedId = $derived(editor.mode === "edit" ? editor.id : null);
  const targetFixed = $derived(editedId !== null);
  const saved = $derived(primary ? cloudView : repositories.find((entry) => entry.id === editedId)?.status ?? null);
  let loading = $state(true);
  let busy = $state(false);
  let discovering = $state(false);
  let testingCloud = $state(false);
  let error = $state("");
  let editorError = $state("");
  let editorNotice = $state("");
  let notice = $state("");

  let editingName = $state(false);
  let nameDraft = $state("");

  const canScan = $derived(device.platform === "android" || device.platform === "ios" || (!inTauri && device.phone));
  let scanHint = $state("");
  let failedPair = $state(false);
  let addingPeer = $state(false);
  let codeField = $state<HTMLInputElement>();
  let addressField = $state<HTMLInputElement>();
  let pairButton = $state<HTMLButtonElement>();
  let pasteError = $state("");
  let startup = $state<boolean>();
  let editorCard = $state<HTMLElement>();
  let service = $state<HTMLSelectElement>();
  const hubs = $derived(new Set([liveCloudView, ...repositories.map(r => r.status)]
    .flatMap(view => view?.enabled && view.backend.kind === "hub" ? [view.backend.peer] : [])));
  const room = $derived(repositories.length < 7);
  let peerAddress = $state("");
  let peerCode = $state("");
  let discovered = $state<DiscoveredPeer[]>([]);
  let scannedOnce = $state(false);

  let draft = $state<RepositoryDraft>(newRepository("none"));
  const cloudKind = $derived(draft.kind);
  const backend = $derived(repositoryBackend(draft));
  let davPass = $state("");
  let s3SecretKey = $state("");
  const unavailable = $derived.by(() => {
    if (backend.kind === "hub") {
      const peer = backend.peer;
      return peer ? !statusView?.peers.some((p) => p.deviceId === peer) : !device.windowsNative;
    }
    return cloudKind === "r2" && backend.kind === "s3" && !backend.endpoint;
  });
  let cloudEncrypt = $state(true);
  let cloudPassphrase = $state("");
  let passphraseField = $state<HTMLInputElement>();
  let passphraseError = $state(false);
  let showPassphrase = $state(false);
  let revealedPassphrase = $state<string | null>(null);
  let editingPassphrase = $state(false);
  let cloudAutoLaunch = $state(true);
  let cloudAutoExit = $state(true);
  let cloudHydrated = $state(false);

  let exportingCloud = $state(false);
  let exportProtectCode = $state("");
  let exportedBundle = $state("");
  let importingCloud = $state(false);
  let importBundleText = $state("");
  let importProtectCode = $state("");

  let pendingConfirm = $state<Confirmation | null>(null);

  const previewLink = $derived(pairingLink(peerAddress));
  const isUriInput = $derived(peerAddress.trim().startsWith("hitode-pair://"));
  const importNeedsCode = $derived(importBundleText.trim().startsWith("hitode-cloud://v2e#"));
  const sameSavedCloudBackend = $derived(sameCloudBackendIdentity(saved?.backend, backend));
  const passphraseLocked = $derived(
    Boolean(saved?.hasPassphrase && sameSavedCloudBackend && !editingPassphrase),
  );
  const canGeneratePassphrase = $derived(
    !passphraseLocked && !(sameSavedCloudBackend && saved?.knownRepoId),
  );
  const unpairedDiscovered = $derived(
    discovered.filter(
      (d) =>
        !d.paired &&
        !statusView?.peers.some(
          (p) => p.deviceId === d.deviceId || (p.lastAddr && p.lastAddr === d.addr),
        ),
    ),
  );

  function labelFor(backend: CloudBackendConfig) {
    switch (backend.kind) {
      case "none": return t("选项|关闭");
      case "directory": return backend.path;
      case "hub": return !backend.peer
        ? t("本机") : statusView?.peers.find((p) => p.deviceId === backend.peer)?.deviceName ?? t("设备未配对");
      case "smb": return [backend.server, backend.share, backend.folder].filter(Boolean).join("/");
      case "webDav": return backend.url;
      case "s3": return [backend.endpoint, backend.bucket, backend.prefix].filter(Boolean).join("/");
    }
  }

  function resetSecrets() {
    davPass = "";
    s3SecretKey = "";
    cloudPassphrase = "";
    showPassphrase = false;
    revealedPassphrase = null;
    editingPassphrase = false;
    passphraseError = false;
    closeExportCloud();
    closeImportCloud();
  }

  function pickService(kind: RepositoryKind) {
    editorError = editorNotice = "";
    resetSecrets();
    const host = device.windowsNative ? "" : statusView?.peers.find((p) => p.platform === "windows")?.deviceId;
    draft = newRepository(kind, host);
    cloudEncrypt = true;
    error = "";
    notice = "";
  }

  function hydrateCloudForm(view: CloudStatusView) {
    resetSecrets();
    draft = repositoryDraft(view.backend);
    cloudEncrypt = draft.kind === "hub" || view.encrypt;

    cloudHydrated = true;
  }

  function selectEditor(next: Editor) {
    editorError = editorNotice = "";
    editor = next;
    error = "";
    notice = "";
    if (next.mode === "add") {
      pickService(device.windowsNative || statusView?.peers.some((p) => p.platform === "windows") ? "hub" : "webDav");
    } else if (saved) {
      hydrateCloudForm(saved);
    }
  }

  async function openEditor(next: Editor, hubPeer?: string) {
    if (hubPeer !== undefined || next.mode !== editor.mode || (next.mode === "edit" && next.id !== editedId)) {
      selectEditor(next);
    }
    if (hubPeer !== undefined) {
      pickService("hub");
      draft = newRepository("hub", hubPeer);
      if (!hubPeer) void generateKey();
    }
    await tick();
    const first = editorCard?.querySelector<HTMLElement>("input:enabled, select:enabled")
      ?? editorCard?.querySelector<HTMLElement>("button:enabled");
    const control = hubPeer !== undefined ? passphraseField : next.mode === "add" ? service : first;
    const target = control ?? editorCard ?? service;
    // Keep the heading and active field together when the card fits.
    const region = editorCard && target && editorCard.contains(target) &&
      editorCard.offsetHeight < window.innerHeight * 0.75 ? editorCard : target;
    revealControl(target, region);
  }

  function addHub(peer: string) {
    void openEditor({ mode: cloudView?.enabled ? "add" : "primary" }, peer);
  }

  function buildCloudInput(): CloudConfigureInput {
    return {
      enabled: cloudKind !== "none",
      backend,
      encrypt: cloudKind === "hub" || cloudEncrypt,
      autoSyncOnLaunch: primary ? cloudAutoLaunch : !!cloudView?.autoSyncOnLaunch,
      autoSyncOnExit: primary ? cloudAutoExit : !!cloudView?.autoSyncOnExit,
      ...repositorySecrets(backend, device.windowsNative, davPass, s3SecretKey),
      passphrase: cloudPassphrase.trim() && cloudEncrypt ? cloudPassphrase : null,
      clearPassphrase: !cloudEncrypt,
    };
  }

  function setSchedule(launch: boolean, exit: boolean) {
    const view = cloudView;
    if (!view?.enabled) {
      cloudAutoLaunch = launch;
      cloudAutoExit = exit;
      return;
    }
    void run(async () => {
      await configureCloud({ enabled: true, backend: view.backend, encrypt: view.encrypt,
        autoSyncOnLaunch: launch, autoSyncOnExit: exit });
    });
  }

  async function testSaved(id: string | null) {
    if (busy || testingCloud) return;
    testingCloud = true;
    try {
      if (id) await testRepository(id, null);
      else await testCloudConnection();
      cloudSync.recordTest(id, null);
    } catch (e) {
      cloudSync.recordTest(id, String(e));
    } finally {
      testingCloud = false;
    }
  }

  function confirmRemoveRepository(entry: AdditionalRepository) {
    pendingConfirm = {
      text: t("移除附加仓库「{0}」？仅清除本机配置和凭据，保留仓库中的存档。", labelFor(entry.status.backend)),
      label: t("移除"),
      act: () => run(async () => {
        await removeRepository(entry.id);
        cloudSync.notifyConfigChanged();
        selectEditor({ mode: "primary" });
        void cloudSync.probe(true);
      }, t("已移除附加仓库")),
    };
  }

  async function refresh() {
    error = "";
    try {
      const [lan, cloud] = await Promise.all([lanSync.refresh(), cloudSync.refresh()]);
      statusView = lan;
      cloudView = cloud;
      cloudAutoLaunch = cloud.autoSyncOnLaunch;
      cloudAutoExit = cloud.autoSyncOnExit;
      if (!cloudHydrated) hydrateCloudForm(cloud);
      if (editor.mode === "edit" && !saved) selectEditor({ mode: "primary" });
    } catch (e) {
      error = String(e);
    } finally {
      loading = false;
    }
  }

  async function refreshCloudHealth() {
    if (!cloudView?.enabled || cloudSync.probing || busy) return;
    error = "";
    notice = "";
    const res = await cloudSync.probe(true);
    if (res?.status === "connected" && cloudSync.pending.length > 0) {
      await cloudSync.retryPending(false);
    }
    await refresh();
  }

  async function retryAllPending() {
    if (busy || cloudSync.retrying) return;
    error = "";
    notice = "";
    const res = await cloudSync.retryPending(true);
    if (res && res.synced > 0 && res.remaining.length === 0) {
      notice = t("已同步到存档仓库");
    } else if (res?.health.error) {
      error = res.health.error;
    }
  }

  async function refreshLanPresence() {
    if (!statusView?.enabled || statusView.peers.length === 0 || lanSync.probing || busy) return;
    error = "";
    await lanSync.probe(true);
    if (lanSync.status) statusView = lanSync.status;
  }

  const qrUri = $derived(device.platform === "macos" || device.windowsNative ? statusView?.pairing?.uri : null);
  const expiresAt = $derived(statusView?.pairing?.expiresAt);

  // A desktop pairing window can close early on a successful handshake or
  // lockout. Refresh only LAN status while it is open. Keep the original
  // deadline independent of the connection and of any in-flight refresh.
  $effect(() => {
    if (!expiresAt) return;
    const desktop = device.windowsNative || device.platform === "macos";
    let active = true;
    let polling = false;
    const poll = desktop ? setInterval(async () => {
      if (busy || polling || document.hidden) return;
      polling = true;
      try {
        const lan = await lanSync.refresh();
        if (active && !busy && !lan.pairing) statusView = lan;
      } catch {
        // The local expiry timer still applies when the host is unavailable.
      } finally {
        polling = false;
      }
    }, 2000) : undefined;
    const waitMs = desktop ? Math.max(0, expiresAt - Date.now()) : Math.max(250, expiresAt - Date.now() + 250);
    const timer = setTimeout(() => {
      if (desktop && statusView) statusView.pairing = null;
      void refresh();
    }, waitMs);
    return () => {
      active = false;
      clearInterval(poll);
      clearTimeout(timer);
    };
  });

  function focusPeers(node: HTMLElement) {
    if (nav.visit.shareGame) void tick().then(() =>
      revealControl(node.querySelector<HTMLElement>("input[type=search]") ?? node.querySelector<HTMLElement>("h2")));
  }

  onMount(() => {
    if (device.windowsNative) {
      void call("windows_companion", {}, { startup: false }).then(prefs => {
        startup = prefs.startup;
      }).catch(() => { startup = false; });
    }
    void refresh().then(() => {
      if (cloudSync.enabled) void cloudSync.probe(false);
      if (lanSync.enabled && lanSync.peerCount > 0) {
        void lanSync.probe(true).then(() => {
          if (lanSync.status) statusView = lanSync.status;
        });
      }
    });
    const onVisible = () => {
      if (document.visibilityState === "visible") void refresh();
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => document.removeEventListener("visibilitychange", onVisible);
  });

  async function run(work: () => Promise<void>, okMsg?: string, inEditor = false) {
    if (busy) return;
    editorError = editorNotice = "";
    busy = true;
    error = "";
    notice = "";
    try {
      await work();
      await refresh();
      if (okMsg) {
        if (inEditor) editorNotice = okMsg;
        else notice = okMsg;
      }
    } catch (e) {
      if (inEditor) editorError = String(e);
      else error = String(e);
    } finally {
      busy = false;
    }
  }

  function startRename() {
    nameDraft = statusView?.deviceName ?? "";
    editingName = true;
  }

  async function saveName() {
    const trimmed = nameDraft.trim();
    if (!trimmed) return;
    await run(async () => {
      await renameSyncDevice(trimmed);
      editingName = false;
    }, t("已更新设备名称"));
  }

  async function toggleEnabled(enabled: boolean) {
    await run(async () => {
      await setLanSyncEnabled(enabled);
      if (!enabled && device.windowsNative && statusView) statusView.pairing = null;
    });
  }

  async function openPairingCode() {
    await run(async () => {
      await startLanPairing(180);
    });
  }

  async function closePairingCode() {
    await run(async () => {
      await stopLanPairing();
      if (device.windowsNative && statusView) statusView.pairing = null;
    });
  }

  async function copyPairingUri(uri: string) {
    try {
      await navigator.clipboard.writeText(uri);
      notice = t("已复制配对链接");
    } catch {
      error = t("无法写入剪贴板，请手动复制");
    }
  }

  function showLink(uri: string) {
    if (!scannedPairingLink(uri)) return false;
    peerAddress = uri;
    peerCode = pasteError = error = notice = scanHint = "";
    failedPair = false;
    addingPeer = true;
    return true;
  }

  $effect(() => {
    if (loading || !statusView || busy || !incomingPairing.uri) return;
    const uri = incomingPairing.uri;
    incomingPairing.uri = null;
    // External apps can only prepare a confirmation, never submit a pairing.
    if (showLink(uri)) void tick().then(() => revealControl(pairButton));
  });

  async function scanCode() {
    if (busy) return;
    busy = true;
    scanHint = "";
    try {
      const result = await scanPairingQr();
      if (result.status === "cancelled") return;
      if (result.status === "denied") {
        scanHint = t("未获得相机权限，请在系统设置中开启相机权限，或使用附近发现与 8 位配对码配对。");
      } else if (result.status === "unavailable") {
        scanHint = t("当前设备没有可用相机，请使用扫描附近设备或手动输入配对码。");
        addingPeer = true;
        void scanNearby(true);
      } else if (result.status === "scanned" && showLink(result.uri)) {
        busy = false;
        await submitPair();
        if (failedPair) revealControl(pairButton);
      }
    } catch {
      scanHint = t("无法扫码，请重试或手动配对。");
    } finally {
      busy = false;
    }
  }

  async function scanNearby(quiet = false) {
    if (discovering) return;
    discovering = true;
    scannedOnce = true;
    if (!quiet) error = notice = "";
    try {
      discovered = await discoverLanPeers(1200);
      if (!quiet) await refresh();
    } catch (e) {
      if (!quiet) error = String(e);
    } finally {
      discovering = false;
    }
  }

  async function pastePairing() {
    pasteError = "";
    try {
      const parsed = pairingLink(await navigator.clipboard.readText());
      if (!parsed) {
        pasteError = t("剪贴板中没有有效的配对链接。");
        addressField?.focus();
        return;
      }
      showLink(parsed.uri);
      await tick();
      revealControl(pairButton);
    } catch {
      pasteError = t("无法读取有效文本，请手动粘贴。");
      addressField?.focus();
    }
  }

  async function pickDiscovered(peer: DiscoveredPeer) {
    pasteError = "";
    addingPeer = true;
    failedPair = false;
    peerAddress = peer.addr;
    peerCode = "";
    notice = "";
    error = "";
    await tick();
    revealControl(codeField);
  }

  async function submitPair() {
    const addr = previewLink?.uri ?? peerAddress.trim();
    const code = peerCode.trim();
    if (!addr) return;
    if (!isUriInput && !code) {
      error = t("请输入另一台设备上显示的 8 位配对码");
      return;
    }
    failedPair = false;
    await run(async () => {
      const paired = await pairLanPeer(addr, code).catch((cause) => {
        failedPair = true;
        throw cause;
      });
      addingPeer = false;
      peerAddress = "";
      peerCode = "";
      discovered = discovered.map((d) =>
        d.deviceId === paired.deviceId ? { ...d, paired: true } : d,
      );
      notice = t("已配对「{0}」", paired.deviceName);
    });
    if (!error) void lanSync.probe(true);
  }

  function confirmRemovePeer(deviceId: string, deviceName: string) {
    pendingConfirm = {
      text: t("移除已配对设备「{0}」？移除后将不再与它同步存档。", deviceName),
      label: t("移除"),
      act: () =>
        run(async () => {
          await removeLanPeer(deviceId);
          discovered = discovered.map((d) =>
            d.deviceId === deviceId ? { ...d, paired: false } : d,
          );
        }, t("已移除「{0}」", deviceName)),
    };
  }

  async function saveCloudSettings() {
    if (unavailable) return;
    if (cloudKind !== "none" && cloudEncrypt && !cloudPassphrase.trim() &&
        !(saved?.hasPassphrase && sameSavedCloudBackend)) {
      error = "";
      notice = "";
      passphraseError = true;
      await tick();
      revealControl(passphraseField);
      return;
    }
    passphraseError = false;
    const input = buildCloudInput();
    await run(async () => {
      cloudSync.notifyConfigChanged();
      if (primary) {
        const updated = await configureCloud(input);
        cloudView = updated;
        hydrateCloudForm(updated);
      } else {
        await configureRepository(editedId, input);
        selectEditor({ mode: "primary" });
      }
    }, cloudKind === "none" ? t("已关闭仓库同步") : t("已保存仓库配置"), cloudKind !== "none");
    if (error || editorError) return;
    if (liveCloudView?.enabled) {
      const res = await cloudSync.probe(true);
      if (res?.status === "connected" && hasRetryablePending(cloudSync.pending, true)) {
        await cloudSync.retryPending(true);
      }
    }
  }

  async function generateKey() {
    editorError = "";
    editorNotice = "";
    const current = draft;
    const before = cloudPassphrase;
    try {
      const generated = await generateCloudPassphrase();
      if (current !== draft || before !== cloudPassphrase || !canGeneratePassphrase) return;
      cloudPassphrase = generated;
      passphraseError = false;
      showPassphrase = true;
      revealedPassphrase = null;
      editorNotice = cloudKind === "hub" ? "" : t("已生成恢复密钥，请妥善保存");
    } catch (e) {
      editorError = String(e);
    }
  }

  async function togglePassphraseView() {
    editorError = "";
    if (cloudPassphrase.length > 0) {
      showPassphrase = !showPassphrase;
      return;
    }
    if (revealedPassphrase !== null) {
      revealedPassphrase = null;
      return;
    }
    if (!saved?.hasPassphrase || !sameSavedCloudBackend) return;
    try {
      const current = editor;
      const key = await exportCloudPassphrase(editedId);
      if (key && current === editor && sameSavedCloudBackend) {
        revealedPassphrase = key;
      }
    } catch (e) {
      editorError = String(e);
    }
  }

  async function copyPassphrase() {
    editorError = "";
    editorNotice = "";
    try {
      const text =
        cloudPassphrase.trim() ||
        revealedPassphrase ||
        (sameSavedCloudBackend && saved?.hasPassphrase ? await exportCloudPassphrase(editedId) : null);
      if (!text) return;
      await navigator.clipboard.writeText(text);
      editorNotice = t("已复制加密口令");
    } catch {
      editorError = t("无法写入剪贴板，请手动复制");
    }
  }

  function fillRandomProtectCode() {
    const buf = new Uint32Array(1);
    crypto.getRandomValues(buf);
    exportProtectCode = String((buf[0] ?? 0) % 1_000_000).padStart(6, "0");
    exportedBundle = "";
  }

  async function copyCloudBundle() {
    if (busy) return;
    error = "";
    notice = "";
    try {
      const current = editor;
      const code = exportProtectCode;
      const bundle = await exportCloudBundle(code, editedId);
      if (!exportingCloud || current !== editor || code !== exportProtectCode) return;
      exportedBundle = bundle;
      try {
        await navigator.clipboard.writeText(bundle);
        notice = exportProtectCode.trim()
          ? t("已复制加密后的存档仓库配置，请将保护码另行告知另一台设备")
          : t("已复制存档仓库配置");
      } catch {
        notice = t("已生成存档仓库配置，请从下方手动复制");
      }
    } catch (e) {
      error = String(e);
    }
  }

  function closeExportCloud() {
    exportingCloud = false;
    exportProtectCode = "";
    exportedBundle = "";
  }

  function closeImportCloud() {
    importingCloud = false;
    importBundleText = "";
    importProtectCode = "";
  }

  async function submitImportCloud(additional = false) {
    const raw = importBundleText.trim();
    if (!raw) return;
    await run(async () => {
      cloudSync.notifyConfigChanged();
      const updated = await importCloudBundle(raw, importProtectCode, additional);
      editor = { mode: "primary" };
      cloudView = updated;
      hydrateCloudForm(updated);
    }, t("已导入存档仓库配置"));
    if (liveCloudView?.enabled) {
      const res = await cloudSync.probe(true);
      if (res?.status === "connected" && hasRetryablePending(cloudSync.pending, true)) {
        await cloudSync.retryPending(true);
      }
    }
  }

  async function testCloud() {
    if (testingCloud || busy || unavailable || cloudKind === "none") return;
    testingCloud = true;
    editorError = "";
    editorNotice = "";
    try {
      const res = primary
        ? await testCloudConnection(buildCloudInput())
        : await testRepository(editedId, buildCloudInput());
      if (!res.repoExisted) {
        editorNotice = t("连接成功 · 尚未初始化同步仓库（保存后首次同步将创建）");
      } else if (res.repoEncrypted) {
        editorNotice = t("连接成功 · 端到端加密仓库（{0} 台设备）", res.deviceCount);
      } else {
        editorNotice = t("连接成功 · 未加密仓库（{0} 台设备）", res.deviceCount);
      }
    } catch (e) {
      editorError = String(e);
    } finally {
      testingCloud = false;
    }
  }

  function confirmClearCloud() {
    pendingConfirm = {
      text: repositories[0] ? t("移除主仓库并将「{0}」设为主仓库？仓库中的存档将保留。", labelFor(repositories[0].status.backend)) : t("清除本机的仓库配置和凭据？仓库中的存档将保留。"),
      label: t("清除"),
      act: async () => {
        await run(async () => {
          const cleared = await clearCloudConfig();
          cloudView = cleared;
          hydrateCloudForm(cleared);
          cloudSync.notifyConfigChanged();
        }, repositories.length ? t("已更换主仓库") : t("已清除仓库配置"));
        if (!error && cloudView?.enabled) void cloudSync.probe(true);
      },
    };
  }
</script>

<Subpage title={t("存档与同步")} grouped>
  {#if error && !addingPeer}
    <p class="alert" role="alert">{error}</p>
  {/if}
  {#if notice}
    <p class="status" role="status">{notice}</p>
  {/if}

  {#if pendingConfirm}
    <ActionConfirmation request={pendingConfirm} {busy} onclose={() => (pendingConfirm = null)} />
  {/if}

  {#if loading}
    <p class="empty">{t("正在读取同步设置…")}</p>
  {:else if statusView}
    <div class="section-stack">
      <section class="sec" aria-labelledby="sync-self">
        <h2 id="sync-self">{t("本机")}</h2>
        <div class="row">
          {#if editingName}
            <div class="inline-form">
              <input
                class="field"
                type="text"
                maxlength="64"
                placeholder={t("设备名称")}
                bind:value={nameDraft}
                onkeydown={(e) => {
                  if (e.isComposing) return;
                  if (e.key === "Enter") void saveName();
                  if (e.key === "Escape") editingName = false;
                }}
              />
              <button class="primary" disabled={busy || !nameDraft.trim()} onclick={() => void saveName()}>
                {t("保存")}
              </button>
              <button class="quiet" disabled={busy} onclick={() => (editingName = false)}>
                {t("取消")}
              </button>
            </div>
          {:else}
            <span class="t two">
              <span>{statusView.deviceName}</span>
              <span class="meta">
                {formatPlatform(statusView.platform)} · {t("指纹")} <span class="mono">{statusView.fingerprint}</span>
              </span>
            </span>
            <button class="quiet" disabled={busy} onclick={startRename}>{t("改名")}</button>
          {/if}
        </div>
        <PlaytimeSync />
        <SubtitleSyncSetting />
        <p class="meta">{t("只与已配对的设备和配置的存档仓库同步。不会自动上传到 NextMoe。")}</p>
      </section>

      <section class="sec" aria-labelledby="sync-peers" use:focusPeers>
        <div class="sec-head">
          <h2 id="sync-peers" tabindex="-1">{t("已配对设备")}</h2>
          {#if statusView.enabled && statusView.peers.length > 0}
            <button
              class="quiet"
              type="button"
              disabled={lanSync.probing || busy}
              onclick={() => void refreshLanPresence()}
            >
              {lanSync.probing ? t("检测中…") : t("刷新")}
            </button>
          {/if}
        </div>
        {#if statusView.peers.length === 0}
          <p class="empty">{t("暂无已配对设备")}</p>
        {:else}
          {#if device.windowsNative}
            {#if !hubs.has("")}
              <div class="pair-card">
                <span class="meta">{t("保存仓库配置后，把口令交给已授权的设备。")}</span>
                {#if room}
                  <button class="secondary" disabled={busy || testingCloud} onclick={() => addHub("")}>{t("启用本机作为存档仓库")}</button>
                {:else}
                  <span class="meta">{t("仓库已满，请先移除一个仓库。")}</span>
                {/if}
              </div>
            {:else if startup === false}
              <p class="hint">{t("其他设备同步时需保持 Hitode 运行。可在「设置 → 后台运行与存档追踪」中开启登录时启动。")}</p>
            {/if}
          {/if}
          {#each statusView.peers as peer (peer.deviceId)}
            {@const online = lanSync.isOnline(peer.deviceId)}
            <div class="row" transition:unfold>
              <span class="t two">
                <span class="peer-title">
                  <span class="status-dot" class:ok={online} class:muted={!online} aria-hidden="true"></span>
                  <span>{peer.deviceName}</span>
                </span>
                <span class="meta">
                  {formatPlatform(peer.platform)} · <span class="mono">{peer.fingerprint}</span>
                  {#if online}
                    · {t("在线")}
                  {:else if peer.lastSeenAt}
                    · {t("最近连接 {0}", formatSaveTime(peer.lastSeenAt))}
                  {:else if lanSync.probed}
                    · {t("离线")}
                  {/if}
                </span>
              </span>
              <button
                class="quiet"
                disabled={busy}
                onclick={() => confirmRemovePeer(peer.deviceId, peer.deviceName)}
              >
                {t("移除")}
              </button>
            </div>
            {#if device.windowsNative}
              <div class="row compact">
                <span class="t two">
                  <span>{t("允许读写本机存档仓库")}</span>
                  <span class="meta">{t("此授权允许访问整个加密存档仓库，不会共享游戏文件。")}</span>
                </span>
                <SettingsSwitch
                  touch={device.touch}
                  label={t("允许「{0}」读写本机存档仓库", peer.deviceName)}
                  checked={statusView.hubPeers.includes(peer.deviceId)}
                  onchange={(enabled) => void run(() => setHubAccess(peer.deviceId, enabled))}
                />
              </div>
            {/if}
            {#if device.windowsNative && peer.platform !== "windows"}
              <LibraryGrants peer={peer.deviceId} name={peer.deviceName} initial={nav.visit.shareGame} />
            {:else if !device.windowsNative && peer.platform === "windows"}
              {#if online && lanSync.presence[peer.deviceId]?.hubAvailable && !hubs.has(peer.deviceId)}
                {#if room}
                  <button class="quiet" disabled={busy || testingCloud} onclick={() => addHub(peer.deviceId)}>
                    {t("添加为存档仓库…")}
                  </button>
                {:else}
                  <p class="hint">{t("仓库已满，请先移除一个仓库。")}</p>
                {/if}
              {/if}
              <SharedLibrary peer={peer.deviceId} name={peer.deviceName} />
            {/if}
          {/each}
        {/if}
      </section>
    </div>
    <div class="section-stack">
      <section class="sec" aria-labelledby="sync-lan">
        <h2 id="sync-lan">{t("局域网同步")}</h2>
        <div class="row">
          <span class="t">{t("启用局域网同步")}</span>
          <SettingsSwitch
            touch={device.touch}
            label={t("启用局域网同步")}
            checked={statusView.enabled}
            onchange={(v) => void toggleEnabled(v)}
          />
        </div>
        <p class="meta">{t("启用后，附近设备可在配对前发现本机。共享游戏需要单独授权。")}</p>

        <div class="toolbar">
          {#if canScan}
            <button class="primary scan-qr" disabled={busy} onclick={scanCode}>
              <svg aria-hidden="true" width="20" height="20" viewBox="0 0 24 24" fill="none"
                stroke="currentColor" stroke-width="2" stroke-linejoin="round">
                <path d="M3 7h4l2-3h6l2 3h4v13H3z" />
                <circle cx="12" cy="13" r="4" />
              </svg>
              {t("扫码配对")}
            </button>
          {/if}
          {#if statusView.pairing}
            <button class="quiet" disabled={busy} onclick={() => void closePairingCode()}>
              {t("停止配对")}
            </button>
          {:else}
            <button class={canScan ? "quiet" : "primary"} disabled={busy} onclick={() => void openPairingCode()}>
              {t("显示配对码")}
            </button>
          {/if}
          <button
            class="quiet"
            disabled={busy}
            onclick={() => {
              addingPeer = !addingPeer;
              pasteError = "";
              failedPair = false;
              if (addingPeer) {
                if (!scannedOnce && !discovered.length) void scanNearby(true);
                void tick().then(() => revealControl(addressField));
              }
              error = "";
            }}
          >
            {addingPeer ? t("收起") : t("添加设备…")}
          </button>
          <button class="quiet" disabled={discovering || busy} onclick={() => void scanNearby()}>
            {discovering ? t("正在扫描…") : t("扫描附近设备")}
          </button>
        </div>

        {#if scanHint}<p class="alert" role="alert">{scanHint}</p>{/if}
        {#if statusView.pairing}
          <div class="pair-card">
            <div class="pair-head">
              <span class="pair-title">{t("在另一台设备上输入此配对码")}</span>
              <span class="meta">{t("3 分钟内有效")}</span>
            </div>
            {#if qrUri}
              {#key qrUri}
                {#await pairingQr(qrUri) then image}
                  {#if image}
                    <figure class="pair-qr">
                      <img src={image} alt={t("局域网配对二维码")} draggable="false" />
                      <figcaption class="meta">{t("在另一台设备的「存档与同步」中点「扫码配对」，或用系统相机扫码打开。")}</figcaption>
                    </figure>
                  {/if}
                {:catch}
                  <!-- The pairing code and copy action remain available. -->
                {/await}
              {/key}
            {/if}
            <div class="pair-code mono">{statusView.pairing.code}</div>
            {#if statusView.pairing.addresses.length > 0}
              <div class="pair-addrs">
                <span class="meta">{t("本机地址")}</span>
                {#each statusView.pairing.addresses as addr (addr)}
                  <span class="addr-pill mono">{addr}</span>
                {/each}
              </div>
            {/if}
            <div class="pair-acts">
              {#if statusView.pairing.uri}
                <button
                  class="quiet"
                  onclick={() => void copyPairingUri(statusView!.pairing!.uri!)}
                >
                  {t("复制配对链接")}
                </button>
              {/if}
              <button class="quiet" disabled={busy} onclick={() => void closePairingCode()}>
                {t("停止配对")}
              </button>
            </div>
          </div>
        {/if}

        {#if addingPeer}
          <div class="pair-card">
            <div class="pair-head">
              <div class="pair-title">{t("配对局域网设备")}</div>
              <button class="quiet" disabled={busy} onclick={pastePairing}>{t("粘贴配对链接")}</button>
            </div>
            {#if error}
              <p class="alert" role="alert">
                {#if failedPair}{t("配对失败，请确认两台设备在同一局域网内，且配对码仍然有效。")}<br />{/if}
                {error}
              </p>
            {/if}
            {#if pasteError}<p class="alert" role="alert">{pasteError}</p>
            {:else if previewLink}
              <div class="meta link-preview" role="status">
                {t("配对链接已就绪 · {0}", previewLink.address)}
                <div>{t("指纹")} · <span class="mono">{previewLink.fingerprint}</span></div>
              </div>
            {/if}
            <div class="form-stack">
              <label class="form-row">
                <span class="meta">{t("设备地址或配对链接")}</span>
                <input
                  class="field"
                  type="text"
                  placeholder="192.168.1.10:54321 / hitode-pair://v2?..."
                  autocomplete="off" autocapitalize="off" spellcheck="false"
                  bind:this={addressField} oninput={() => { pasteError = ""; failedPair = false; }}
                  bind:value={peerAddress}
                />
              </label>
              {#if !isUriInput}
                <label class="form-row">
                  <span class="meta">{t("8 位配对码")}</span>
                  <input
                    class="field mono"
                    type="text"
                    placeholder={t("不区分大小写")}
                    bind:this={codeField} autocomplete="one-time-code" spellcheck="false"
                    bind:value={peerCode}
                    onkeydown={(e) => {
                      if (e.key === "Enter") void submitPair();
                    }}
                  />
                </label>
              {/if}
            </div>
            <div class="pair-acts">
              <button
                class="primary"
                bind:this={pairButton}
                disabled={busy || !peerAddress.trim() || (!isUriInput && !peerCode.trim())}
                onclick={() => void submitPair()}
              >
                {failedPair ? t("重试") : t("配对")}
              </button>
              <button class="quiet" disabled={busy} onclick={() => {
                addingPeer = failedPair = false;
                peerAddress = peerCode = pasteError = error = "";
              }}>
                {t("取消")}
              </button>
            </div>
          </div>
        {/if}

        {#if unpairedDiscovered.length > 0}
          <div class="sub-sec">
            <h3>{t("附近未配对设备")}</h3>
            {#each unpairedDiscovered as peer (peer.deviceId)}
              <div class="row" transition:unfold>
                <span class="t two">
                  <span>{peer.deviceName}</span>
                  <span class="meta">
                    {formatPlatform(peer.platform)} · <span class="mono">{peer.addr}</span>
                    {#if peer.fingerprint} · <span class="mono">{peer.fingerprint}</span>{/if}
                  </span>
                </span>
                <button class="quiet" onclick={() => pickDiscovered(peer)}>
                  {t("配对")}
                </button>
              </div>
            {/each}
          </div>
        {:else if scannedOnce && !discovering}
          <p class="hint">
            {t("未发现附近设备，可手动输入地址配对")}
          </p>
        {/if}
      </section>

      <section class="sec" aria-labelledby="sync-cloud">
        <div class="sec-head">
          <div class="sec-title-group">
            <h2 id="sync-cloud">{t("存档仓库")}</h2>
            {#if cloudView?.enabled && cloudSync.health !== "unknown" && cloudSync.health !== "disabled"}
              <span
                class="health-badge"
                class:ok={cloudSync.health === "connected"}
                class:warn={cloudSync.health === "degraded" || (cloudSync.health === "offline" && cloudSync.pending.length > 0)}
                class:danger={cloudSync.health === "auth_error"}
                title={cloudSync.lastError ?? undefined}
              >
                <span
                  class="status-dot"
                  class:ok={cloudSync.health === "connected"}
                  class:warn={cloudSync.health === "degraded" || (cloudSync.health === "offline" && cloudSync.pending.length > 0)}
                  class:danger={cloudSync.health === "auth_error"}
                  class:muted={cloudSync.health === "checking" || (cloudSync.health === "offline" && cloudSync.pending.length === 0)}
                  aria-hidden="true"
                ></span>
                <span>
                  {#if cloudSync.health === "checking"}
                    {t("检测中…")}
                  {:else if cloudSync.health === "connected"}
                    {t("已连接")}
                  {:else if cloudSync.health === "degraded"}
                    {t("部分仓库离线")}
                  {:else if cloudSync.health === "auth_error"}
                    {t("凭据异常")}
                  {:else}
                    {t("离线")}
                  {/if}
                </span>
              </span>
            {/if}
          </div>
          {#if cloudView?.enabled}
            <button
              class="quiet"
              type="button"
              disabled={cloudSync.probing || busy}
              onclick={() => void refreshCloudHealth()}
            >
              {cloudSync.probing ? t("检测中…") : t("刷新")}
            </button>
          {/if}
        </div>
        {#if liveCloudView?.enabled && cloudSync.pending.length > 0}
          {@const hasDangerPending = cloudSync.pending.some((p) => p.reason === "auth" || p.reason === "conflict")}
          {@const canRetryNow = hasRetryablePending(cloudSync.pending, true)}
          {@const firstConflict = cloudSync.pending.find((p) => p.reason === "conflict")}
          <div class="row pending-row" transition:unfold>
            <button class="quiet pending-label" aria-expanded={expanded} onclick={() => expanded = !expanded}>
              <span aria-hidden="true">{expanded ? "▾" : "▸"}</span>
              <span class="status-dot" class:danger={hasDangerPending} class:warn={!hasDangerPending} aria-hidden="true"></span>
              <span>{t("{0} 项待上传", cloudSync.pending.length)}</span>
            </button>
            {#if canRetryNow}
              <button
                class="quiet"
                disabled={busy || cloudSync.retrying}
                onclick={() => void retryAllPending()}
              >
                {cloudSync.retrying ? t("正在上传存档…") : t("立即上传")}
              </button>
            {:else if firstConflict}
              <button
                class="quiet"
                disabled={busy}
                onclick={() => nav.go({ name: "game-saves", gameId: firstConflict.gameId })}
              >
                {t("处理")}
              </button>
            {/if}
          </div>
          {#if expanded}
            {#each cloudSync.pending as item (item.gameId)}
              <div class="row repository-row">
                <span class="t two">
                  <span>{library.get(item.gameId)?.title ?? item.gameId}</span>
                  <span class="meta">{item.reason === "conflict" ? t("有同步冲突") : item.reason === "auth" ? t("凭据异常") : item.reason === "offline" ? t("离线") : t("上传失败")}</span>
                  {#if item.lastError}<span class="alert location">{item.lastError}</span>{/if}
                </span>
                {#if item.reason !== "conflict"}
                  <button class="quiet" disabled={busy || cloudSync.retrying} onclick={() => void cloudSync.retryPending(true, item.gameId)}>{t("重试")}</button>
                {/if}
                <button class="quiet" onclick={() => nav.go({ name: "game-saves", gameId: item.gameId })}>{t("管理存档")}</button>
              </div>
            {/each}
          {/if}
        {/if}
        {#snippet health(id: string | null)}
          {@const probe = cloudSync.probes.find((row) => row.id === id)}
          <span class="meta">
            <span class="status-dot" class:ok={probe?.status === "connected"} class:danger={probe?.status === "auth_error"} class:warn={probe?.status === "offline"} aria-hidden="true"></span>
            {probe?.status === "connected" ? t("已连接") : probe?.status === "auth_error" ? t("凭据异常") : probe ? t("离线") : cloudSync.probing ? t("检测中…") : t("未检测")}
          </span>
          {#if probe?.error}<span class="alert location">{probe.error}</span>{/if}
        {/snippet}
        {#snippet testButton(id: string | null)}
          <button class="quiet" disabled={busy || testingCloud || cloudSync.probing} onclick={() => void testSaved(id)}>{t("测试连接")}</button>
        {/snippet}
        {#if cloudView?.enabled}
          <div class="row repository-row">
            <span class="t two">
              <span>{t("主仓库")}</span>
              <span class="meta location">{labelFor(cloudView.backend)}</span>
              {@render health(null)}
              {#if liveCloudView?.lastSyncedAt}
                <span class="meta">{t("最近同步 {0}", formatSaveTime(liveCloudView.lastSyncedAt))}</span>
              {/if}
            </span>
            {@render testButton(null)}
            <button class="quiet" disabled={busy || testingCloud} onclick={() => openEditor({ mode: "primary" })}>{t("编辑")}</button>
          </div>
          {#each repositories as entry (entry.id)}
            <div class="row repository-row">
              <span class="t two">
                <span>{t("附加仓库")}</span>
                <span class="meta location">{labelFor(entry.status.backend)}</span>
                {@render health(entry.id)}
                {#if entry.error}
                  <span class="alert location">{entry.error}</span>
                {:else if entry.status.lastSyncedAt}
                  <span class="meta">{t("最近同步 {0}", formatSaveTime(entry.status.lastSyncedAt))}</span>
                {/if}
              </span>
              {@render testButton(entry.id)}
              {#if editedId !== entry.id}
                <button class="quiet" disabled={busy || testingCloud} onclick={() => openEditor({ mode: "edit", id: entry.id })}>{t("编辑")}</button>
              {/if}
              <button class="quiet" disabled={busy || testingCloud} onclick={() => confirmRemoveRepository(entry)}>{t("移除")}</button>
            </div>
          {/each}
          {#if primary && repositories.length < 7}
            <div class="toolbar">
              <button class="quiet" disabled={busy || testingCloud} onclick={() => openEditor({ mode: "add" })}>{t("添加存档仓库")}</button>
            </div>
          {/if}
        {/if}

        {#if cloudView?.enabled || cloudKind !== "none"}
          <div class="row compact">
            <span class="t">{t("启动游戏前检查所有仓库")}</span>
            <SettingsSwitch
              touch={device.touch}
              label={t("启动游戏前检查所有仓库")}
              checked={cloudAutoLaunch}
              onchange={(v) => setSchedule(v, cloudAutoExit)}
            />
          </div>
          <div class="row compact last">
            <span class="t">{t("退出游戏后同步到所有仓库")}</span>
            <SettingsSwitch
              touch={device.touch}
              label={t("退出游戏后同步到所有仓库")}
              checked={cloudAutoExit}
              onchange={(v) => setSchedule(cloudAutoLaunch, v)}
            />
          </div>
        {/if}

        <div class="row cloud-service">
          <span class="t">{primary ? t("主仓库") : editor.mode === "add" ? t("添加存档仓库") : t("附加仓库")}</span>
          <SelectFace>
            <select bind:this={service} class="field" aria-label={t("仓库类型")} value={cloudKind}
              disabled={targetFixed || testingCloud || busy} onchange={(e) => pickService(e.currentTarget.value as RepositoryKind)}>
              {#if primary && !repositories.length}<option value="none">{t("选项|关闭")}</option>{/if}
              <option value="hub">{t("Hitode 托管设备")}</option>
              <option value="smb">SMB / NAS</option>
              <option value="webDav">WebDAV</option>
              <option value="r2">Cloudflare R2</option>
              <option value="s3">{t("S3 兼容")}</option>
              <option value="directory">{t("本地文件夹")}</option>
            </select>
          </SelectFace>
        </div>
        {#if !primary}
          <p class="meta">{t("附加仓库会同步所有允许的存档和已选附加内容，沿用主仓库的自动同步设置。各仓库可使用不同口令。")}</p>
          <button class="quiet" disabled={busy || testingCloud} onclick={() => openEditor({ mode: "primary" })}>{t("取消")}</button>
        {/if}
        {#if saved?.plaintextCredentials && (saved.hasPassword || saved.hasSecretKey || saved.hasPassphrase)}
          <p class="alert">{t("本机凭据当前以明文保存在应用私有目录中。")}</p>
        {/if}
        <div class="toolbar">
          {#if saved?.enabled && (saved.backend.kind === "webDav" || saved.backend.kind === "s3")}
            <button
              class="quiet"
              disabled={busy}
              onclick={() => {
                exportingCloud = !exportingCloud;
                if (exportingCloud) closeImportCloud();
                else closeExportCloud();
                error = "";
              }}
            >
              {exportingCloud ? t("收起") : t("导出配置…")}
            </button>
          {/if}
          <button
            class="quiet"
            disabled={busy || testingCloud}
            onclick={() => {
              importingCloud = !importingCloud;
              if (importingCloud) closeExportCloud();
              else closeImportCloud();
              error = "";
            }}
          >
            {importingCloud ? t("收起") : t("导入配置…")}
          </button>
        </div>

        {#if exportingCloud}
          <div class="pair-card">
            <div class="pair-title">{t("导出存档仓库配置")}</div>
            <div class="form-row">
              <span class="meta">{t("传输保护码（可选）")}</span>
              <div class="inline-form">
                <input
                  class="field mono"
                  type="text"
                  placeholder={t("经聊天软件发送时建议填写")}
                  bind:value={exportProtectCode}
                  oninput={() => (exportedBundle = "")}
                />
                <button class="quiet" type="button" onclick={fillRandomProtectCode}>
                  {t("随机 6 位码")}
                </button>
              </div>
            </div>
            {#if exportedBundle}
              <textarea
                class="field mono bundle-box"
                rows="3"
                readonly
                value={exportedBundle}
                onclick={(e) => (e.currentTarget as HTMLTextAreaElement).select()}
              ></textarea>
            {/if}
            <div class="pair-acts">
              <button class="primary" disabled={busy} onclick={() => void copyCloudBundle()}>
                {t("复制配置")}
              </button>
              <button class="quiet" disabled={busy} onclick={closeExportCloud}>
                {t("关闭")}
              </button>
            </div>
          </div>
        {/if}

        {#if importingCloud}
          <div class="pair-card">
            <div class="pair-title">{t("导入存档仓库配置")}</div>
            <div class="form-stack">
              <label class="form-row">
                <span class="meta">{t("配置内容")}</span>
                <textarea
                  class="field mono bundle-box"
                  rows="3"
                  placeholder="hitode-cloud://..."
                  bind:value={importBundleText}
                ></textarea>
              </label>
              {#if importNeedsCode}
                <label class="form-row">
                  <span class="meta">{t("传输保护码")}</span>
                  <input
                    class="field mono"
                    type="text"
                    placeholder={t("输入导出时设置的保护码")}
                    bind:value={importProtectCode}
                    onkeydown={(e) => {
                      if (e.key === "Enter") void submitImportCloud();
                    }}
                  />
                </label>
              {/if}
            </div>
            <div class="pair-acts">
              <button
                class="primary"
                disabled={busy || !importBundleText.trim() || (importNeedsCode && !importProtectCode.trim())}
                onclick={() => void submitImportCloud()}
              >
                {cloudView?.enabled ? t("替换主仓库") : t("导入并保存")}
              </button>
              {#if cloudView?.enabled && repositories.length < 7}
                <button class="quiet" disabled={busy || !importBundleText.trim() || (importNeedsCode && !importProtectCode.trim())}
                  onclick={() => void submitImportCloud(true)}>{t("导入为附加仓库")}</button>
              {/if}
              <button class="quiet" disabled={busy} onclick={closeImportCloud}>
                {t("取消")}
              </button>
            </div>
          </div>
        {/if}

        {#if cloudKind !== "none"}
          <div class="pair-card" bind:this={editorCard} tabindex="-1" role="group" aria-labelledby="repository-editor">
            <h3 class="editor-title" id="repository-editor">
              {saved?.enabled ? t("正在编辑：{0} — {1}", primary ? t("主仓库") : t("附加仓库"), labelFor(saved.backend)) : t("正在添加新的存档仓库")}
            </h3>
            <RepositoryFields
              bind:draft bind:password={davPass} bind:secret={s3SecretKey}
              saved={sameSavedCloudBackend ? saved : null}
              peers={statusView.peers}
              fixed={targetFixed}
              busy={busy || testingCloud}
              onerror={(message) => (editorError = message)}
            />
            <div class="row compact">
              {#if cloudEncrypt}
                <span class="t two">
                  <span>{t("端到端加密")}</span>
                  <span class="meta">{t("忘记口令将无法恢复仓库中的存档")}</span>
                </span>
              {:else}
                <span class="t">{t("端到端加密")}</span>
              {/if}
              {#if cloudKind === "hub"}
                <span class="meta">{t("始终启用")}</span>
              {:else}
                <SettingsSwitch
                  touch={device.touch}
                  label={t("端到端加密")}
                  checked={cloudEncrypt}
                  onchange={(v) => { cloudEncrypt = v; passphraseError = false; }}
                />
              {/if}
            </div>

            {#if cloudEncrypt}
              {#if cloudKind === "hub" && cloudPassphrase && showPassphrase}
                <p class="hint">{t("请妥善保存口令，在其他设备上输入同一口令。")}</p>
              {/if}
              <div class="form-row">
                <div class="field-head">
                  <label class="meta" for="cloud-e2ee-passphrase">{t("加密口令")}</label>
                  <div class="field-links">
                    {#if passphraseLocked}
                      <button class="link-btn" type="button" onclick={() => void togglePassphraseView()}>
                        {revealedPassphrase ? t("隐藏") : t("查看")}
                      </button>
                      <button class="link-btn" type="button" onclick={() => void copyPassphrase()}>
                        {t("复制")}
                      </button>
                      <button
                        class="link-btn"
                        type="button"
                        onclick={() => {
                          editingPassphrase = true;
                          revealedPassphrase = null;
                          cloudPassphrase = "";
                          showPassphrase = false;
                        }}
                      >
                        {t("重新输入")}
                      </button>
                    {:else}
                      {#if canGeneratePassphrase}
                        <button class="link-btn" type="button" onclick={() => void generateKey()}>
                          {t("随机生成")}
                        </button>
                      {/if}
                      {#if cloudPassphrase.length > 0}
                        <button class="link-btn" type="button" onclick={() => void togglePassphraseView()}>
                          {showPassphrase ? t("隐藏") : t("查看")}
                        </button>
                        <button class="link-btn" type="button" onclick={() => void copyPassphrase()}>
                          {t("复制")}
                        </button>
                      {/if}
                      {#if editingPassphrase && saved?.hasPassphrase && sameSavedCloudBackend}
                        <button
                          class="link-btn"
                          type="button"
                          onclick={() => {
                            editingPassphrase = false;
                            cloudPassphrase = "";
                            showPassphrase = false;
                          }}
                        >
                          {t("取消")}
                        </button>
                      {/if}
                    {/if}
                  </div>
                </div>
                {#if passphraseLocked}
                  <div class="saved-key" class:mono={Boolean(revealedPassphrase)} class:muted={!revealedPassphrase}>
                    {revealedPassphrase ?? t("已保存")}
                  </div>
                {:else}
                  <input
                    id="cloud-e2ee-passphrase"
                    bind:this={passphraseField}
                    aria-invalid={passphraseError}
                    aria-describedby={passphraseError ? "cloud-key-error" : undefined}
                    oninput={() => (passphraseError = false)}
                    name="hitode-e2ee-passphrase"
                    class="field"
                    class:mono={showPassphrase}
                    type={showPassphrase ? "text" : "password"}
                    autocomplete="new-password"
                    placeholder={
                      sameSavedCloudBackend && saved?.knownRepoId
                        ? t("输入该仓库原有的加密口令")
                        : t("输入或随机生成加密口令")
                    }
                    bind:value={cloudPassphrase}
                  />
                  {#if passphraseError}
                    <p class="alert" id="cloud-key-error" role="alert">{t("开启端到端加密前，请输入加密口令")}</p>
                  {/if}
                {/if}
              </div>
            {/if}

            {#if editorError}<p class="alert" role="alert">{editorError}</p>{/if}
            {#if editorNotice}<p class="status" role="status">{editorNotice}</p>{/if}
            <div class="pair-acts">
              <button class="primary" disabled={busy || testingCloud || unavailable} onclick={() => void saveCloudSettings()}>
                {t("保存配置")}
              </button>
              <button class="quiet" disabled={busy || testingCloud || unavailable} onclick={() => void testCloud()}>
                {testingCloud ? t("正在测试…") : t("测试连接")}
              </button>
              {#if primary && !targetFixed && (cloudView?.enabled || cloudView?.backend.kind !== "none")}
                <button class="quiet" disabled={busy || testingCloud} onclick={confirmClearCloud}>
                  {t("清除配置")}
                </button>
              {/if}
            </div>
          </div>
        {:else if cloudView?.enabled}
          <div class="toolbar">
            <button class="primary" disabled={busy} onclick={() => void saveCloudSettings()}>
              {t("保存并关闭仓库同步")}
            </button>
          </div>
        {/if}
      </section>
    </div>
  {/if}
</Subpage>

<style>
  h2 {
    margin: 0 0 4px;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
    letter-spacing: 0.04em;
  }
  h3 {
    margin: 12px 0 4px;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
  }
  /* In a single column the stacks dissolve. Keep pairing above devices. */
  [aria-labelledby="sync-peers"] { order: 1; }
  [aria-labelledby="sync-cloud"] { order: 2; }
  .sec {
    display: flex;
    flex-direction: column;
  }
  .sec-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    margin-bottom: 4px;
  }
  .sec-head h2 {
    margin: 0;
  }
  .sec-title-group {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  .health-badge {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    font-size: 12px;
    color: var(--fg3);
    white-space: nowrap;
  }
  .health-badge.ok { color: var(--ok); }
  .health-badge.warn { color: var(--warn); }
  .health-badge.danger { color: var(--danger); }
  .status-dot {
    display: inline-block;
    width: 7px;
    height: 7px;
    border-radius: 50%;
    flex: 0 0 auto;
    background: var(--fg3);
  }
  .status-dot.ok { background: var(--ok); }
  .status-dot.warn { background: var(--warn); }
  .status-dot.danger { background: var(--danger); }
  .status-dot.muted { background: var(--fg3); opacity: 0.38; }
  .peer-title,
  .pending-label {
    display: inline-flex;
    align-items: center;
    gap: 7px;
  }
  .pending-row {
    min-height: 46px;
  }
  .row {
    min-height: var(--row-height);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    border-bottom: 1px solid var(--line);
    padding: 8px 0;
    box-sizing: border-box;
  }
  .t {
    flex: 1;
    min-width: 0;
    font-size: var(--row-size);
    color: var(--fg);
  }
  .repository-row { flex-wrap: wrap; gap: 8px; }
  .repository-row .two { flex: 1 1 12rem; overflow-wrap: anywhere; }
  .cloud-service { flex-wrap: wrap; }
  .cloud-service select { width: auto; max-width: 100%; }
  .location { overflow-wrap: anywhere; }
  .t.two {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .meta {
    font-size: 12px;
    color: var(--fg3);
  }
  .pair-acts .primary { min-height: 44px; }
  .scan-qr {
    min-height: 44px;
    display: inline-flex;
    align-items: center;
    gap: 8px;
  }
  .link-preview { overflow-wrap: anywhere; }
  .toolbar {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    padding: 12px 0 4px;
  }
  .pair-card {
    margin-top: 10px;
    padding: 14px 16px;
    border-radius: 12px;
    background: var(--pop);
    border: 1px solid var(--line);
    display: flex;
    flex-direction: column;
    gap: 12px;
  }
  .pair-card .secondary { min-height: 44px; white-space: normal; }
  .editor-title {
    margin: 0;
    font-size: var(--text-lead);
    color: var(--fg);
    overflow-wrap: anywhere;
  }
  .pair-card:focus-within { border-color: var(--accent); }
  .pair-head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
    flex-wrap: wrap;
  }
  .pair-title {
    font-size: 13.5px;
    font-weight: 500;
    color: var(--fg);
  }
  .pair-code {
    font-size: 26px;
    font-weight: 600;
    letter-spacing: 0.12em;
    color: var(--fg);
    padding: 8px 0 2px;
    user-select: all;
  }
  .pair-qr {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 16px;
    margin: 0;
  }
  .pair-qr img {
    max-width: 100%;
    height: auto;
    border-radius: 8px;
    image-rendering: pixelated;
  }
  .pair-qr figcaption {
    flex: 1 1 14em;
    line-height: 1.6;
  }
  .pair-addrs {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 6px;
  }
  .addr-pill {
    padding: 3px 8px;
    border-radius: 6px;
    background: var(--field);
    font-size: 12px;
    color: var(--fg2);
    user-select: all;
  }
  .pair-acts {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }
  .inline-form {
    flex: 1;
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .form-stack {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .form-row {
    display: flex;
    flex-direction: column;
    gap: 5px;
    min-width: 0;
  }
  .row.compact {
    min-height: 46px;
    padding: 4px 0;
  }
  .row.compact.last {
    border-bottom: none;
  }
  .field { width: 100%; }
  .inline-form .field {
    flex: 1 1 200px;
    width: auto;
  }
  .field-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
  }
  .field-links {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .link-btn {
    padding: 0;
    border: 0;
    background: none;
    color: var(--accent);
    font-size: 12px;
    cursor: pointer;
    line-height: 1.4;
  }
  .link-btn:hover {
    text-decoration: underline;
  }
  .saved-key {
    min-height: 36px;
    padding: 8px 10px;
    border-radius: 8px;
    background: var(--field);
    color: var(--fg);
    font-size: 13px;
    letter-spacing: 0.04em;
    user-select: all;
    word-break: break-all;
    box-sizing: border-box;
    display: flex;
    align-items: center;
  }
  .saved-key.muted {
    color: var(--fg3);
    letter-spacing: normal;
    user-select: none;
  }
  .bundle-box {
    height: auto;
    min-height: 68px;
    padding: 8px 10px;
    resize: vertical;
    font-size: 12px;
    line-height: 1.45;
    word-break: break-all;
  }
  .alert,
  .status {
    margin: 0;
    padding: 10px 12px;
    border-radius: 10px;
    background: var(--field);
    font-size: 13px;
  }
  .alert {
    color: var(--danger);
  }
  .status {
    color: var(--fg2);
  }
  .empty,
  .hint {
    margin: 10px 0 0;
    font-size: 13px;
    line-height: 1.5;
    color: var(--fg3);
  }
  .quiet,
  .primary {
    box-sizing: border-box;
    height: var(--action-height);
    padding: 0 var(--action-padding);
    border-radius: var(--radius-pill);
    font-size: var(--action-size);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    white-space: nowrap;
  }
</style>
