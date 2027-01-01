use std::ptr::NonNull;

use block2::StackBlock;
use objc2_app_kit::{
    NSWorkspace, NSWorkspaceScreensDidSleepNotification,
    NSWorkspaceSessionDidResignActiveNotification, NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{
    NSDistributedNotificationCenter, NSNotification, NSOperationQueue, NSString,
};
use tauri::{AppHandle, Emitter};

use crate::sys::session_monitor::{SYS_SESSION_LOCKED_EVENT, SYS_SESSION_UNLOCKED_EVENT};

pub fn init_session_events(app: AppHandle) {
    unsafe {
        let center = NSDistributedNotificationCenter::defaultCenter();

        let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
        for event in [
            NSWorkspaceWillSleepNotification,
            NSWorkspaceScreensDidSleepNotification,
            NSWorkspaceSessionDidResignActiveNotification,
        ] {
            let app = app.clone();
            let block = StackBlock::new(move |_notification: NonNull<NSNotification>| {
                let _ = app.emit(SYS_SESSION_LOCKED_EVENT, ());
            })
            .copy();
            workspace.addObserverForName_object_queue_usingBlock(
                Some(event),
                None,
                None::<&NSOperationQueue>,
                &block,
            );
        }

        // Locked
        {
            let app = app.clone();

            let block = StackBlock::new(move |_notification: NonNull<NSNotification>| {
                let _ = app.emit(SYS_SESSION_LOCKED_EVENT, ());
            })
            .copy(); // IMPORTANT

            let name = NSString::from_str("com.apple.screenIsLocked");
            center.addObserverForName_object_queue_usingBlock(
                Some(&name),
                None,
                None::<&NSOperationQueue>,
                &block,
            );
        }

        // Unlocked
        {
            let app = app.clone();

            let block = StackBlock::new(move |_notification: NonNull<NSNotification>| {
                let _ = app.emit(SYS_SESSION_UNLOCKED_EVENT, ());
            })
            .copy(); // IMPORTANT

            let name = NSString::from_str("com.apple.screenIsUnlocked");
            center.addObserverForName_object_queue_usingBlock(
                Some(&name),
                None,
                None::<&NSOperationQueue>,
                &block,
            );
        }
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(source: i32, event: u32) -> f64;
}

pub(super) fn idle_time() -> Option<std::time::Duration> {
    // kCGEventSourceStateHIDSystemState and kCGAnyInputEventType. Only
    // elapsed time is requested, never key codes or pointer coordinates.
    let seconds = unsafe { CGEventSourceSecondsSinceLastEventType(1, u32::MAX) };
    std::time::Duration::try_from_secs_f64(seconds).ok()
}
