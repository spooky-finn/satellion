<script lang="ts">
  import { MIN_PASSPHRASE_LEN } from '../../../bindings'
  import RecoveryWords from './RecoveryWords.svelte'
  import PassphraseFields from './PassphraseFields.svelte'
  import type { Snippet } from 'svelte'
  import type { CreateFlow } from './create_flow.svelte'

  let { flow, home }: { flow: CreateFlow; home: Snippet } = $props()

  const m = $derived(flow.mnemonic)
</script>

<h1>{flow.mode === 'import' ? 'Import' : 'Protect your wallet'}</h1>
<form
  class="stack compact items-center wallet-form"
  onsubmit={(event) => {
    event.preventDefault()
    flow.save()
  }}
>
  <label class="field"
    ><span class="sr-only">Wallet name</span>
    <input
      class="input wallet-field"
      placeholder="Wallet name"
      autocomplete="off"
      bind:value={m.wallet_name}
      disabled={flow.busy}
      required
    ></label
  >
  {#if flow.mode === 'import'}
    <RecoveryWords {flow} />
  {/if}
  <p class="passphrase-help">
    Use a unique vault password of at least {MIN_PASSPHRASE_LEN} characters. It
    unlocks this file. Back up your words and any BIP39 passphrase separately.
    {#if flow.mode === 'import'}
      Enter the original BIP39 passphrase exactly, or leave it empty if none was
      used. Older Satellion wallets used the original password unless omission
      was enabled.
    {/if}
  </p>
  <PassphraseFields {flow} />
  <button
    class="btn preset-filled-primary-500"
    disabled={flow.busy ||
      !m.wallet_name.trim() ||
      !m.passphrase_store.is_passphrase_matched ||
      (flow.mode === 'import' && !flow.importComplete)}
  >
    {flow.busy
      ? 'Saving…'
      : flow.mode === 'import'
        ? 'Import'
        : 'Save'}
  </button>
  {@render home()}
</form>

<style>
  .wallet-form {
    width: 100%;
  }

  .wallet-field {
    width: 200px;
  }

  .passphrase-help {
    max-width: 550px;
    font-size: 14px;
    text-align: left;
  }
</style>
