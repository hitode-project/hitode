<script lang="ts">
  interface Props {
    id?: string;
    label: string;
    checked: boolean;
    disabled?: boolean;
    onchange: (checked: boolean) => void;
    /** The phone's larger switch. */
    touch?: boolean;
  }

  let { id, label, checked, disabled = false, onchange, touch = false }: Props = $props();
</script>

<button {id} {disabled} type="button" class="sw" class:touch class:on={checked} role="switch" aria-checked={checked} aria-label={label} onclick={() => onchange(!checked)}></button>

<style>
  .sw {
    --w: 44px;
    --h: 26px;
    --knob: 20px;
    all: unset;
    box-sizing: border-box;
    position: relative;
    flex: 0 0 auto;
    width: var(--w);
    height: var(--h);
    border-radius: calc(var(--h) / 2);
    background: var(--switch-off);
    cursor: pointer;
    transition: background var(--motion-fast) ease;
  }
  .sw:disabled { cursor: default; opacity: .5; }
  .sw.touch {
    --w: 48px;
    --h: 28px;
    --knob: 22px;
  }
  .sw::after {
    content: "";
    position: absolute;
    top: 3px;
    left: 3px;
    width: var(--knob);
    height: var(--knob);
    border-radius: calc(var(--knob) / 2);
    background: var(--switch-knob);
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.2);
    transition: transform var(--motion-fast) ease;
  }
  .sw.on {
    background: var(--accent-fill);
  }
  .sw.on::after {
    transform: translateX(calc(var(--w) - var(--knob) - 6px));
    background: var(--on-accent);
  }
  .sw:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  @media (prefers-reduced-motion: reduce) {
    .sw,
    .sw::after {
      transition: none;
    }
  }
</style>
