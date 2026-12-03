<script lang="ts">
  import type { WalletConnectReview } from '../../../bindings/eth'

  let {
    review,
    chain,
    chain_name,
  }: {
    review: WalletConnectReview
    chain: number
    chain_name: (chain: number) => string
  } = $props()

  const fields = $derived.by(() => {
    const rows: WalletConnectReview['fields'] = [['Network', chain_name(chain)]]
    if (review.target) rows.push(['Verifying contract', review.target])
    return rows.concat(review.fields)
  })
</script>

<dl>
  {#each fields as [ label, value ] (label)}
    <div class="review-field">
      <dt>{label}</dt>
      <dd>{value}</dd>
    </div>
  {/each}
</dl>

{#if review.details}
  <details open>
    <summary>Data to sign</summary>
    <pre>{review.details}</pre>
  </details>
{/if}

<style>
  .review-field {
    display: grid;
    grid-template-columns: minmax(8rem, 1fr) minmax(0, 3fr);
    gap: 4px 16px;
    padding-block: 8px;
    border-bottom: 1px solid var(--app-divider);
  }

  dt {
    color: var(--app-muted);
  }

  dd,
  pre {
    overflow-wrap: anywhere;
  }

  dd {
    white-space: pre-line;
  }

  pre {
    max-height: 220px;
    margin-top: 8px;
    overflow: auto;
    white-space: pre-wrap;
  }

  @media (max-width: 480px) {
    .review-field {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
