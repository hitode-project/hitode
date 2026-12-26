<script lang="ts">
  import SourceSettings from "../components/SourceSettings.svelte";
  import Subpage from "../components/Subpage.svelte";
  import { preview } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
</script>

<Subpage title={t("资料源与账号")}>
  <p class="notice">{t(preview ? "预览模式使用模拟账号，不会连接真实平台。" : "绑定账号后，可在游戏菜单的「游玩记录与评价」中导入记录或提交评价。绑定时不会上传游玩记录。")}</p>
  <SourceSettings standalone touch={device.touch} />
</Subpage>
