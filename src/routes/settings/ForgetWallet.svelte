<script lang="ts">
  import Modal from '../../components/Modal.svelte'

  let {
    open,
    busy,
    name,
    onclose,
    onforget,
  }: {
    open: boolean
    busy: boolean
    name?: string
    onclose: () => void
    onforget: (password: string) => Promise<void>
  } = $props()
  let password = $state('')
  $effect(() => {
    if (!open) password = ''
  })
</script>

<Modal {open} title="Forget wallet?" {busy} {onclose}>
  <p>
    Remove {name} from this device? Check that your recovery words and any
    original BIP39 passphrase restore both BTC and ETH addresses.
  </p>
  <label class="field"
    >Vault password
    <input
      type="password"
      autocomplete="off"
      bind:value={password}
      disabled={busy}
    >
  </label>
  <div class="row">
    <button class="btn preset-tonal-surface" disabled={busy} onclick={onclose}>
      Cancel
    </button><button
      class="btn preset-filled-error-500"
      disabled={busy || !password}
      onclick={() => {
        void onforget(password)
        password = ''
      }}
    >
      Forget wallet
    </button>
  </div>
</Modal>
