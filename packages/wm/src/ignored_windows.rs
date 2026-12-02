//! Ignore decisions belong to a window lifetime, never just a recycled
//! HWND.
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
use wm_platform::{NativeWindow, WindowId};

use crate::events::window_lifecycle::Lifetime;

#[derive(Clone)]
struct Entry {
  window: NativeWindow,
  identity: Option<String>,
  class: Option<String>,
}

#[derive(Clone, Default)]
pub struct IgnoredWindows(Vec<Entry>);

impl IgnoredWindows {
  pub fn push(&mut self, window: NativeWindow) {
    self.remove_id(window.id());
    let identity = window.process_identity();
    let class = window_class(&window);
    self.0.push(Entry {
      window,
      identity,
      class,
    });
  }

  pub fn contains(&self, window: &NativeWindow) -> bool {
    let Some(entry) = self.0.iter().find(|entry| entry.window == *window)
    else {
      return false;
    };
    #[cfg(target_os = "windows")]
    return same_incarnation(
      entry.identity.as_deref(),
      entry.class.as_deref(),
      window.process_identity().as_deref(),
      window_class(window).as_deref(),
    );
    #[cfg(not(target_os = "windows"))]
    return true;
  }

  pub fn retain(&mut self, mut keep: impl FnMut(&NativeWindow) -> bool) {
    self.0.retain(|entry| keep(&entry.window));
  }

  pub fn remove_id(&mut self, id: WindowId) {
    self.0.retain(|entry| entry.window.id() != id);
  }

  pub(crate) fn prune_destroyed(
    &mut self,
    id: WindowId,
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    mut observe: impl FnMut(&NativeWindow) -> Lifetime,
  ) {
    #[cfg(target_os = "windows")]
    self.0.retain(|entry| {
      if entry.window.id() != id {
        return true;
      }
      let lifetime = observe(&entry.window);
      !matches!(lifetime, Lifetime::Closed)
        && !lifetime.proves_replacement(
          entry.identity.as_deref(),
          entry.class.as_deref(),
        )
    });
    #[cfg(not(target_os = "windows"))]
    {
      let _ = observe;
      self.remove_id(id);
    }
  }
}

fn window_class(window: &NativeWindow) -> Option<String> {
  #[cfg(target_os = "windows")]
  {
    window.class_name().ok()
  }
  #[cfg(not(target_os = "windows"))]
  {
    let _ = window;
    None
  }
}

fn same_incarnation(
  old_process: Option<&str>,
  old_class: Option<&str>,
  process: Option<&str>,
  class: Option<&str>,
) -> bool {
  old_process.is_some()
    && old_class.is_some()
    && old_process == process
    && old_class == class
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn recycled_handle_cannot_inherit_another_process_or_helper_ignore() {
    assert!(same_incarnation(
      Some("old:started"),
      Some("main"),
      Some("old:started"),
      Some("main")
    ));
    assert!(!same_incarnation(
      Some("old:started"),
      Some("main"),
      Some("new:started"),
      Some("main")
    ));
    assert!(!same_incarnation(
      Some("old:started"),
      Some("helper"),
      Some("old:started"),
      Some("main")
    ));
    assert!(!same_incarnation(None, Some("main"), None, Some("main")));
    assert!(!same_incarnation(
      Some("old:started"),
      Some("main"),
      None,
      Some("main")
    ));
  }

  #[test]
  fn destruction_removes_only_the_destroyed_window_even_before_native_cleanup(
  ) {
    let a = NativeWindow::mock_with_id(1001);
    let b = NativeWindow::mock_with_id(1002);
    let mut ignored = IgnoredWindows(vec![
      Entry {
        window: a.clone(),
        identity: Some("process".into()),
        class: Some("main".into()),
      },
      Entry {
        window: b.clone(),
        identity: Some("process".into()),
        class: Some("main".into()),
      },
    ]);
    #[cfg(target_os = "windows")]
    {
      ignored.prune_destroyed(a.id(), |_| Lifetime::Live {
        process: Some("process".into()),
        class: Some("main".into()),
      });
      assert_eq!(ignored.0.len(), 2);
    }
    ignored.prune_destroyed(a.id(), |_| Lifetime::Closed);
    assert_eq!(ignored.0.len(), 1);
    assert_eq!(ignored.0[0].window, b);
  }
}
