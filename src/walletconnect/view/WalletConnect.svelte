<script lang="ts">
  import type { Component } from 'svelte'
  import type { WalletConnectReview } from '../../bindings/walletconnect'
  import Copyable from '../../components/Copyable.svelte'
  import Modal from '../../components/Modal.svelte'
  import type { WalletConnectVM } from '../walletconnect.vm.svelte'
  import WalletConnectOverview from './WalletConnectOverview.svelte'

  let {
    vm,
    Review,
  }: {
    vm: WalletConnectVM
    Review: Component<{
      review: WalletConnectReview
      method: string
      chain: number
      chain_name: (chain: number) => string
    }>
  } = $props()

  const request = $derived(vm.request)
  const proposal = $derived(vm.proposal)
  const grant = $derived(proposal?.chains[0])
  const peer = $derived(request?.peer ?? proposal?.peer)
  const busy = $derived(vm.busy || vm.busy_approving)
  const review_busy = $derived(request ? vm.busy_approving : vm.busy)
  const title = $derived(
    request
      ? (request.review?.title ?? 'Review dApp request')
      : proposal
        ? 'Connect dApp'
        : 'WalletConnect',
  )

  function decide(approved: boolean) {
    if (request) void vm.decide_request(approved)
    else if (proposal) void vm.decide_proposal(approved)
  }
</script>

<Modal
  open={vm.open}
  {title}
  {busy}
  wide={!!request}
  onclose={() => vm.close()}
>
  {#if vm.error}
    <p role="alert" class="error">{vm.error}</p>
  {/if}

  {#if vm.uncertain_broadcasts.length}
    <section class="soft-card stack compact">
      <strong>Unconfirmed broadcasts</strong>
      <p>Check these transactions before approving a retry.</p>
      {#each vm.uncertain_broadcasts as { chain, hash } (`${chain}:${hash}`)}
        <div class="row">
          <span>{vm.chain_name(chain)}</span>
          <Copyable value={hash} label="Copy unconfirmed transaction hash" />
        </div>
      {/each}
    </section>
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

  {#if request}
    {#if request.review}
      <Review
        review={request.review}
        method={request.method}
        chain={request.chain}
        chain_name={id => vm.chain_name(id)}
      />
    {:else}
      <p role="status">Preparing request on {vm.chain_name(request.chain)}…</p>
    {/if}
    {#if vm.busy_approving}
      <p role="status">Processing request…</p>
    {/if}
  {:else if grant}
    <section class="soft-card stack compact">
      <h3>{vm.network} permissions</h3>
      <ul class="method-list">
        {#each grant.methods as method (method)}
          <li>
            <code>{method}</code>
            {#if method === 'eth_signTypedData_v4'}
              — USDC allowance revocations only
            {:else if method === 'personal_sign'}
              — Sign-In with Ethereum only. Challenges must expire within five
              minutes.
            {:else if method === 'eth_sendTransaction'}
              — ETH and supported token transfers, allowance resets and USDT0
              bridging. New approvals require a zero allowance and are limited
              to 1,000 USDT for the USDT0 adapter. Relay deposits are blocked.
            {/if}
          </li>
        {:else}
          <li class="muted">No request methods</li>
        {/each}
      </ul>
      {#if grant.events.length}
        <span class="muted">Events</span>
        <ul class="method-list">
          {#each grant.events as event (event)}
            <li><code>{event}</code></li>
          {/each}
        </ul>
      {/if}
    </section>
    {#if vm.busy}
      <p role="status">Processing connection…</p>
    {/if}
  {:else}
    <WalletConnectOverview {vm} />
  {/if}
  {#if request || proposal}
    <div class="row actions">
      <button
        type="button"
        class="btn btn-plain"
        disabled={review_busy}
        onclick={() => decide(false)}
      >
        Reject
      </button>
      <button
        type="button"
        class="btn preset-filled-primary-500"
        disabled={review_busy || (!!request && !request.review)}
        onclick={() => decide(true)}
      >
        Review in system dialog
      </button>
    </div>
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
