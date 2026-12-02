use std::{
  any::Any,
  cell::RefCell,
  collections::{HashMap, VecDeque},
  rc::Rc,
  sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex, PoisonError,
  },
  thread::{self, ThreadId},
};

use windows::{
  core::w,
  Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
      GetMessageW, PostMessageW, RegisterClassW, RegisterWindowMessageW,
      TranslateMessage, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, MSG,
      WINDOW_EX_STYLE, WNDCLASSW, WNDPROC, WS_OVERLAPPEDWINDOW,
    },
  },
};

use crate::{DispatchFn, Dispatcher, WndProcCallback};

thread_local! {
  /// Custom message ID for dispatching closures to be run on the event
  /// loop thread.
  ///
  /// The message wakes the owning window. The queue owns the closure.
  static WM_DISPATCH_CALLBACK: u32 = unsafe { RegisterWindowMessageW(w!("GlazeWM:Dispatch")) };

  /// Stops only the loop that owns the recipient message window.
  static WM_STOP_LOOP: u32 = unsafe { RegisterWindowMessageW(w!("GlazeWM:StopLoop")) };

  static LOOP_WINDOWS: RefCell<HashMap<isize, LoopWindow>> =
    RefCell::new(HashMap::new());
}

type Callbacks = Rc<HashMap<usize, Rc<WndProcCallback>>>;

struct LoopWindow {
  queue: Arc<Mutex<DispatchQueue>>,
  callbacks: Callbacks,
  resources: HashMap<usize, Box<dyn Any>>,
}

#[derive(Default)]
struct DispatchQueue {
  closed: bool,
  pending: VecDeque<Box<DispatchFn>>,
}

type ScopedCallback<'a> =
  Arc<Mutex<Option<Box<dyn FnOnce() + Send + 'a>>>>;

struct CancelOnReturn<'a>(ScopedCallback<'a>);

impl Drop for CancelOnReturn<'_> {
  fn drop(&mut self) {
    let pending =
      self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    drop(pending);
  }
}

/// Source for dispatching callbacks onto the event loop thread.
#[derive(Clone)]
pub(crate) struct EventLoopSource {
  pub(crate) message_window_handle: isize,
  pub(crate) thread_id: ThreadId,
  next_callback_id: Arc<AtomicUsize>,
  queue: Arc<Mutex<DispatchQueue>>,
}

impl EventLoopSource {
  pub(crate) fn send_dispatch_async<F>(
    &self,
    dispatch_fn: F,
  ) -> crate::Result<()>
  where
    F: FnOnce() + Send + 'static,
  {
    let mut queue =
      self.queue.lock().unwrap_or_else(PoisonError::into_inner);
    if queue.closed {
      return Err(crate::Error::EventLoopStopped);
    }
    // Holding the queue lock keeps publication ordered with the stop
    // request. A receiver cannot take the closure until posting succeeds.
    unsafe {
      PostMessageW(
        HWND(self.message_window_handle),
        WM_DISPATCH_CALLBACK.with(|v| *v),
        WPARAM(0),
        LPARAM(0),
      )
    }
    .map_err(|error| {
      crate::Error::WindowMessage(format!(
        "Failed to post dispatch: {error}"
      ))
    })?;
    queue.pending.push_back(Box::new(dispatch_fn));
    Ok(())
  }

  pub(crate) fn send_dispatch_sync<F>(
    &self,
    dispatch_fn: F,
  ) -> crate::Result<()>
  where
    F: FnOnce() + Send,
  {
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let borrowed: ScopedCallback<'_> =
      Arc::new(Mutex::new(Some(Box::new(dispatch_fn))));
    let guard = CancelOnReturn(borrowed.clone());
    // SAFETY: The guard clears the borrowed closure before this call
    // returns or unwinds. If the owner already took the closure, it holds
    // the same lock through execution, so the guard waits for it.
    let queued = unsafe {
      std::mem::transmute::<ScopedCallback<'_>, ScopedCallback<'static>>(
        borrowed,
      )
    };
    self.send_dispatch_async(move || {
      let mut pending =
        queued.lock().unwrap_or_else(PoisonError::into_inner);
      if let Some(callback) = pending.take() {
        callback();
        let _ = done_tx.send(());
      }
    })?;
    let done = done_rx.recv_timeout(std::time::Duration::from_secs(5));
    drop(guard);
    // A closure that began before cancellation can have finished while
    // the guard was waiting for it.
    done
      .or_else(|error| done_rx.try_recv().map_err(|_| error))
      .map_err(crate::Error::ChannelRecv)
  }

  pub(crate) fn send_stop(&self) -> crate::Result<()> {
    let mut queue =
      self.queue.lock().unwrap_or_else(PoisonError::into_inner);
    if queue.closed {
      return Ok(());
    }
    // SAFETY: The window belongs to this source. The message has no
    // pointer payload.
    unsafe {
      PostMessageW(
        HWND(self.message_window_handle),
        WM_STOP_LOOP.with(|id| *id),
        WPARAM(0),
        LPARAM(0),
      )
    }
    .map_err(|_| {
      crate::Error::WindowMessage(
        "Failed to post quit message".to_string(),
      )
    })?;
    queue.closed = true;
    Ok(())
  }

  pub(crate) fn register_wndproc_callback(
    &self,
    callback: Box<WndProcCallback>,
  ) -> crate::Result<usize> {
    let id = self.next_callback_id.fetch_add(1, Ordering::Relaxed);
    let hwnd = self.message_window_handle;

    // The callback is installed asynchronously on the event loop thread.
    self.send_dispatch_async(move || {
      LOOP_WINDOWS.with(|windows| {
        if let Some(window) = windows.borrow_mut().get_mut(&hwnd) {
          Rc::make_mut(&mut window.callbacks)
            .insert(id, Rc::from(callback));
        }
      });
    })?;

    Ok(id)
  }

  pub(crate) fn deregister_wndproc_callback(
    &self,
    id: usize,
  ) -> crate::Result<()> {
    let hwnd = self.message_window_handle;
    self.send_dispatch_async(move || {
      let removed = LOOP_WINDOWS.with(|windows| {
        windows.borrow_mut().get_mut(&hwnd).and_then(|window| {
          Rc::make_mut(&mut window.callbacks).remove(&id)
        })
      });
      drop(removed);
    })
  }

  pub(crate) fn retain_resource(
    &self,
    resource: Box<dyn Any>,
  ) -> crate::Result<usize> {
    if std::thread::current().id() != self.thread_id {
      return Err(crate::Error::NotMainThread);
    }
    let id = self.next_callback_id.fetch_add(1, Ordering::Relaxed);
    LOOP_WINDOWS.with(|windows| {
      let mut windows = windows.borrow_mut();
      let window = windows
        .get_mut(&self.message_window_handle)
        .ok_or(crate::Error::EventLoopStopped)?;
      window.resources.insert(id, resource);
      Ok(id)
    })
  }

  pub(crate) fn release_resource(&self, id: usize) {
    let resource = LOOP_WINDOWS.with(|windows| {
      windows
        .borrow_mut()
        .get_mut(&self.message_window_handle)
        .and_then(|window| window.resources.remove(&id))
    });
    drop(resource);
  }
}

/// Platform-specific implementation of [`EventLoop`].
pub(crate) struct EventLoop {
  source: EventLoopSource,
  stopped: Arc<AtomicBool>,
}

impl EventLoop {
  /// Implements [`EventLoop::new`].
  pub(crate) fn new() -> crate::Result<(Self, Dispatcher)> {
    // Create a hidden message window on the current thread.
    let window_handle =
      Self::create_message_window(Some(Self::window_proc))?;

    let source = EventLoopSource {
      message_window_handle: window_handle,
      thread_id: thread::current().id(),
      next_callback_id: Arc::new(AtomicUsize::new(0)),
      queue: Arc::new(Mutex::new(DispatchQueue::default())),
    };

    let stopped = Arc::new(AtomicBool::new(false));
    let dispatcher =
      Dispatcher::new(Some(source.clone()), stopped.clone());
    LOOP_WINDOWS.with(|windows| {
      windows.borrow_mut().insert(
        window_handle,
        LoopWindow {
          queue: source.queue.clone(),
          callbacks: Rc::default(),
          resources: HashMap::new(),
        },
      );
    });

    Ok((Self { source, stopped }, dispatcher))
  }

  /// Implements [`EventLoop::run`].
  pub(crate) fn run(&self) -> crate::Result<()> {
    tracing::info!("Starting event loop.");
    let mut msg = MSG::default();

    // Stop on WM_QUIT or on this loop's window-specific stop request.
    let result = loop {
      // SAFETY: msg is writable and remains alive through dispatch.
      let status = unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.0;
      if status == -1 {
        // Read the error immediately after the failed API call.
        let error = windows::core::Error::from_win32();
        break Err(crate::Error::Platform(format!(
          "GetMessageW failed: {error}"
        )));
      }
      if status == 0
        || (msg.hwnd.0 == self.source.message_window_handle
          && msg.message == WM_STOP_LOOP.with(|id| *id))
      {
        break Ok(());
      }
      unsafe {
        TranslateMessage(&raw const msg);
        DispatchMessageW(&raw const msg);
      }
    };

    self.finish();
    tracing::info!("Event loop thread exiting.");
    result
  }

  fn finish(&self) {
    self.stopped.store(true, Ordering::SeqCst);
    let pending = {
      let mut queue = self
        .source
        .queue
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
      queue.closed = true;
      std::mem::take(&mut queue.pending)
    };
    let window = LOOP_WINDOWS.with(|windows| {
      windows
        .borrow_mut()
        .remove(&self.source.message_window_handle)
    });
    // Destructors can call the dispatcher. Release locks and TLS borrows
    // before dropping queued closures or registered listeners.
    drop(pending);
    drop(window);
  }

  /// Creates a hidden message window.
  ///
  /// Returns a handle to the created window.
  fn create_message_window(
    window_procedure: WNDPROC,
  ) -> crate::Result<isize> {
    let wnd_class = WNDCLASSW {
      lpszClassName: w!("MessageWindow"),
      style: CS_HREDRAW | CS_VREDRAW,
      lpfnWndProc: window_procedure,
      ..Default::default()
    };

    unsafe { RegisterClassW(&raw const wnd_class) };

    let handle = unsafe {
      CreateWindowExW(
        WINDOW_EX_STYLE::default(),
        w!("MessageWindow"),
        w!("MessageWindow"),
        WS_OVERLAPPEDWINDOW,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        None,
        None,
        wnd_class.hInstance,
        None,
      )
    };

    if handle.0 == 0 {
      return Err(crate::Error::Platform(
        "Creation of message window failed.".to_string(),
      ));
    }

    Ok(handle.0)
  }

  /// Window procedure for handling messages.
  unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
  ) -> LRESULT {
    // Handle dispatch callbacks first.
    if msg == WM_DISPATCH_CALLBACK.with(|v| *v) {
      let job = LOOP_WINDOWS.with(|windows| {
        windows.borrow().get(&hwnd.0).and_then(|window| {
          window
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .pop_front()
        })
      });
      if let Some(job) = job {
        job();
      }
      return LRESULT(0);
    }

    // Let registered callbacks pre-process the message.
    let callbacks = LOOP_WINDOWS.with(|windows| {
      windows
        .borrow()
        .get(&hwnd.0)
        .map(|window| window.callbacks.clone())
    });

    if let Some(callbacks) = callbacks {
      for callback in callbacks.values() {
        if let Some(result) = callback(hwnd.0, msg, wparam.0, lparam.0) {
          return LRESULT(result);
        }
      }
    }

    // `WM_QUIT` is handled by the message loop and should be forwarded
    // along with other messages.
    DefWindowProcW(hwnd, msg, wparam, lparam)
  }
}

impl Drop for EventLoop {
  fn drop(&mut self) {
    self.finish();
    // SAFETY: The loop is owned by the same thread that created its
    // window.
    if let Err(err) =
      unsafe { DestroyWindow(HWND(self.source.message_window_handle)) }
    {
      tracing::warn!("Failed to destroy event loop window: {err}");
    }
  }
}

#[cfg(test)]
mod tests {
  use std::{sync::mpsc, time::Duration};

  use super::*;

  #[test]
  fn drop_releases_queued_work_and_its_synchronous_waiter() {
    let (event_loop, dispatcher) = EventLoop::new().unwrap();
    let (owned_tx, owned_rx) = mpsc::channel::<()>();
    event_loop
      .source
      .send_dispatch_async(move || owned_tx.send(()).unwrap())
      .unwrap();

    let worker = std::thread::spawn(move || {
      let mut borrowed = 0;
      let result = dispatcher.dispatch_sync(|| borrowed += 1);
      assert!(result.is_err());
      assert_eq!(borrowed, 0);
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while event_loop.source.queue.lock().unwrap().pending.len() < 2 {
      assert!(std::time::Instant::now() < deadline);
      std::thread::yield_now();
    }

    // The loop never pumps a message. Both closures must still be
    // released.
    drop(event_loop);
    assert_eq!(
      owned_rx.recv_timeout(Duration::from_secs(1)),
      Err(mpsc::RecvTimeoutError::Disconnected)
    );
    worker.join().unwrap();
  }

  #[test]
  fn dropping_one_loop_preserves_registrations_owned_by_another() {
    let (first, _) = EventLoop::new().unwrap();
    let (second, _) = EventLoop::new().unwrap();
    let register = |loop_: &EventLoop, result| {
      loop_
        .source
        .register_wndproc_callback(Box::new(move |_, _, _, _| {
          Some(result)
        }))
        .unwrap();
      unsafe {
        EventLoop::window_proc(
          HWND(loop_.source.message_window_handle),
          WM_DISPATCH_CALLBACK.with(|id| *id),
          WPARAM(0),
          LPARAM(0),
        );
      }
    };
    register(&first, 11);
    register(&second, 22);
    drop(first);
    assert_eq!(
      unsafe {
        EventLoop::window_proc(
          HWND(second.source.message_window_handle),
          0x403,
          WPARAM(0),
          LPARAM(0),
        )
      }
      .0,
      22
    );
  }

  #[test]
  fn stopping_loop_releases_resources_on_their_owning_thread() {
    struct Resource(Rc<std::cell::Cell<Option<ThreadId>>>);
    impl Drop for Resource {
      fn drop(&mut self) {
        self.0.set(Some(std::thread::current().id()));
      }
    }

    let (event_loop, dispatcher) = EventLoop::new().unwrap();
    let released_on = Rc::new(std::cell::Cell::new(None));
    dispatcher
      .retain_event_loop_resource(Resource(released_on.clone()))
      .unwrap();
    let owner = std::thread::current().id();
    dispatcher.stop_event_loop().unwrap();
    event_loop.run().unwrap();
    assert_eq!(released_on.get(), Some(owner));
  }
}
