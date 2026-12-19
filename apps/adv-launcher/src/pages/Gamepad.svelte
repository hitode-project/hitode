<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import Subpage from "../components/Subpage.svelte";
  import GamepadPanel from "../components/GamepadPanel.svelte";

  let picking = $state(false);
</script>

<Subpage title={t("外接手柄")} backLabel={t("返回设置")} {picking}>
  <GamepadPanel onpickingchange={(v) => (picking = v)} />
</Subpage>
