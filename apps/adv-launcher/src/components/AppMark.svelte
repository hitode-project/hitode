<script lang="ts">
  import iconUrl from "../../src-tauri/icons/source/icon.svg";

  let { size = 40 }: { size?: number } = $props();
</script>

<span class="app-mark" style="width: {size}px; height: {size}px" aria-hidden="true">
  <img src={iconUrl} alt="" draggable="false" decoding="async" />
</span>

<style>
  .app-mark {
    position: relative;
    display: inline-block;
    flex: none;
    user-select: none;
  }
  /* icon.svg places the 824x824 squircle at (100, 100) in a 1024x1024 canvas
     so its drop shadow is never clipped; size the layout box to the visible tile. */
  .app-mark img {
    display: block;
    width: calc(100% * 1024 / 824);
    height: calc(100% * 1024 / 824);
    max-width: none;
    margin: calc(100% * -100 / 824);
    pointer-events: none;
  }
</style>
