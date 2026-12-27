import { createServer } from 'vite'

// Keep the compiled VM and its stubbed Tauri commands in the same Vite module graph.
export async function load_walletconnect_vm(t, make_relay) {
  const vite = await createServer({
    logLevel: 'error',
    server: { middlewareMode: true, ws: false, hmr: false, watch: null },
  })
  t.after(() => vite.close())
  const { WalletConnectVM } = await vite.ssrLoadModule(
    '/src/walletconnect/walletconnect.vm.svelte.ts',
  )
  const { EthereumWalletConnect } = await vite.ssrLoadModule(
    '/src/routes/ethereum/walletconnect/ethereum.ts',
  )
  const { commands } = await vite.ssrLoadModule('/src/bindings/walletconnect.ts')
  const vm = new WalletConnectVM(new EthereumWalletConnect(), make_relay)
  return { vm, commands, vite }
}
