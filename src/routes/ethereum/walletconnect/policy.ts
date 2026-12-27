import type {
  WalletConnectChainGrant,
  WalletConnectGrant,
  WalletConnectSettings,
} from '../../../bindings/walletconnect'
import type {
  Namespaces,
  ProposalEvent,
  RequestEvent,
} from '../../../walletconnect/protocol'
import type {
  RelayProfile,
  RelaySession,
} from '../../../walletconnect/relay/relay-wire'

export const relay_profile: RelayProfile = {
  description: 'Satellion Ethereum wallet',
  accepts: namespaces => !!mainnet_namespace(namespaces),
}

export const mainnet = 'eip155:1'
export const network = 'Ethereum mainnet'
const allowed_events = ['accountsChanged', 'chainChanged']

export function permissions(
  { requiredNamespaces, optionalNamespaces }: ProposalEvent['params'],
  settings: WalletConnectSettings,
) {
  const methods = new Set<string>()
  const events = new Set<string>()
  let requested = false

  function collect(scopes: typeof requiredNamespaces, required: boolean) {
    for (const [key, scope] of Object.entries(scopes)) {
      const chains = scope.chains ?? []
      const mainnet_only = chains.every(chain => chain === mainnet)
      // A qualified key already names its chain. An unqualified namespace
      // must list it explicitly and may mix chains only when optional.
      const supported =
        key === mainnet
          ? mainnet_only
          : key === 'eip155' && chains.includes(mainnet)
      if (required && (!supported || !mainnet_only))
        throw new Error('WalletConnect supports only Ethereum mainnet.')
      if (!supported) continue

      requested = true
      for (const method of scope.methods) {
        if (settings.methods.includes(method)) methods.add(method)
        else if (required)
          throw new Error('The dApp requires an unsupported method.')
      }
      for (const event of scope.events) {
        if (allowed_events.includes(event)) events.add(event)
        else if (required)
          throw new Error('The dApp requires an unsupported event.')
      }
    }
  }

  collect(requiredNamespaces, true)
  collect(optionalNamespaces ?? {}, false)
  if (!requested || !settings.chains.some(chain => chain.id === 1))
    throw new Error('The dApp must request Ethereum mainnet.')
  return { id: 1, methods: [...methods], events: [...events] }
}

export function namespaces(
  address: string,
  { methods, events }: WalletConnectChainGrant,
): Namespaces {
  return {
    eip155: {
      chains: [mainnet],
      accounts: [`${mainnet}:${address}`],
      methods: [...methods],
      events: [...events],
    },
  }
}

export function chain_grant(chains: WalletConnectChainGrant[]) {
  if (chains.length === 1 && chains[0].id === 1) return chains[0]
}

export function matches_grant(
  namespaces: Namespaces,
  { address, chains }: Pick<WalletConnectGrant, 'address' | 'chains'>,
) {
  const scope = mainnet_namespace(namespaces)
  const grant = chain_grant(chains)
  if (!scope || !grant) return false
  const same = (actual: string[], expected: string[]) =>
    actual.length === expected.length &&
    actual.every(item => expected.includes(item)) &&
    expected.every(item => actual.includes(item))
  return (
    scope.accounts[0].toLowerCase() === `${mainnet}:${address.toLowerCase()}` &&
    same(scope.methods, grant.methods) &&
    same(scope.events, grant.events)
  )
}

export function allows({ chainId, request }: RequestEvent['params']) {
  if (chainId !== mainnet) return false
  if (request.method !== 'wallet_switchEthereumChain') return true
  const { params } = request
  if (!Array.isArray(params) || params.length !== 1) return false
  const target = params[0]?.chainId
  return typeof target === 'string' && /^0x0*1$/.test(target)
}

// Never narrow a stored multichain session in place: the dApp and SDK would
// still have the original permissions. Require a fresh pairing instead.
function mainnet_namespace(namespaces: RelaySession['namespaces']) {
  const keys = Object.keys(namespaces)
  if (keys.length !== 1 || (keys[0] !== 'eip155' && keys[0] !== mainnet)) return
  const scope = namespaces[keys[0]]
  if (
    scope.accounts.length !== 1 ||
    !/^eip155:1:0x[0-9a-fA-F]{40}$/.test(scope.accounts[0]) ||
    (scope.chains && (scope.chains.length !== 1 || scope.chains[0] !== mainnet))
  )
    return
  return scope
}
