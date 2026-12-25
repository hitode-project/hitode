<script lang="ts">
  import SettingsSwitch from "./SettingsSwitch.svelte";

  interface Props {
    checked: boolean;
    label: string;
    onchange: (checked: boolean) => void;
  }

  let { checked, label, onchange }: Props = $props();
</script>

<SettingsSwitch {checked} {label} {onchange} touch />
