use std::cell::Cell;

use windows::Win32::{
  Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM},
  UI::{
    Input::KeyboardAndMouse::{
      GetKeyState, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL,
      VK_RMENU, VK_RSHIFT, VK_RWIN,
    },
    WindowsAndMessaging::{
      CallNextHookEx, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK,
      KBDLLHOOKSTRUCT, WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
    },
  },
};

use crate::{Dispatcher, Key, KeyCode};

/// Callback stored in [`HOOK`] for intercepting keyboard events.
type HookCallback = Box<dyn Fn(KeyEvent) -> bool>;

thread_local! {
  /// Stores the hook callback for the current thread.
  ///
  /// The hook callback is called for every keyboard event and returns
  /// `true` if the event should be intercepted.
  static HOOK: Cell<Option<HookCallback>> = Cell::default();
  static SWITCHER: Cell<bool> = const { Cell::new(false) };
}

/// A key event received from the keyboard hook.
#[derive(Clone, Debug)]
pub struct KeyEvent {
  /// The key that was pressed or released.
  pub key: Key,

  /// Key code that generated this event.
  #[allow(dead_code)]
  pub key_code: KeyCode,

  /// Whether the event is for a key press or release.
  pub is_keypress: bool,
}

impl KeyEvent {
  /// Gets whether the specified key is currently pressed.
  #[allow(clippy::unused_self)]
  pub fn is_key_down(&self, key: Key) -> bool {
    match key {
      Key::Cmd | Key::Win => {
        Self::is_key_down_raw(VK_LWIN.0)
          || Self::is_key_down_raw(VK_RWIN.0)
      }
      Key::Alt => {
        Self::is_key_down_raw(VK_LMENU.0)
          || Self::is_key_down_raw(VK_RMENU.0)
      }
      Key::Ctrl => {
        Self::is_key_down_raw(VK_LCONTROL.0)
          || Self::is_key_down_raw(VK_RCONTROL.0)
      }
      Key::Shift => {
        Self::is_key_down_raw(VK_LSHIFT.0)
          || Self::is_key_down_raw(VK_RSHIFT.0)
      }
      _ => {
        if let Ok(key_code) = KeyCode::try_from(key) {
          Self::is_key_down_raw(key_code.0)
        } else {
          false
        }
      }
    }
  }

  /// Gets whether the specified key is currently down using the raw key
  /// code.
  fn is_key_down_raw(key: u16) -> bool {
    // SAFETY: GetKeyState only reads the thread's keyboard state. The
    // sign bit of its SHORT result denotes a pressed key.
    unsafe { GetKeyState(key.into()) < 0 }
  }
}

/// A system-wide low-level keyboard hook.
#[derive(Debug)]
pub struct KeyboardHook {
  registration: Option<usize>,
  dispatcher: Dispatcher,
}

struct KeyboardRegistration(HHOOK);

impl Drop for KeyboardRegistration {
  fn drop(&mut self) {
    HOOK.with(Cell::take);
    SWITCHER.with(|state| state.set(false));
    if let Err(error) = unsafe { UnhookWindowsHookEx(self.0) } {
      tracing::warn!(%error, "Failed to unregister Windows keyboard hook");
    }
  }
}

impl KeyboardHook {
  /// Creates an instance of `KeyboardHook`.
  ///
  /// The callback is called for every keyboard event and returns `true` if
  /// the event should be intercepted.
  pub fn new<F>(
    callback: F,
    dispatcher: &Dispatcher,
  ) -> crate::Result<Self>
  where
    F: Fn(KeyEvent) -> bool + Send + Sync + 'static,
  {
    let owner = dispatcher.clone();
    let registration = dispatcher.dispatch_sync(move || {
      let exists = HOOK.with(|state| {
        let callback = state.take();
        let exists = callback.is_some();
        state.set(callback);
        exists
      });
      if exists {
        return Err(crate::Error::Platform(
          "A keyboard hook is already registered.".into(),
        ));
      }
      let handle = unsafe {
        SetWindowsHookExW(
          WH_KEYBOARD_LL,
          Some(Self::hook_proc),
          HINSTANCE::default(),
          0,
        )
      }?;
      HOOK.with(|state| state.set(Some(Box::new(callback))));
      owner.retain_event_loop_resource(KeyboardRegistration(handle))
    })??;

    Ok(Self {
      registration: Some(registration),
      dispatcher: dispatcher.clone(),
    })
  }

  /// Terminates the keyboard hook by unregistering it.
  pub fn terminate(&mut self) -> crate::Result<()> {
    if let Some(registration) = self.registration.take() {
      self.dispatcher.release_event_loop_resource(registration)?;
    }
    Ok(())
  }

  /// Hook procedure for keyboard events.
  ///
  /// For use with `SetWindowsHookExW`.
  extern "system" fn hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
  ) -> LRESULT {
    // If the code is less than zero, the hook procedure must pass the hook
    // notification directly to other applications.
    if code != 0 {
      return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    // Get struct with the keyboard input event.
    let input = unsafe { *(lparam.0 as *const KBDLLHOOKSTRUCT) };

    #[allow(clippy::cast_possible_truncation)]
    let key_code = KeyCode(input.vkCode as u16);
    #[allow(clippy::cast_possible_truncation)]
    let is_keypress =
      wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN;

    let Ok(key) = Key::try_from(key_code) else {
      return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    };

    let key_event = KeyEvent {
      key,
      key_code,
      is_keypress,
    };
    let navigation = is_keypress
      && ((matches!(input.vkCode, 0x09 | 0x1b)
        && key_event.is_key_down(Key::Alt))
        || ((0x30..=0x39).contains(&input.vkCode)
          && key_event.is_key_down(Key::Win)));

    let should_intercept = HOOK.with(|state| {
      if let Some(callback) = state.take() {
        let result = callback(key_event);
        state.set(Some(callback));
        result
      } else {
        false
      }
    });

    if should_intercept {
      return LRESULT(1);
    }

    // Exclude injected input, including automation; only shell gestures
    // that were not consumed by a WM binding authorize external focus.
    if input.flags.0 & 0x10 == 0 {
      if navigation {
        SWITCHER.with(|armed| armed.set(true));
        super::focus_intent::navigation(input.time);
      } else if !is_keypress
        && matches!(input.vkCode, 0xa4 | 0xa5 | 0x5b | 0x5c)
      {
        if SWITCHER.with(|armed| armed.replace(false)) {
          super::focus_intent::navigation(input.time);
        }
      }
    }

    unsafe { CallNextHookEx(None, code, wparam, lparam) }
  }
}

impl Drop for KeyboardHook {
  fn drop(&mut self) {
    let _ = self.terminate();
  }
}
