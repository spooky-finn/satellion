import { commands, type UnlockDto } from '../bindings'
import { unwrap_result } from '../lib/handle_err'
import { BitcoinWalletVM } from '../routes/bitcoin/view_model/wallet.vm.svelte'
import { EthereumWalletVM } from '../routes/ethereum/view_model/wallet.vm.svelte'
import { EthereumWalletConnect } from '../routes/ethereum/walletconnect/ethereum'
import { WalletConnectVM } from '../walletconnect/walletconnect.vm.svelte'

/** Owns the unlocked wallet and its Bitcoin and Ethereum view models. */
export class Wallet {
  readonly walletconnect = new WalletConnectVM(new EthereumWalletConnect())
  eth = $state.raw(this.ethereum_model())
  btc = $state.raw(new BitcoinWalletVM())
  name = $state<string | undefined>(undefined)

  init(name: string, unlock: UnlockDto) {
    this.reset()
    this.name = name
    this.eth.init(unlock.ethereum)
    this.btc.init(unlock.bitcoin)
  }

  async forget(password: string) {
    await commands.forgetWallet(password).then(unwrap_result)
  }

  /** Replace chain models so pending requests can only update discarded state. */
  reset() {
    void this.walletconnect.reset(false)
    this.name = undefined
    this.eth = this.ethereum_model()
    this.btc = new BitcoinWalletVM()
  }

  private ethereum_model(): EthereumWalletVM {
    const eth = new EthereumWalletVM(address => {
      // A load started before lock can finish after this model was replaced.
      if (this.eth !== eth) return
      if (address) void this.walletconnect.activate(address)
      else void this.walletconnect.reset(false)
    })
    return eth
  }
}
