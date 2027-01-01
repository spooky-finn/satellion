<script lang="ts">
  import type { Unlock } from '../../../view_model/unlock.svelte'

  let { unlock, onsubmit }: { unlock: Unlock; onsubmit: () => Promise<void> } =
    $props()
</script>

<form
  class="stack items-center"
  onsubmit={(event) => {
    event.preventDefault()
    onsubmit()
  }}
>
  <label class="field">
    <span class="sr-only">Vault password</span>
    <input
      class="input input-soft login-passphrase"
      type="password"
      placeholder="Vault password"
      autocomplete="off"
      bind:value={unlock.passphrase}
      {@attach (element) => {
        element.focus()
      }}
    >
  </label>
  {#if unlock.legacy}
    <label class="field">
      <span>Account 0 ETH or main BTC Taproot address</span>
      <input
        type="text"
        class="input"
        required
        autocomplete="off"
        bind:value={unlock.known_address}
      >
    </label>
    <button type="submit" class="btn preset-filled-primary-500">
      Check address and unlock
    </button>
  {/if}
  <button
    type="submit"
    class="sr-only"
    tabindex="-1"
    disabled={!unlock.passphrase}
  >
    Unlock wallet
  </button>
</form>

<style>
  .login-passphrase {
    width: 200px;
  }
</style>
