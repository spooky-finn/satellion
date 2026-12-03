<script lang="ts">
  import Copyable from '../../../components/Copyable.svelte'
  import Modal from '../../../components/Modal.svelte'
  import type { WalletConnectVM } from '../view_model/walletconnect.svelte'
  import WalletConnectOverview from './WalletConnectOverview.svelte'

  let { vm }: { vm: WalletConnectVM } = $props()

  const proposal = $derived(vm.proposal)
  const peer = $derived(proposal?.peer)
</script>

<Modal
  open={vm.open}
  title={proposal ? 'Connect dApp' : 'WalletConnect'}
  busy={vm.busy}
  onclose={() => vm.close()}
>
  {#if vm.error}
    <p role="alert" class="error">{vm.error}</p>
  {/if}

  {#if peer}
    <div class="peer soft-card stack compact">
      <strong>{peer.name}</strong>
      <div class="peer-domain stack">
        <span>{peer.origin}</span>
        <span class={peer.verified ? 'muted' : 'unverified'}>
          {peer.verified ? 'WalletConnect Verify match' : 'Domain unverified'}
        </span>
      </div>
      <div class="row">
        <span class="muted">Account</span>
        <Copyable
          value={proposal?.address ?? vm.address}
          label="Copy connected account"
        />
      </div>
    </div>
  {/if}

  {#if proposal}
    <section class="stack compact">
      <h3>Permissions by network</h3>
      <dl class="stack compact">
        {#each proposal.chains as grant (grant.id)}
          <div class="soft-card stack compact">
            <dt><strong>{vm.chain_name(grant.id)}</strong></dt>
            <dd>
              {#if grant.methods.length}
                <ul class="method-list">
                  {#each grant.methods as method (method)}
                    <li><code>{method}</code></li>
                  {/each}
                </ul>
              {:else}
                <span class="muted">No request methods</span>
              {/if}
              {#if grant.events.length}
                <span class="muted">Events</span>
                <ul class="method-list">
                  {#each grant.events as event (event)}
                    <li><code>{event}</code></li>
                  {/each}
                </ul>
              {/if}
            </dd>
          </div>
        {/each}
      </dl>
    </section>
    {#if vm.busy}
      <p role="status">Processing connection…</p>
    {/if}
    <div class="row actions">
      <button
        type="button"
        class="btn btn-plain"
        disabled={vm.busy}
        onclick={() => vm.decide_proposal(false)}
      >
        Reject
      </button>
      <button
        type="button"
        class="btn preset-filled-primary-500"
        disabled={vm.busy}
        onclick={() => vm.decide_proposal(true)}
      >
        Connect
      </button>
    </div>
  {:else}
    <WalletConnectOverview {vm} />
  {/if}
</Modal>

<style>
  .peer,
  .method-list {
    overflow-wrap: anywhere;
  }

  .peer-domain {
    gap: 4px;
  }

  .unverified {
    color: var(--app-warning-text);
    font-size: 12px;
  }

  .method-list {
    padding: 0;
    list-style: none;
    font-size: 13px;
  }

  .actions {
    justify-content: flex-end;
  }
</style>
