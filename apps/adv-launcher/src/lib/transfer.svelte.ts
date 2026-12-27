import { Channel } from "@tauri-apps/api/core";
import { invokeHost } from "./bridge";
import { library } from "./library.svelte";
import { isCancelled, network, networkError, type NetworkProgress } from "./network.svelte";
import { sharedActions, type SharedGame } from "./sharing";

type Added = { id: string; game: { id: string } };
type Action = "add" | "download" | "confirm" | "update" | "release";

/** Activity owns one import or download at a time. Keep it alive across page visits. */
class Transfer {
  current = $state<{ peer: string; share: string; title: string; action: Action } | null>(null);
  progress = $state<NetworkProgress | null>(null);
  problem = $state<{ peer: string; message: string } | null>(null);
  stopping = $state(false);

  cancel() {
    this.stopping = true;
    network.cancel();
  }

  async run(peer: string, item: SharedGame, action: Action) {
    const copy = network.games.find(g => g.peer === peer && g.share === item.share && g.gameId);
    const localExe = copy?.gameId ? library.get(copy.gameId)?.exe : undefined;
    if (this.current || !sharedActions(item, copy, localExe)[action]) return;
    this.current = { peer, share: item.share, title: item.title, action };
    this.problem = null;
    this.stopping = false;
    const job = this.current;
    const onProgress = (step: NetworkProgress) => {
      if (this.current === job) this.progress = step;
    };
    try {
      if (copy && action === "release") {
        await network.free(copy.id);
        return;
      }
      let id = copy?.id;
      if (!id || action === "update") {
        const progress = new Channel<NetworkProgress>();
        progress.onmessage = onProgress;
        const { share, edition } = item;
        const added = id
          ? await invokeHost<Added>("network_update_shared", { id, edition, progress })
          : await invokeHost<Added>("network_add_shared", { peer, share, edition, progress });
        id = added.id;
        await library.refresh();
      }
      if (this.stopping) return;
      if (action === "download") await network.download(id, onProgress);
      if (item.offered && (action === "download" || action === "confirm")) {
        await invokeHost("network_accept_shared", { id });
        item.offered = false;
      }
    } catch (error) {
      if (!isCancelled(error)) this.problem = { peer, message: networkError(error) };
    } finally {
      await network.loadGames().catch(error => {
        this.problem ??= { peer, message: networkError(error) };
      });
      this.current = null;
      this.progress = null;
      this.stopping = false;
    }
  }
}

export const transfer = new Transfer();
