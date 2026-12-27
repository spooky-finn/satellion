/** Both WebViews bound their own wait: neither a stalled SDK nor a lost IPC
 * acknowledgement may keep the relay alive during wallet shutdown. */
export async function wait_for_notifications(sent: Promise<unknown>) {
  let timer: ReturnType<typeof setTimeout> | undefined
  const deadline = new Promise<void>(resolve => {
    timer = setTimeout(resolve, 1500)
  })
  try {
    await Promise.race([sent, deadline])
  } catch {
    // Notification is best effort; destroying the WebView is mandatory.
  } finally {
    clearTimeout(timer)
  }
}
