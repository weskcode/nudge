// macOS only: the clock thread rests while nobody can see the countdown. opening
// the menu, the pointer on the icon, a wake, a clock change or a change to the
// schedule (broadcast) brings it back at once. VoiceOver is only looked for
// between rests, so the clock can notice it up to MAX_REST late

use crate::{refresh_tray, tick_lead, App};
use block2::RcBlock;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::NSObject;
use objc2::{class, msg_send};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSString};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::OnceLock;
use std::thread::Thread;
use std::time::Instant;
use tauri::tray::{TrayIcon, TrayIconEvent};
use tauri::{AppHandle, Manager};

static CLOCK: OnceLock<Thread> = OnceLock::new();
static MENU_OPEN: AtomicBool = AtomicBool::new(false);
static POINTER_ON_ICON: AtomicBool = AtomicBool::new(false);

#[link(name = "AppKit", kind = "framework")]
extern "C" {
    static NSMenuDidBeginTrackingNotification: &'static NSString;
    static NSMenuDidEndTrackingNotification: &'static NSString;
    static NSWorkspaceDidWakeNotification: &'static NSString;
    static NSSystemClockDidChangeNotification: &'static NSString;
}

pub fn end() {
    if let Some(clock) = CLOCK.get() {
        clock.unpark();
    }
}

pub fn rest(app: &AppHandle) {
    CLOCK.get_or_init(std::thread::current);
    let state = app.state::<App>();
    let lead = tick_lead(&state.config.lock().unwrap().menu_bar_timer);
    let quiet = state.schedule.lock().unwrap().quiet_for(lead, Instant::now());
    let watched = MENU_OPEN.load(Relaxed) || POINTER_ON_ICON.load(Relaxed);
    if !quiet.is_zero() && !watched && !voice_over_is_on() {
        std::thread::park_timeout(quiet);
    }
}

fn voice_over_is_on() -> bool {
    // SAFETY: a plain getter; AppKit does not tie NSWorkspace to the main thread
    autoreleasepool(|_| unsafe {
        let workspace: Retained<NSObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        msg_send![&workspace, isVoiceOverEnabled]
    })
}

pub fn watch(tray: &TrayIcon) {
    let app = tray.app_handle().clone();
    tray.on_tray_icon_event(move |_, event| match event {
        TrayIconEvent::Enter { .. } | TrayIconEvent::Move { .. } => {
            if !POINTER_ON_ICON.swap(true, Relaxed) {
                refresh_tray(&app);
                end();
            }
        }
        TrayIconEvent::Leave { .. } => POINTER_ON_ICON.store(false, Relaxed),
        _ => {}
    });

    let app = tray.app_handle().clone();
    let center = NSNotificationCenter::defaultCenter();
    // SAFETY: AppKit and Foundation define these names, and NSWorkspace has its own center
    unsafe {
        // posted before the menu is laid out, so it never opens with old text
        observe(&center, NSMenuDidBeginTrackingNotification, move || {
            MENU_OPEN.store(true, Relaxed);
            refresh_tray(&app);
            end();
        });
        observe(&center, NSMenuDidEndTrackingNotification, || {
            MENU_OPEN.store(false, Relaxed);
            // the pointer may have left unseen; if not, its next move says so
            POINTER_ON_ICON.store(false, Relaxed);
        });
        observe(&center, NSSystemClockDidChangeNotification, end);
        let workspace: Retained<NSObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        let center: Retained<NSNotificationCenter> = msg_send![&workspace, notificationCenter];
        observe(&center, NSWorkspaceDidWakeNotification, end);
    }
}

fn observe(center: &NSNotificationCenter, name: &NSString, run: impl Fn() + 'static) {
    let block = RcBlock::new(move |_: NonNull<NSNotification>| run());
    // SAFETY: a nil queue runs the block on the posting thread, which is the main
    // one for the menu, and `end` may run on any
    let token = unsafe { center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block) };
    std::mem::forget(token);
}
