import { createServer } from 'vite'

export async function load_walletconnect_vm(t) {
  const vite = await createServer({
    logLevel: 'error',
    server: { middlewareMode: true, ws: false, hmr: false, watch: null },
  })
  t.after(() => vite.close())
  const { WalletConnectVM } = await vite.ssrLoadModule(
    '/src/routes/ethereum/view_model/walletconnect.svelte.ts',
  )
  const { commands } = await vite.ssrLoadModule('/src/bindings/eth.ts')
  return { vm: new WalletConnectVM(), commands }
}
