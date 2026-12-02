use std::{
  collections::HashMap,
  sync::{Mutex, OnceLock},
};

use windows::{
  core::w,
  Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    Graphics::Gdi::{
      BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
      DeleteDC, DeleteObject, EndPaint, GetDC, ReleaseDC, SelectObject,
      HBITMAP, HDC, HGDIOBJ, PAINTSTRUCT, SRCCOPY,
    },
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW,
      SetWindowPos, ShowWindow, CS_HREDRAW, CS_VREDRAW, HWND_TOPMOST,
      SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_SHOWWINDOW, SW_HIDE,
      WM_ERASEBKGND, WM_PAINT, WNDCLASSW, WS_EX_NOACTIVATE,
      WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    },
  },
};

use crate::Rect;

struct OverlayBitmap {
  bitmap: isize,
  width: i32,
  height: i32,
}

static OVERLAY_BITMAPS: OnceLock<Mutex<HashMap<isize, OverlayBitmap>>> =
  OnceLock::new();
static REGISTER_OVERLAY_CLASS: OnceLock<()> = OnceLock::new();

pub struct WorkspaceAnimationOverlay {
  hwnd: HWND,
  bitmap: HBITMAP,
  rect: Rect,
}

impl WorkspaceAnimationOverlay {
  pub fn capture(rect: &Rect) -> crate::Result<Self> {
    register_overlay_class();

    let bitmap = capture_rect(rect)?;
    create_overlay(rect, bitmap)
  }

  pub fn set_offset_x(&self, offset_x: i32) -> crate::Result<()> {
    unsafe {
      SetWindowPos(
        self.hwnd,
        HWND_TOPMOST,
        self.rect.x() + offset_x,
        self.rect.y(),
        self.rect.width(),
        self.rect.height(),
        SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
      )
    }?;

    Ok(())
  }

  pub fn show_at_offset_x(&self, offset_x: i32) -> crate::Result<()> {
    self.set_offset_x(offset_x)?;
    paint_overlay_now(self.hwnd);
    Ok(())
  }

  pub fn hide(&self) {
    unsafe {
      ShowWindow(self.hwnd, SW_HIDE);
    }
  }
}

fn create_overlay(
  rect: &Rect,
  bitmap: HBITMAP,
) -> crate::Result<WorkspaceAnimationOverlay> {
  let hwnd = unsafe {
    CreateWindowExW(
      WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
      w!("GlazeWMWorkspaceAnimationOverlay"),
      w!("GlazeWMWorkspaceAnimationOverlay"),
      WS_POPUP,
      rect.x(),
      rect.y(),
      rect.width(),
      rect.height(),
      None,
      None,
      None,
      None,
    )
  };

  if hwnd.0 == 0 {
    unsafe {
      let _ = DeleteObject(HGDIOBJ(bitmap.0));
    }

    return Err(crate::Error::Platform(
      "Failed to create workspace animation overlay.".to_string(),
    ));
  }

  overlay_bitmaps().lock().unwrap().insert(
    hwnd.0,
    OverlayBitmap {
      bitmap: bitmap.0,
      width: rect.width(),
      height: rect.height(),
    },
  );

  Ok(WorkspaceAnimationOverlay {
    hwnd,
    bitmap,
    rect: rect.clone(),
  })
}

impl Drop for WorkspaceAnimationOverlay {
  fn drop(&mut self) {
    unsafe {
      let _ = DestroyWindow(self.hwnd);
    }

    overlay_bitmaps().lock().unwrap().remove(&self.hwnd.0);

    unsafe {
      let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
    }
  }
}

fn overlay_bitmaps() -> &'static Mutex<HashMap<isize, OverlayBitmap>> {
  OVERLAY_BITMAPS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn register_overlay_class() {
  REGISTER_OVERLAY_CLASS.get_or_init(|| {
    let wnd_class = WNDCLASSW {
      lpszClassName: w!("GlazeWMWorkspaceAnimationOverlay"),
      style: CS_HREDRAW | CS_VREDRAW,
      lpfnWndProc: Some(overlay_window_proc),
      ..Default::default()
    };

    unsafe {
      RegisterClassW(&raw const wnd_class);
    }
  });
}

fn capture_rect(rect: &Rect) -> crate::Result<HBITMAP> {
  let screen_dc = unsafe { GetDC(HWND(0)) };
  if screen_dc.0 == 0 {
    return Err(crate::Error::Platform(
      "Failed to get screen DC for workspace animation.".to_string(),
    ));
  }

  let mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
  if mem_dc.0 == 0 {
    unsafe {
      ReleaseDC(HWND(0), screen_dc);
    }

    return Err(crate::Error::Platform(
      "Failed to create memory DC for workspace animation.".to_string(),
    ));
  }

  let bitmap = unsafe {
    CreateCompatibleBitmap(screen_dc, rect.width(), rect.height())
  };
  if bitmap.0 == 0 {
    unsafe {
      let _ = DeleteDC(mem_dc);
      ReleaseDC(HWND(0), screen_dc);
    }

    return Err(crate::Error::Platform(
      "Failed to create bitmap for workspace animation.".to_string(),
    ));
  }

  let old_object = unsafe { SelectObject(mem_dc, HGDIOBJ(bitmap.0)) };
  let blit = unsafe {
    BitBlt(
      mem_dc,
      0,
      0,
      rect.width(),
      rect.height(),
      screen_dc,
      rect.x(),
      rect.y(),
      SRCCOPY,
    )
  };

  unsafe {
    SelectObject(mem_dc, old_object);
    let _ = DeleteDC(mem_dc);
    ReleaseDC(HWND(0), screen_dc);
  }

  if let Err(error) = blit {
    unsafe {
      let _ = DeleteObject(HGDIOBJ(bitmap.0));
    }
    return Err(error.into());
  }
  Ok(bitmap)
}

unsafe extern "system" fn overlay_window_proc(
  hwnd: HWND,
  msg: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  match msg {
    WM_ERASEBKGND => LRESULT(1),
    WM_PAINT => {
      paint_overlay(hwnd);
      LRESULT(0)
    }
    _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
  }
}

fn paint_overlay(hwnd: HWND) {
  let mut paint = PAINTSTRUCT::default();
  let paint_dc = unsafe { BeginPaint(hwnd, &mut paint) };
  if paint_dc.0 == 0 {
    return;
  }

  if let Some(bitmap) = overlay_bitmaps().lock().unwrap().get(&hwnd.0) {
    blit_overlay_bitmap(
      paint_dc,
      HBITMAP(bitmap.bitmap),
      bitmap.width,
      bitmap.height,
    );
  }

  unsafe {
    EndPaint(hwnd, &raw const paint);
  }
}

fn paint_overlay_now(hwnd: HWND) {
  let paint_dc = unsafe { GetDC(hwnd) };
  if paint_dc.0 == 0 {
    return;
  }

  if let Some(bitmap) = overlay_bitmaps().lock().unwrap().get(&hwnd.0) {
    blit_overlay_bitmap(
      paint_dc,
      HBITMAP(bitmap.bitmap),
      bitmap.width,
      bitmap.height,
    );
  }

  unsafe {
    ReleaseDC(hwnd, paint_dc);
  }
}

fn blit_overlay_bitmap(
  paint_dc: HDC,
  bitmap: HBITMAP,
  width: i32,
  height: i32,
) {
  let mem_dc = unsafe { CreateCompatibleDC(paint_dc) };
  if mem_dc.0 == 0 {
    return;
  }

  let old_object = unsafe { SelectObject(mem_dc, HGDIOBJ(bitmap.0)) };
  let _ = unsafe {
    BitBlt(paint_dc, 0, 0, width, height, mem_dc, 0, 0, SRCCOPY)
  };

  unsafe {
    SelectObject(mem_dc, old_object);
    let _ = DeleteDC(mem_dc);
  }
}
