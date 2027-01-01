import {
  type CreationFlow,
  type RecoveryMethod,
  commands,
  MIN_PASSPHRASE_LEN,
} from '../../bindings/index'
import { notifier } from '../../lib/notifier/notifier.svelte'

type RecoveryChoice = 'WordsOnly' | 'WithPassphrase'

class PassphraseStore {
  recovery_method = $state<RecoveryChoice | null>(null)
  passphrase = $state<string>('')
  repeat_passphrase = $state<string>('')
  recovery = $state('')
  repeat_recovery = $state('')

  choose_recovery(method: RecoveryChoice | null) {
    this.recovery = ''
    this.repeat_recovery = ''
    this.recovery_method = method
  }

  private get validVault() {
    return (
      this.passphrase === this.repeat_passphrase &&
      Array.from(this.passphrase.trim()).length >= MIN_PASSPHRASE_LEN
    )
  }

  get credentials(): RecoveryMethod | null {
    if (!this.validVault) return null
    if (this.recovery_method === 'WordsOnly') return 'WordsOnly'
    if (
      this.recovery_method === 'WithPassphrase' &&
      this.recovery &&
      this.recovery !== this.passphrase &&
      this.recovery === this.repeat_recovery
    ) {
      return { WithPassphrase: this.recovery }
    }
    return null
  }

  get is_passphrase_matched() {
    return this.credentials !== null
  }

  get is_mismatch() {
    return Boolean(
      (this.repeat_passphrase && !this.validVault) ||
        (this.recovery && this.recovery === this.passphrase) ||
        (this.repeat_recovery && this.repeat_recovery !== this.recovery),
    )
  }
}

/** Recovery phrase generation, verification, and wallet creation inputs. */
export class MnemonicStore {
  readonly passphrase_store = new PassphraseStore()
  wallet_name = $state<string>('')

  set_wallet_name(walletName: string) {
    this.wallet_name = walletName
  }

  mnemonic = $state<string[]>([])

  set_mnemonic(mnemonic: string[]) {
    this.mnemonic = mnemonic
  }

  verification_words = $state<Record<number, string>>({})

  set_verification_words(index: number, value: string) {
    this.verification_words[index] = value.trim()
  }

  verification_indices = $state<number[]>([])
  verification_successfull = $state<boolean | null>(null)

  async generate() {
    const resp = await commands.generateMnemonic()

    if (resp.status === 'error') {
      notifier.err(resp.error)

      return
    }

    const words = resp.data.split(' ')

    this.verification_words = {}
    this.verification_successfull = null
    this.set_mnemonic(words)
    this.setVerificationIndices(words)
  }

  verify() {
    const status = this.verification_indices.every(
      index => this.verification_words[index] === this.mnemonic[index],
    )

    this.verification_successfull = status

    return status
  }

  /** Pick distinct word positions, then present them in phrase order. */
  private setVerificationIndices(words: string[]) {
    const mnemonicLength = words.length
    const pickCount = Math.min(3, mnemonicLength)
    const indices = Array.from({ length: mnemonicLength }, (_, i) => i)

    for (let i = indices.length - 1; i > 0; i--) {
      const j = Math.floor(Math.random() * (i + 1))
      ;[indices[i], indices[j]] = [indices[j], indices[i]]
    }

    const verifyRandom: number[] = indices.slice(0, pickCount)

    verifyRandom.sort((a, b) => a - b)
    this.verification_indices = verifyRandom
  }

  async createWallet(flow: CreationFlow) {
    const method = this.passphrase_store.credentials
    if (!method) {
      throw Error('Choose a recovery method and confirm your credentials.')
    }
    const resp = await commands.createWallet(
      this.mnemonic.join(' '),
      this.passphrase_store.passphrase,
      method,
      this.wallet_name,
      flow,
    )

    if (resp.status === 'error') {
      notifier.err(resp.error)
      throw Error(resp.error)
    }

    return resp.data
  }
}
