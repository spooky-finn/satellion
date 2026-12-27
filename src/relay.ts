import { relay_profile } from './routes/ethereum/walletconnect/policy'
import { RelayHost } from './walletconnect/relay/relay-host'

void new RelayHost(relay_profile).listen().catch(() => {})
