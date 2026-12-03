use rfd::{AsyncMessageDialog, MessageButtons, MessageDialogResult, MessageLevel};
use tauri::{AppHandle, Manager};
use tokio::sync::{Mutex, oneshot};

static ACTIVE_PROMPT: Mutex<()> = Mutex::const_new(());
const LINES_PER_PAGE: usize = 12;
const MAX_PAGES: usize = 12;
const LINE_WIDTH: usize = 72;

pub fn visible_text(text: &str) -> String {
    let mut visible = String::new();
    for ch in text.chars() {
        match ch {
            '\n' | ' '..='~' => visible.push(ch),
            _ => visible.extend(ch.escape_default()),
        }
    }
    visible
}

fn review_lines(detail: &str) -> Result<Vec<String>, String> {
    let detail = visible_text(detail);
    let mut lines = Vec::new();
    for mut line in detail.split('\n') {
        loop {
            if lines.len() == LINES_PER_PAGE * MAX_PAGES {
                return Err(format!(
                    "Request exceeds the native review limit of {MAX_PAGES} pages"
                ));
            }
            if line.len() <= LINE_WIDTH {
                lines.push(line.to_owned());
                break;
            }
            // Escaped text is ASCII. Keep words and addresses together when they fit.
            // Retain the space so wrapping preserves every character of a signed message.
            let end = line[..LINE_WIDTH].rfind(' ').map_or(LINE_WIDTH, |i| i + 1);
            let (visible, remaining) = line.split_at(end);
            lines.push(visible.to_owned());
            line = remaining;
        }
    }
    Ok(lines)
}

pub async fn confirm(
    app: &AppHandle,
    title: &str,
    detail: &str,
    accept: &str,
    ensure_active: impl Fn() -> Result<(), String>,
) -> Result<bool, String> {
    let _prompt = ACTIVE_PROMPT
        .try_lock()
        .map_err(|_| "Another wallet action is awaiting native confirmation")?;
    let window = app
        .get_webview_window("main")
        .ok_or("The wallet window is unavailable")?;
    let lines = review_lines(detail)?;
    let pages = lines.chunks(LINES_PER_PAGE);
    let total = pages.len();
    for (index, page) in pages.enumerate() {
        ensure_active()?;
        let last = index + 1 == total;
        let heading = if total == 1 {
            format!("Satellion · {title}")
        } else {
            format!("Satellion · {title} ({}/{total})", index + 1)
        };
        let (reply, answer) = oneshot::channel();
        let window = window.clone();
        let description = page.join("\n");
        // rfd 0.17.2 passes this text as a printf format string on GTK 3.
        #[cfg(any(
            target_os = "linux",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        let description = description.replace('%', "%%");
        let accept_label = if last { accept } else { "Next" }.to_owned();
        app.run_on_main_thread(move || {
            let response = AsyncMessageDialog::new()
                .set_title(heading)
                .set_description(description)
                .set_parent(&window)
                .set_level(MessageLevel::Warning)
                .set_buttons(MessageButtons::OkCancelCustom(
                    accept_label.clone(),
                    "Cancel".into(),
                ))
                .show();
            tauri::async_runtime::spawn(async move {
                let approved = match response.await {
                    MessageDialogResult::Ok => true,
                    MessageDialogResult::Custom(label) => label == accept_label,
                    _ => false,
                };
                let _ = reply.send(approved);
            });
        })
        .map_err(|_| "Could not open the native wallet confirmation")?;
        // Keep the prompt reserved until it closes, even if the OS locks meanwhile.
        if !answer.await.unwrap_or(false) {
            return Ok(false);
        }
    }
    ensure_active()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounds_pages_after_escaping_and_line_wrapping() {
        assert!(review_lines("A normal message\n\nSecond paragraph.").is_ok());
        assert!(review_lines(&"\n".repeat(144)).is_err());
        assert!(review_lines(&"x".repeat(72 * 144 + 1)).is_err());
    }

    #[test]
    fn wraps_before_an_address_and_preserves_message_text() {
        let address = "0x0123456789abcdef0123456789abcdef01234567";
        let line = format!("The contract that will receive this payment is  {address}");
        let lines = review_lines(&format!("{line}\n\nEnd.")).unwrap();
        assert_eq!(lines[1], address);
        assert_eq!(lines[..2].concat(), line);
        assert_eq!(lines[2..], ["", "End."]);
    }
}
