use rfd::{AsyncMessageDialog, MessageButtons, MessageDialogResult, MessageLevel};
use tauri::{Manager, WebviewWindow};
use tokio::sync::oneshot;

/// Open a parented warning on the UI thread. A dismissed dialog or a lost
/// response must never count as consent.
pub(crate) async fn confirm_warning(
    parent: &WebviewWindow,
    title: String,
    description: String,
    accept: &str,
) -> Result<bool, String> {
    // rfd 0.17.2 passes this text as a printf format string on GTK 3.
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    let description = description.replace('%', "%%");

    let (reply, answer) = oneshot::channel();
    let window = parent.clone();
    let accept = accept.to_owned();
    parent
        .app_handle()
        .run_on_main_thread(move || {
            let response = AsyncMessageDialog::new()
                .set_title(title)
                .set_description(description)
                .set_parent(&window)
                .set_level(MessageLevel::Warning)
                .set_buttons(MessageButtons::OkCancelCustom(
                    accept.clone(),
                    "Cancel".into(),
                ))
                .show();
            tauri::async_runtime::spawn(async move {
                let approved = match response.await {
                    MessageDialogResult::Ok => true,
                    MessageDialogResult::Custom(label) => label == accept,
                    _ => false,
                };
                let _ = reply.send(approved);
            });
        })
        .map_err(|_| "Could not open the native wallet confirmation")?;
    Ok(answer.await.unwrap_or(false))
}
