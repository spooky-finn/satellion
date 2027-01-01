<script lang="ts">
  import { MIN_PASSPHRASE_LEN } from '../../../bindings'
  import type { CreateFlow } from './create_flow.svelte'

  let { flow }: { flow: CreateFlow } = $props()

  const m = $derived(flow.mnemonic)
</script>

<label class="field"
  ><span class="sr-only">Vault password</span>
  <input
    class="input wallet-field"
    type="password"
    placeholder="Vault password"
    autocomplete="new-password"
    bind:value={m.passphrase_store.passphrase}
    minlength={MIN_PASSPHRASE_LEN}
    disabled={flow.busy}
    required
  ></label
>
<div class="row muted">
  <span class={flow.capsLock ? 'caps-warning' : ''}
    >Caps Lock: {flow.capsLock ? 'ON' : 'OFF'}</span
  ><span>Language: {flow.keyboardLang || 'unknown'}</span>
</div>
<label class="field"
  ><span class="sr-only">Repeat vault password</span>
  <input
    class="input wallet-field"
    type="password"
    placeholder="Repeat vault password"
    autocomplete="new-password"
    bind:value={m.passphrase_store.repeat_passphrase}
    disabled={flow.busy}
    required
  ></label
>
<label class="field">
  <span>BIP39 passphrase (optional)</span>
  <input
    type="password"
    class="input wallet-field"
    autocomplete="off"
    disabled={flow.busy}
    bind:value={m.passphrase_store.recovery}
  >
</label>
{#if m.passphrase_store.recovery || m.passphrase_store.repeat_recovery}
  <label class="field">
    <span>Repeat BIP39 passphrase</span>
    <input
      type="password"
      class="input wallet-field"
      autocomplete="off"
      disabled={flow.busy}
      bind:value={m.passphrase_store.repeat_recovery}
    >
  </label>
{/if}
{#if m.passphrase_store.is_mismatch}
  <p class="error" role="alert">
    Check the password length and both confirmations. Use a separate vault
    password.
  </p>
{/if}

<style>
  .wallet-field {
    width: 200px;
  }

  .caps-warning {
    color: var(--app-warning-text);
  }
</style>
