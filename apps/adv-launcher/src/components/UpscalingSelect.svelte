<script lang="ts" generics="T extends CoverFilter = Filter">
  import { t } from "../lib/i18n.svelte";
  import DisplaySelect from "./DisplaySelect.svelte";
  import { filterOptions } from "../lib/upscaling.svelte";
  import type { CoverFilter, Filter } from "../lib/prefs.svelte";
  let { value, inherit, coverModels = false, disabled = false, onpick }: {
    value: T | "inherit";
    inherit?: T | undefined;
    coverModels?: boolean;
    disabled?: boolean;
    onpick: (value: T | "inherit") => void;
  } = $props();
  const coverOnlyOptions: { value: CoverFilter; label: string }[] = [
    { value: "fdat-denoise", label: "IllustrationJaNai V3（去噪 · 14 MB）" },
    { value: "fdat-detail", label: "IllustrationJaNai V3（细节 · 14 MB）" },
  ];
  const options = $derived<{ value: CoverFilter; label: string }[]>(
    coverModels ? [...filterOptions.slice(0, 1), ...coverOnlyOptions, ...filterOptions.slice(1)] : filterOptions,
  );
</script>

<DisplaySelect label={t(coverModels ? "封面超分辨率" : "超分辨率")} {options} {value} {inherit} {disabled} {onpick} />
