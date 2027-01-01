<script lang="ts">
  import type { Snippet } from 'svelte'
  import type { CreateFlow } from './create_flow.svelte'

  let { flow, home }: { flow: CreateFlow; home: Snippet } = $props()

  const m = $derived(flow.mnemonic)
</script>

<h1>Back up your recovery phrase</h1>
<p>
  Write these words in order and store them offline. Keep them out of
  screenshots and the clipboard.
</p>
<p class="soft-card mnemonic-phrase">{m.mnemonic.join(' ')}</p>
<div class="row">
  {@render home()}
  <button
    type="button"
    class="btn btn-plain btn-neutral"
    disabled={flow.busy}
    onclick={() => flow.generate()}
  >
    Regenerate
  </button>
  <button
    type="button"
    class="btn preset-tonal-primary"
    disabled={flow.busy}
    onclick={() => {
      flow.mode = 'verify'
    }}
  >
    Continue
  </button>
</div>

<style>
  .mnemonic-phrase {
    max-width: min(100%, 900px);
    padding: 8px;
    font-size: 18px;
    line-height: 27px;
    text-align: left;
    user-select: none;
    -webkit-user-select: none;
  }
</style>
