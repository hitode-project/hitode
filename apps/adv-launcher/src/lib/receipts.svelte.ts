import { onMount } from "svelte";
import { inTauri, invokeHost } from "./bridge";
import { previewReceipts } from "./fake-report";
import type { CrashEntry } from "./failures.svelte";
import { crashReceipt, type ReportReceipt } from "./report";

/** One read per page, shared by the withdrawal list and all crash cards. */
export class ReceiptHistory {
  reports = $state<ReportReceipt[]>([]);
  loading = $state(true);
  failed = $state(false);
  withdrawn = $state<Record<string, boolean>>({});

  constructor() {
    onMount(() => { void this.load(); });
  }

  async load() {
    this.failed = false;
    this.loading = true;
    try {
      this.reports = inTauri ? await invokeHost<ReportReceipt[]>("report_history") : [...previewReceipts];
    } catch {
      this.failed = true;
    } finally {
      this.loading = false;
    }
  }

  forCrash(entry: CrashEntry) {
    const receipt = crashReceipt(this.reports, entry.id, entry.ended);
    return receipt && !this.withdrawn[receipt.id] ? receipt : undefined;
  }

  async withdraw(id: string) {
    if (inTauri) await invokeHost("withdraw_report", { id });
    else {
      const index = previewReceipts.findIndex((r) => r.id === id);
      if (index >= 0) previewReceipts.splice(index, 1);
    }
    this.withdrawn[id] = true;
  }
}
