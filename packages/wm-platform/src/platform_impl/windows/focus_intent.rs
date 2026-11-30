//! Short-lived evidence of shell navigation. This is a heuristic, not an
//! OS guarantee about which process caused foreground activation.
use std::{
  sync::Mutex,
  time::{Duration, Instant},
};

use windows::Win32::{
  Foundation::{HWND, POINT},
  UI::WindowsAndMessaging::{
    GetAncestor, GetClassNameW, GetCursorPos, WindowFromPoint, GA_ROOT,
  },
};

#[derive(Clone, Copy)]
struct Token {
  time: u32,
  target: Option<isize>,
  recorded_at: Instant,
}
static TOKEN: Mutex<Option<Token>> = Mutex::new(None);

/// Records a navigation gesture without storing typed keys.
pub(super) fn navigation(time: u32) {
  if let Ok(mut token) = TOKEN.lock() {
    *token = Some(Token {
      time,
      target: None,
      recorded_at: Instant::now(),
    });
  }
}

/// Records the clicked top-level window, or one shell activation.
pub(super) fn click(time: u32) {
  let mut point = POINT::default();
  // SAFETY: point is writable; returned handles are only queried.
  let target = unsafe {
    if GetCursorPos(&mut point).is_err() {
      return;
    }
    GetAncestor(WindowFromPoint(point), GA_ROOT)
  };
  if target.0 == 0 {
    return;
  }
  if let Ok(mut token) = TOKEN.lock() {
    *token = Some(Token {
      time,
      target: (!is_shell(target)).then_some(target.0),
      recorded_at: Instant::now(),
    });
  }
}

/// Recognizes shell surfaces that can activate a different application.
fn is_shell(window: HWND) -> bool {
  let mut class = [0u16; 128];
  // SAFETY: class is a valid writable buffer, and the API accepts HWND.
  let len = unsafe { GetClassNameW(window, &mut class) };
  matches!(
    String::from_utf16_lossy(&class[..len.max(0) as usize]).as_str(),
    "Shell_TrayWnd"
      | "Shell_SecondaryTrayWnd"
      | "TaskListThumbnailWnd"
      | "MultitaskingViewFrame"
      | "XamlExplorerHostIslandWindow"
  )
}

/// Matches a recent gesture, including wrapping native timestamps.
fn matches(token: Token, target: isize, time: u32) -> bool {
  time.wrapping_sub(token.time) <= 500
    && token.target.is_none_or(|clicked| clicked == target)
}

/// Consumes evidence once, using event occurrence time rather than queue
/// delay.
pub(super) fn consume(target: HWND, time: u32) -> bool {
  let Ok(mut slot) = TOKEN.lock() else {
    return false;
  };
  // Expire storage too: the native counter wraps after 49.7 days.
  if slot.is_some_and(|token| {
    token.recorded_at.elapsed() > Duration::from_secs(2)
  }) {
    *slot = None;
  }
  if is_shell(target) {
    // Let the switcher hold foreground without consuming the gesture
    // intended for its eventual application selection.
    return slot.is_some_and(|token| matches(token, target.0, time));
  }
  take_matching(&mut slot, target.0, time)
}

/// Consumes a matching token; duplicates cannot reuse authorization.
fn take_matching(
  slot: &mut Option<Token>,
  target: isize,
  time: u32,
) -> bool {
  if slot.is_some_and(|token| matches(token, target, time)) {
    *slot = None;
    true
  } else {
    false
  }
}

/// Maps Windows' wrapping millisecond timestamp onto the monotonic clock.
pub(super) fn occurred_at(time: u32) -> Instant {
  // SAFETY: GetTickCount does not take pointers or modify process state.
  let now_tick =
    unsafe { windows::Win32::System::SystemInformation::GetTickCount() };
  Instant::now()
    - Duration::from_millis(u64::from(now_tick.wrapping_sub(time)))
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn gesture_is_consumed_only_once_by_the_matching_target() {
    let mut slot = Some(Token {
      time: 100,
      target: Some(10),
      recorded_at: Instant::now(),
    });
    assert!(!take_matching(&mut slot, 11, 120));
    assert!(take_matching(&mut slot, 10, 120));
    assert!(!take_matching(&mut slot, 10, 120));
  }
  #[test]
  fn token_is_target_bound_and_expires() {
    let token = Token {
      time: 1000,
      target: Some(10),
      recorded_at: Instant::now(),
    };
    assert!(matches(token, 10, 1050));
    assert!(!matches(token, 11, 1050));
    assert!(!matches(token, 10, 999));
    assert!(!matches(token, 10, 1501));
  }
  #[test]
  fn timestamps_wrap_without_accepting_older_events() {
    let token = Token {
      time: u32::MAX - 10,
      target: None,
      recorded_at: Instant::now(),
    };
    assert!(matches(token, 10, 20));
    assert!(!matches(token, 10, u32::MAX - 20));
  }
}
