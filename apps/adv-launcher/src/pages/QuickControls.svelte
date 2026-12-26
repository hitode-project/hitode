<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import Subpage from "../components/Subpage.svelte";
  import RadialEditor from "../components/RadialEditor.svelte";
  import { radialPageTitle } from "../lib/radial-settings";

  let picking = $state(false);
</script>

<svelte:window onkeydown={(event) => {
  if (picking && event.key === "Escape" && !event.defaultPrevented && !event.isComposing && nav.requestBack()) {
    event.preventDefault();
  }
}} />

<Subpage title={t(radialPageTitle())} backLabel={t("返回设置")} {picking}>
  <RadialEditor onpickingchange={(v) => (picking = v)} />
</Subpage>
