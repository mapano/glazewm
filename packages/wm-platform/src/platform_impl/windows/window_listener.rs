use std::cell::RefCell;

use tokio::sync::mpsc;
use windows::Win32::{
  Foundation::HWND,
  UI::{
    Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
    WindowsAndMessaging::{
      EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
      EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE,
      EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND,
      EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART,
      EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZESTART, OBJID_WINDOW,
      WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
    },
  },
};

use super::NativeWindow;
use crate::{Dispatcher, WindowEvent, WindowId};

thread_local! {
  /// Sender for window events. For use with hook procedure.
  static EVENT_TX: RefCell<Option<mpsc::UnboundedSender<WindowEvent>>> = const { RefCell::new(None) };
}

/// Platform-specific implementation of [`WindowEventNotification`].
#[derive(Clone, Debug)]
pub struct WindowEventNotificationInner {
  pub focus: crate::FocusEvidence,
}

/// Platform-specific implementation of [`WindowListener`].
#[derive(Debug)]
pub(crate) struct WindowListener {
  registration: Option<usize>,
  dispatcher: Dispatcher,
}

struct WindowHooks(Vec<HWINEVENTHOOK>);

impl Drop for WindowHooks {
  fn drop(&mut self) {
    EVENT_TX.with(|sender| sender.take());
    for handle in self.0.drain(..) {
      if !unsafe { UnhookWinEvent(handle) }.as_bool() {
        tracing::warn!("Failed to unregister a Windows event hook");
      }
    }
  }
}

impl WindowListener {
  /// Implements [`WindowListener::new`].
  pub(crate) fn new(
    event_tx: mpsc::UnboundedSender<WindowEvent>,
    dispatcher: &Dispatcher,
  ) -> crate::Result<Self> {
    let owner = dispatcher.clone();
    let registration = dispatcher.dispatch_sync(move || {
      if EVENT_TX.with(|sender| sender.borrow().is_some()) {
        return Err(crate::Error::Platform(
          "Window event sender already set.".into(),
        ));
      }
      EVENT_TX.with(|sender| sender.replace(Some(event_tx)));
      let hooks = Self::hook_win_events()?;
      owner.retain_event_loop_resource(hooks)
    })??;

    Ok(Self {
      registration: Some(registration),
      dispatcher: dispatcher.clone(),
    })
  }

  /// Implements [`WindowListener::terminate`].
  pub(crate) fn terminate(&mut self) {
    if let Some(registration) = self.registration.take() {
      let _ = self.dispatcher.release_event_loop_resource(registration);
    }
  }

  /// Creates several window event hooks via `SetWinEventHook`.
  ///
  /// Separate hooks are created per event range, which is more performant
  /// than a single hook covering all events.
  fn hook_win_events() -> crate::Result<WindowHooks> {
    let event_ranges = [
      (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
      (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
      (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND),
      (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
      (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE),
      (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
    ];

    let mut hooks = WindowHooks(Vec::new());
    for (min, max) in event_ranges {
      // Create a window hook for the event range.
      let hook_handle = unsafe {
        SetWinEventHook(
          min,
          max,
          None,
          Some(Self::window_event_proc),
          0,
          0,
          WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
      };

      if hook_handle.is_invalid() {
        return Err(crate::Error::Platform(
          "Failed to set window event hook.".to_string(),
        ));
      }

      hooks.0.push(hook_handle);
    }
    Ok(hooks)
  }

  /// Callback passed to `SetWinEventHook`.
  ///
  /// This function is called on selected window events, and forwards them
  /// through an MPSC channel.
  extern "system" fn window_event_proc(
    _hook: HWINEVENTHOOK,
    event_type: u32,
    handle: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
  ) {
    // Check whether the event is associated with a window object rather
    // than a UI control.
    let is_window_event =
      id_object == OBJID_WINDOW.0 && id_child == 0 && handle != HWND(0);

    if !is_window_event {
      return;
    }

    let Some(event_tx) = EVENT_TX.with(|sender| sender.borrow().clone())
    else {
      return;
    };

    let notification = crate::WindowEventNotification(
      (event_type == EVENT_SYSTEM_FOREGROUND).then(|| {
        WindowEventNotificationInner {
          focus: crate::FocusEvidence {
            occurred_at: super::focus_intent::occurred_at(_event_time),
            user_activation: super::focus_intent::consume(
              handle,
              _event_time,
            ),
          },
        }
      }),
    );

    let event = match event_type {
      EVENT_OBJECT_DESTROY => WindowEvent::Destroyed {
        window_id: WindowId(handle.0),
        notification,
      },
      EVENT_SYSTEM_FOREGROUND => WindowEvent::Focused {
        window: NativeWindow::new(handle.0).into(),
        notification,
      },
      EVENT_OBJECT_HIDE => WindowEvent::Hidden {
        window: NativeWindow::new(handle.0).into(),
        is_cloak_event: false,
        notification,
      },
      EVENT_OBJECT_CLOAKED => WindowEvent::Hidden {
        window: NativeWindow::new(handle.0).into(),
        is_cloak_event: true,
        notification,
      },
      EVENT_OBJECT_LOCATIONCHANGE => WindowEvent::MovedOrResized {
        window: NativeWindow::new(handle.0).into(),
        is_interactive_start: false,
        is_interactive_end: false,
        notification,
      },
      EVENT_SYSTEM_MINIMIZESTART => WindowEvent::Minimized {
        window: NativeWindow::new(handle.0).into(),
        notification,
      },
      EVENT_SYSTEM_MINIMIZEEND => WindowEvent::MinimizeEnded {
        window: NativeWindow::new(handle.0).into(),
        notification,
      },
      EVENT_SYSTEM_MOVESIZESTART => WindowEvent::MovedOrResized {
        window: NativeWindow::new(handle.0).into(),
        is_interactive_start: true,
        is_interactive_end: false,
        notification,
      },
      EVENT_SYSTEM_MOVESIZEEND => WindowEvent::MovedOrResized {
        window: NativeWindow::new(handle.0).into(),
        is_interactive_start: false,
        is_interactive_end: true,
        notification,
      },
      EVENT_OBJECT_SHOW => WindowEvent::Shown {
        window: NativeWindow::new(handle.0).into(),
        is_cloak_event: false,
        notification,
      },
      EVENT_OBJECT_UNCLOAKED => WindowEvent::Shown {
        window: NativeWindow::new(handle.0).into(),
        is_cloak_event: true,
        notification,
      },
      EVENT_OBJECT_NAMECHANGE => WindowEvent::TitleChanged {
        window: NativeWindow::new(handle.0).into(),
        notification,
      },
      _ => return,
    };

    if let Err(err) = event_tx.send(event) {
      tracing::warn!("Failed to send window event: {}.", err);
    }
  }
}

impl Drop for WindowListener {
  fn drop(&mut self) {
    self.terminate();
  }
}
