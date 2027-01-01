<script lang="ts">
  import { MIN_PASSPHRASE_LEN } from '../../../bindings'
  import type { CreateFlow } from './create_flow.svelte'

  let { flow }: { flow: CreateFlow } = $props()

  const credentials = $derived(flow.mnemonic.passphrase_store)
</script>

<label class="field"
  ><span class="sr-only">Vault password</span>
  <input
    class="input wallet-field"
    type="password"
    placeholder="Vault password"
    autocomplete="new-password"
    bind:value={credentials.passphrase}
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
    bind:value={credentials.repeat_passphrase}
    disabled={flow.busy}
    required
  ></label
>
<fieldset
  class="recovery-method"
  disabled={flow.busy}
  aria-describedby="recovery-help"
>
  <legend>
    {flow.mode === 'import'
      ? 'How was this wallet created?'
      : 'How will you recover this wallet?'}
  </legend>
  <label class="row">
    <input
      type="radio"
      name="recovery-method"
      value="WordsOnly"
      checked={credentials.recovery_method === 'WordsOnly'}
      onchange={() => credentials.choose_recovery('WordsOnly')}
      required
    >
    Recovery words only
  </label>
  <label class="row">
    <input
      type="radio"
      name="recovery-method"
      value="WithPassphrase"
      checked={credentials.recovery_method === 'WithPassphrase'}
      onchange={() => credentials.choose_recovery('WithPassphrase')}
      required
    >
    Recovery words + BIP39 passphrase
  </label>
  <p id="recovery-help">
    {#if flow.mode === 'import'}
      Older Satellion wallets used the original password as the BIP39 passphrase
      unless you chose to omit it. Match the original choice and passphrase
      exactly or you’ll open different accounts.
    {:else}
      With words only, anyone who has your words can access your accounts. If
      you add a passphrase, store it separately from your words. You’ll need
      both to recover your accounts.
    {/if}
  </p>
</fieldset>
{#if credentials.recovery_method === 'WithPassphrase'}
  <label class="field">
    <span>{flow.mode === 'import' ? 'Original' : 'New'} BIP39 passphrase</span>
    <input
      type="password"
      class="input wallet-field"
      autocomplete="off"
      disabled={flow.busy}
      bind:value={credentials.recovery}
      required
    >
  </label>
  <label class="field">
    <span>Repeat BIP39 passphrase</span>
    <input
      type="password"
      class="input wallet-field"
      autocomplete="off"
      disabled={flow.busy}
      bind:value={credentials.repeat_recovery}
      required
    >
  </label>
{/if}
{#if credentials.is_mismatch}
  <p class="error" role="alert">
    Check the password length and confirmation fields. Your vault password must
    differ from any BIP39 passphrase.
  </p>
{/if}

<style>
  .recovery-method {
    width: min(100%, 550px);
    font-size: 14px;
    text-align: left;
  }

  legend {
    font-weight: 600;
  }

  .recovery-method label {
    flex-wrap: nowrap;
    padding-block: 4px;
    cursor: pointer;
  }

  input[type='radio'] {
    flex-shrink: 0;
    accent-color: var(--app-focus);
  }

  .wallet-field {
    width: 200px;
  }

  .caps-warning {
    color: var(--app-warning-text);
  }
</style>
