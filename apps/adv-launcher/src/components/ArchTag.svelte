<script module lang="ts">
  import type { ExeCandidate } from "../lib/host";

  export type Arch = ExeCandidate["arch"];

  /** A program as plain menu text, where no tag can be drawn. */
  export function exeOption(name: string, arch: Arch | undefined): string {
    return arch === "x86" || arch === "x64" ? `${name} · ${arch}` : name;
  }
</script>

<script lang="ts">
  let { arch }: { arch: Arch | undefined } = $props();
</script>

<!-- The width of a program. One of another architecture or an unread file has none. -->
{#if arch === "x86" || arch === "x64"}<span class="arch">{arch}</span>{/if}

<style>
  .arch {
    flex: none;
    padding: 1px 5px;
    border-radius: 5px;
    background: color-mix(in srgb, var(--fg3) 14%, transparent);
    color: var(--fg2);
    font-family: var(--font-mono);
    font-size: 11px;
    line-height: 1.4;
    white-space: nowrap;
  }
</style>
