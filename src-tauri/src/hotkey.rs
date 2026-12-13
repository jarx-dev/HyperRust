//! The global push-to-talk key: a low-level keyboard hook (`WH_KEYBOARD_LL`) on
//! a dedicated thread. Unlike `RegisterHotKey` it sees key
//! releases (needed for hold-to-talk), bare modifiers and Escape, and can
//! swallow the shortcut so the focused app never receives it.
//!
//! The hook callback only runs the matcher from `hyperrust-core` and forwards
//! events; all timing logic lives in the controller.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use hyperrust_core::hotkey::{HotkeySpec, KeyEvent, KeyMatcher};
use tokio::sync::mpsc::UnboundedSender;

use crate::controller::CtlMsg;

pub type HookEvent = (KeyEvent, Instant, u64);

// A change to the screen shortcut must never cost dictation a key-up.
static DICTATION: Mutex<Option<KeyMatcher>> = Mutex::new(None);
static SCREEN: Mutex<Option<KeyMatcher>> = Mutex::new(None);
static DICTATION_GENERATION: AtomicU64 = AtomicU64::new(0);
static SCREEN_GENERATION: AtomicU64 = AtomicU64::new(0);
static RECORDING: AtomicBool = AtomicBool::new(false);
/// Set while the settings window captures a new shortcut.
static PAUSED: AtomicBool = AtomicBool::new(false);
static EVENTS: OnceLock<UnboundedSender<CtlMsg>> = OnceLock::new();

fn matcher(spec: HotkeySpec) -> KeyMatcher {
    let mut matcher = KeyMatcher::new(spec);
    matcher.resume(platform::is_down);
    matcher
}

pub fn set_screen(screen: Option<HotkeySpec>) {
    let mut binding = SCREEN.lock().expect("screen hotkey mutex");
    // Keep an already queued stop press across dictation-only changes.
    if binding.as_ref().map(KeyMatcher::spec) == screen {
        return;
    }
    SCREEN_GENERATION.fetch_add(1, Ordering::SeqCst);
    *binding = screen.map(matcher);
}

pub fn set_spec(spec: HotkeySpec, screen: Option<HotkeySpec>) {
    let mut dictation = DICTATION.lock().expect("hotkey mutex");
    DICTATION_GENERATION.fetch_add(1, Ordering::SeqCst);
    *dictation = Some(matcher(spec));
    set_screen(screen);
}

pub fn current_dictation_press(generation: u64) -> bool {
    !PAUSED.load(Ordering::SeqCst) && generation == DICTATION_GENERATION.load(Ordering::SeqCst)
}

pub fn current_screen_press(generation: u64) -> bool {
    !PAUSED.load(Ordering::SeqCst) && generation == SCREEN_GENERATION.load(Ordering::SeqCst)
}

/// Enables Escape-to-cancel while a recording runs.
pub fn set_recording(on: bool) {
    RECORDING.store(on, Ordering::Relaxed);
}

pub fn set_paused(on: bool) {
    if on {
        // The release of a shortcut held right now will never be seen: drop
        // any recording and reset push-to-talk instead of leaving it running.
        if !PAUSED.swap(true, Ordering::SeqCst) {
            DICTATION_GENERATION.fetch_add(1, Ordering::SeqCst);
            SCREEN_GENERATION.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = EVENTS.get() {
                let _ = tx.send(CtlMsg::CaptureShortcut);
            }
        }
        return;
    }
    if !PAUSED.load(Ordering::Relaxed) {
        return;
    }
    // Reset before the hook resumes: key-ups during the capture were lost.
    for binding in [&DICTATION, &SCREEN] {
        if let Some(m) = binding.lock().expect("hotkey mutex").as_mut() {
            m.resume(platform::is_down);
        }
    }
    PAUSED.store(false, Ordering::Relaxed);
}

/// Install the hook. Events go straight to the controller, stamped with the
/// time they were observed.
pub fn start(spec: HotkeySpec, screen: Option<HotkeySpec>, tx: UnboundedSender<CtlMsg>) -> Result<(), String> {
    set_spec(spec, screen);
    EVENTS.set(tx).map_err(|_| "hook już działa".to_string())?;
    platform::spawn_hook_thread()
}

/// Matcher step shared by the platform hook. Never blocks: if the settings
/// thread holds the lock, the key passes through untouched.
#[cfg_attr(not(windows), allow(dead_code))]
fn handle_key(code: u32, down: bool, sync: impl Fn(&mut KeyMatcher)) -> bool {
    let Ok(mut guard) = DICTATION.try_lock() else { return false };
    let mut screen_guard = SCREEN.try_lock().ok();
    let generation = DICTATION_GENERATION.load(Ordering::SeqCst);
    let screen_generation = SCREEN_GENERATION.load(Ordering::SeqCst);
    if PAUSED.load(Ordering::SeqCst) {
        return false;
    }
    let Some(matcher) = guard.as_mut() else { return false };
    if down {
        sync(matcher);
    }
    let decision = matcher.on_key(code, down, RECORDING.load(Ordering::Relaxed));
    if let (Some(event), Some(tx)) = (decision.event, EVENTS.get()) {
        let _ = tx.send(CtlMsg::Key((event, Instant::now(), generation)));
    }
    if let Some(screen) = screen_guard.as_deref_mut().and_then(Option::as_mut) {
        if down {
            sync(screen);
        }
        let toggle = screen.on_key(code, down, false);
        if let (Some(KeyEvent::Pressed), Some(tx)) = (toggle.event, EVENTS.get()) {
            let _ = tx.send(CtlMsg::Screen(screen_generation));
        }
        return decision.swallow || toggle.swallow;
    }
    decision.swallow
}

#[cfg(windows)]
mod platform {
    use std::ptr::{null, null_mut};
    use std::sync::atomic::Ordering;

    use hyperrust_core::hotkey::KeyMatcher;
    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageW, SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, KBDLLHOOKSTRUCT,
        LLKHF_INJECTED, MSG, WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
    };

    use super::{handle_key, PAUSED};

    pub fn is_down(code: u32) -> bool {
        // SAFETY: plain Win32 query without pointers.
        unsafe { GetAsyncKeyState(code as i32) < 0 }
    }

    /// Re-read the physical key state so key-ups lost while the workstation
    /// was locked cannot leave a key stuck.
    fn resync(m: &mut KeyMatcher, current: u32) {
        m.resync(current, is_down);
    }

    unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 && !PAUSED.load(Ordering::Relaxed) {
            // SAFETY: for WH_KEYBOARD_LL with HC_ACTION, lparam points to a KBDLLHOOKSTRUCT.
            let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            // Our own Ctrl+V (and other injected input) must never trigger the shortcut.
            if info.flags & LLKHF_INJECTED == 0 {
                let down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
                let vk_code = info.vkCode;
                if handle_key(vk_code, down, |m| resync(m, vk_code)) {
                    return 1;
                }
            }
        }
        // SAFETY: forwarding the unmodified hook arguments.
        unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
    }

    pub fn spawn_hook_thread() -> Result<(), String> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("hyperrust-hotkey".into())
            .spawn(move || {
                // SAFETY: standard hook installation; the message loop below keeps
                // the hook alive for the lifetime of the process.
                unsafe {
                    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                    let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), GetModuleHandleW(null()), 0);
                    if hook.is_null() {
                        let _ = ready_tx.send(Err("SetWindowsHookExW nie powiódł się".to_string()));
                        return;
                    }
                    let _ = ready_tx.send(Ok(()));
                    let mut msg: MSG = std::mem::zeroed();
                    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {}
                    UnhookWindowsHookEx(hook);
                }
            })
            .map_err(|e| e.to_string())?;
        ready_rx.recv().map_err(|e| e.to_string())?
    }
}

#[cfg(not(windows))]
mod platform {
    pub fn is_down(_: u32) -> bool { false }

    pub fn spawn_hook_thread() -> Result<(), String> {
        tracing::warn!("globalny skrót działa tylko w Windows");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperrust_core::hotkey::vk;

    #[test]
    fn screen_toggle_fires_once_per_press_and_respects_capture_pause() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(EVENTS.set(tx).is_ok());
        set_spec(
            HotkeySpec::parse("Ctrl+Shift+Space").unwrap(),
            Some(HotkeySpec::parse("Ctrl+Shift+F9").unwrap()),
        );
        let key = |code, down| handle_key(code, down, |_| {});
        let f9 = vk::F1 + 8;
        key(vk::LCONTROL, true);
        key(vk::LSHIFT, true);
        for _ in 0..2 {
            assert!(key(f9, true));
            assert!(key(f9, true));
            assert!(key(f9, false));
            assert!(matches!(rx.try_recv(), Ok(CtlMsg::Screen(id)) if current_screen_press(id)));
            assert!(rx.try_recv().is_err());
        }
        assert!(key(vk::SPACE, true));
        let CtlMsg::Key((KeyEvent::Pressed, _, id)) = rx.try_recv().unwrap() else { panic!() };
        let old = SCREEN_GENERATION.load(Ordering::SeqCst);
        set_screen(None);
        assert!(!current_screen_press(old));
        assert!(current_dictation_press(id));
        assert!(key(vk::SPACE, false));
        assert!(matches!(rx.try_recv(), Ok(CtlMsg::Key((KeyEvent::Released, _, up))) if up == id));
        assert!(key(vk::SPACE, true));
        set_paused(true);
        set_paused(false);
        assert!(matches!(rx.try_recv(), Ok(CtlMsg::Key((_, _, old))) if !current_dictation_press(old)));
        assert!(!key(f9, true));
        assert!(matches!(rx.try_recv(), Ok(CtlMsg::CaptureShortcut)));
        assert!(rx.try_recv().is_err());
        key(vk::LCONTROL, true);
        key(vk::LSHIFT, true);
        assert!(key(vk::SPACE, true));
        set_spec(HotkeySpec::parse("Ctrl+F8").unwrap(), Some(HotkeySpec::parse("Ctrl+Shift+Space").unwrap()));
        assert!(matches!(rx.try_recv(), Ok(CtlMsg::Key((_, _, old))) if !current_dictation_press(old)));
        key(vk::SPACE, false);
        key(vk::LCONTROL, true);
        key(vk::LSHIFT, true);
        assert!(key(vk::SPACE, true));
        let screen = HotkeySpec::parse("Ctrl+Shift+Space").unwrap();
        set_spec(HotkeySpec::parse("Alt+F8").unwrap(), Some(screen));
        assert!(matches!(rx.try_recv(), Ok(CtlMsg::Screen(id)) if current_screen_press(id)));
        set_screen(None);
        set_spec(HotkeySpec::parse("Ctrl+F8").unwrap(), None);
        assert!(SCREEN.lock().unwrap().is_none());
    }
}
