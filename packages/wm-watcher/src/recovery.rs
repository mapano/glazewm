use std::collections::BTreeMap;

use wm_common::{ContainerDto, WindowsData, WmEvent};
use wm_platform::{
  NativeWindow, NativeWindowWindowsExt, WindowRecoveryEffect,
};

#[derive(Default)]
pub(crate) struct RecoveryState {
  pub(crate) handles: BTreeMap<isize, u128>,
  sequence: u64,
}

impl RecoveryState {
  pub(crate) fn replace(&mut self, snapshot: WindowsData) -> bool {
    if snapshot.event_sequence < self.sequence {
      return false;
    }
    self.handles = snapshot
      .windows
      .into_iter()
      .filter_map(|window| match window {
        ContainerDto::Window(window) => {
          Some((window.handle, window.id.as_u128()))
        }
        _ => None,
      })
      .collect();
    self.sequence = snapshot.event_sequence;
    true
  }

  /// Returns true only for a newly observed graceful shutdown.
  pub(crate) fn apply(&mut self, sequence: u64, event: WmEvent) -> bool {
    // Shutdown is never represented by a window snapshot. A buffered
    // shutdown still matters even if its sequence is in that snapshot.
    if matches!(event, WmEvent::ApplicationExiting) {
      return true;
    }
    if (sequence != 0 || self.sequence != 0) && sequence <= self.sequence {
      return false;
    }
    self.sequence = sequence;
    match event {
      WmEvent::WindowManaged {
        managed_window: ContainerDto::Window(window),
      } => {
        self.handles.insert(window.handle, window.id.as_u128());
      }
      WmEvent::WindowUnmanaged {
        unmanaged_id,
        unmanaged_handle,
      } => {
        if self.handles.get(&unmanaged_handle)
          == Some(&unmanaged_id.as_u128())
        {
          self.handles.remove(&unmanaged_handle);
        }
      }
      _ => {}
    }
    false
  }
}

#[derive(Clone, Copy)]
struct Target {
  handle: isize,
  id: u128,
}

struct Pending {
  target: Target,
  effects: Vec<WindowRecoveryEffect>,
}

pub(crate) struct Recovery {
  windows: Vec<Pending>,
  preferred_home: Option<u128>,
  home: Option<u128>,
  entered_home: bool,
}

trait Desktop {
  fn tag(&self, handle: isize) -> Option<u128>;
  fn owner(&self, handle: isize) -> Option<u128>;
  fn current(&self) -> Option<u128>;
  fn switch_to(&mut self, home: u128) -> anyhow::Result<()>;
  fn apply(
    &mut self,
    handle: isize,
    effect: WindowRecoveryEffect,
  ) -> anyhow::Result<()>;
  fn clear_tag(&mut self, target: Target);
}

pub(crate) struct Windows;

impl Desktop for Windows {
  fn tag(&self, handle: isize) -> Option<u128> {
    wm_platform::window_recovery_id(&NativeWindow::from_handle(handle))
  }
  fn owner(&self, handle: isize) -> Option<u128> {
    wm_platform::window_native_desktop(&NativeWindow::from_handle(handle))
      .ok()
  }
  fn current(&self) -> Option<u128> {
    wm_platform::current_native_desktop().ok()
  }
  fn switch_to(&mut self, home: u128) -> anyhow::Result<()> {
    Ok(wm_platform::switch_native_desktop(home)?)
  }
  fn apply(
    &mut self,
    handle: isize,
    effect: WindowRecoveryEffect,
  ) -> anyhow::Result<()> {
    Ok(effect.apply(&NativeWindow::from_handle(handle))?)
  }
  fn clear_tag(&mut self, target: Target) {
    wm_platform::clear_window_recovery(
      &NativeWindow::from_handle(target.handle),
      target.id,
    );
  }
}

impl Recovery {
  pub(crate) fn new(
    state: RecoveryState,
    preferred_home: Option<u128>,
  ) -> Self {
    Self {
      windows: state
        .handles
        .into_iter()
        .map(|(handle, id)| Pending {
          target: Target { handle, id },
          effects: WindowRecoveryEffect::ALL.to_vec(),
        })
        .collect(),
      preferred_home,
      home: None,
      entered_home: false,
    }
  }

  pub(crate) fn attempt(&mut self) -> usize {
    self.restore(&mut Windows)
  }

  fn restore(&mut self, desktop: &mut impl Desktop) -> usize {
    self.windows.retain(|pending| {
      desktop.tag(pending.target.handle) == Some(pending.target.id)
    });
    if self.windows.is_empty() {
      return 0;
    }
    let Some(current) = desktop.current() else {
      return self.windows.len();
    };
    if self.home.is_none() {
      let owners: Vec<_> = self
        .windows
        .iter()
        .filter_map(|pending| desktop.owner(pending.target.handle))
        .collect();
      self.home = self
        .preferred_home
        .filter(|preferred| owners.contains(preferred))
        .or_else(|| owners.contains(&current).then_some(current))
        .or_else(|| owners.first().copied());
    }
    let Some(home) = self.home else {
      return self.windows.len();
    };
    if current != home && !self.entered_home {
      if let Err(error) = desktop.switch_to(home) {
        tracing::debug!(%error, "Recovery desktop temporarily unavailable");
      }
    }
    if desktop.current() != Some(home) {
      return self.windows.len();
    }
    self.entered_home = true;
    self
      .windows
      .retain_mut(|pending| pending.restore(desktop, home));
    self.windows.len()
  }
}

impl Pending {
  /// Returns whether any effects still need an attempt.
  fn restore(&mut self, desktop: &mut impl Desktop, home: u128) -> bool {
    let target = self.target;
    if desktop
      .owner(target.handle)
      .is_some_and(|owner| owner != home)
    {
      return false;
    }
    self.effects.retain(|effect| {
      if !target.is_current(desktop, home) {
        return true;
      }
      match desktop.apply(target.handle, *effect) {
        Ok(()) => false,
        Err(error) => {
          tracing::debug!(?effect, %error, id = target.id, "Recovery effect will be retried");
          true
        }
      }
    });
    if self.effects.is_empty() && target.is_current(desktop, home) {
      desktop.clear_tag(target);
    }
    !self.effects.is_empty()
  }
}

impl Target {
  fn is_current(self, desktop: &impl Desktop, home: u128) -> bool {
    desktop.tag(self.handle) == Some(self.id)
      && desktop.owner(self.handle) == Some(home)
      && desktop.current() == Some(home)
  }
}

#[cfg(test)]
mod tests {
  use WindowRecoveryEffect::*;

  use super::*;

  #[derive(Default)]
  struct Shell {
    tags: BTreeMap<isize, u128>,
    desktop: Option<u128>,
    owner: Option<u128>,
    taskbar_ready: bool,
    recycle_on: Option<WindowRecoveryEffect>,
    actions: Vec<(isize, WindowRecoveryEffect)>,
    switches: Vec<u128>,
  }

  impl Desktop for Shell {
    fn tag(&self, handle: isize) -> Option<u128> {
      self.tags.get(&handle).copied()
    }
    fn owner(&self, _: isize) -> Option<u128> {
      self.owner
    }
    fn current(&self) -> Option<u128> {
      self.desktop
    }
    fn switch_to(&mut self, home: u128) -> anyhow::Result<()> {
      self.switches.push(home);
      self.desktop = Some(home);
      Ok(())
    }
    fn apply(
      &mut self,
      handle: isize,
      effect: WindowRecoveryEffect,
    ) -> anyhow::Result<()> {
      self.actions.push((handle, effect));
      if self.recycle_on == Some(effect) {
        self.tags.insert(handle, 222);
      }
      anyhow::ensure!(
        effect != Taskbar || self.taskbar_ready,
        "Explorer offline"
      );
      Ok(())
    }
    fn clear_tag(&mut self, target: Target) {
      assert_eq!(self.tags.remove(&target.handle), Some(target.id));
    }
  }

  #[test]
  fn crash_restores_only_verified_windows_on_their_own_desktop() {
    let snapshot = RecoveryState {
      handles: [(1, 11), (2, 22), (3, 33)].into(),
      sequence: 10,
    };
    let mut recovery = Recovery::new(snapshot, Some(99));
    let mut shell = Shell {
      // 2 was reused, 3 was already recovered by normal shutdown.
      tags: [(1, 11), (2, 999)].into(),
      desktop: Some(12),
      owner: Some(10),
      taskbar_ready: true,
      ..Default::default()
    };
    assert_eq!(recovery.restore(&mut shell), 0);
    assert_eq!(shell.switches, [10]);
    assert_eq!(
      shell.actions,
      [
        (1, Uncloak),
        (1, Show),
        (1, Taskbar),
        (1, Border),
        (1, Opacity)
      ]
    );
    assert_eq!(shell.tags, [(2, 999)].into());
  }

  #[test]
  fn recovery_waits_for_explorer_and_retries_only_the_failed_effect() {
    let snapshot = RecoveryState {
      handles: [(1, 11)].into(),
      sequence: 10,
    };
    let mut recovery = Recovery::new(snapshot, None);
    let mut shell = Shell {
      tags: [(1, 11)].into(),
      owner: Some(10),
      ..Default::default()
    };
    assert_eq!(recovery.restore(&mut shell), 1);
    assert!(shell.actions.is_empty());
    shell.desktop = Some(10);
    assert_eq!(recovery.restore(&mut shell), 1);
    assert_eq!(
      shell.actions,
      [
        (1, Uncloak),
        (1, Show),
        (1, Taskbar),
        (1, Border),
        (1, Opacity)
      ]
    );
    shell.taskbar_ready = true;
    assert_eq!(recovery.restore(&mut shell), 0);
    assert_eq!(shell.actions.len(), 6);
    assert_eq!(shell.actions[5], (1, Taskbar));
    assert!(shell.tags.is_empty());
  }

  #[test]
  fn handle_reuse_during_recovery_stops_subsequent_writes() {
    let snapshot = RecoveryState {
      handles: [(1, 11)].into(),
      sequence: 10,
    };
    let mut recovery = Recovery::new(snapshot, Some(10));
    let mut shell = Shell {
      tags: [(1, 11)].into(),
      desktop: Some(10),
      owner: Some(10),
      recycle_on: Some(Uncloak),
      ..Default::default()
    };
    recovery.restore(&mut shell);
    assert_eq!(recovery.restore(&mut shell), 0);
    assert_eq!(shell.actions, [(1, Uncloak)]);
    assert_eq!(shell.tags, [(1, 222)].into());
  }
}
