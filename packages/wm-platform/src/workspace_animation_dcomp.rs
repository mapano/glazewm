use std::{
  cell::RefCell,
  ffi::c_void,
  mem::size_of,
  ptr::{copy_nonoverlapping, null_mut},
  sync::OnceLock,
  time::Duration,
};

use windows::{
  core::{w, ComInterface, IUnknown},
  Win32::{
    Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, WPARAM},
    Graphics::{
      Direct2D::{
        Common::{
          D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED,
          D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
        },
        D2D1CreateFactory, ID2D1Factory, ID2D1RenderTarget,
        D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
        D2D1_BITMAP_PROPERTIES, D2D1_FACTORY_TYPE_SINGLE_THREADED,
        D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
        D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
      },
      Direct3D::D3D_DRIVER_TYPE_HARDWARE,
      Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
      },
      DirectComposition::{
        DCompositionCreateDevice, IDCompositionDevice,
        IDCompositionSurface, IDCompositionTarget, IDCompositionVisual,
      },
      Dwm::DwmFlush,
      Dxgi::{
        Common::{
          DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM,
          DXGI_FORMAT_UNKNOWN,
        },
        IDXGIDevice, IDXGISurface,
      },
      Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC,
        DeleteObject, GetDC, ReleaseDC, SelectObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
        SRCCOPY,
      },
    },
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW,
      SetWindowDisplayAffinity, SetWindowPos, CS_HREDRAW, CS_VREDRAW,
      HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_SHOWWINDOW,
      WDA_EXCLUDEFROMCAPTURE, WNDCLASSW, WS_EX_NOACTIVATE,
      WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    },
  },
};

use crate::{platform_impl::com::COM_INIT, Rect};

const BYTES_PER_PIXEL: usize = 4;
const MAX_FRAME_PIXELS: usize = 20_000_000;

static REGISTER_DCOMP_OVERLAY_CLASS: OnceLock<()> = OnceLock::new();
thread_local! {
  static SHARED_DCOMP_DEVICES: RefCell<Option<SharedDcompDevices>> =
    RefCell::new(None);
}

struct SharedDcompDevices {
  d3d_device: ID3D11Device,
  d3d_context: ID3D11DeviceContext,
  dcomp_device: IDCompositionDevice,
}

pub struct WorkspaceAnimationDcompFrame {
  rect: Rect,
  pixels: Vec<u8>,
}

impl WorkspaceAnimationDcompFrame {
  pub fn capture(rect: &Rect) -> crate::Result<Self> {
    validate_frame_rect(rect)?;

    Ok(Self {
      rect: rect.clone(),
      pixels: capture_rect_pixels(rect)?,
    })
  }

  pub fn rect(&self) -> &Rect {
    &self.rect
  }
}

pub struct WorkspaceAnimationDcompOverlay {
  hwnd: HWND,
  start_offset_x: f32,
  end_offset_x: f32,
  _d3d_device: ID3D11Device,
  _d3d_context: ID3D11DeviceContext,
  dcomp_device: IDCompositionDevice,
  _target: IDCompositionTarget,
  visual: IDCompositionVisual,
  _surface: IDCompositionSurface,
}

impl WorkspaceAnimationDcompOverlay {
  pub fn hold(
    frame: &WorkspaceAnimationDcompFrame,
  ) -> crate::Result<Self> {
    register_dcomp_overlay_class();

    let rect = &frame.rect;
    let (width, height, _) = validate_frame_rect(rect)?;

    COM_INIT.with(|_| {
      let hwnd = create_overlay_window(rect)?;
      let result: crate::Result<Self> = (|| {
        let (d3d_device, d3d_context, dcomp_device) =
          shared_dcomp_devices()?;
        let target =
          unsafe { dcomp_device.CreateTargetForHwnd(hwnd, BOOL(1)) }?;
        let visual = unsafe { dcomp_device.CreateVisual() }?;
        let surface = unsafe {
          dcomp_device.CreateSurface(
            width as u32,
            height as u32,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_ALPHA_MODE_PREMULTIPLIED,
          )
        }?;

        draw_frame_surface(&surface, width, height, &frame.pixels)?;

        unsafe {
          visual.SetContent(&surface)?;
          visual.SetOffsetX2(0.)?;
          target.SetRoot(&visual)?;
          dcomp_device.Commit()?;
          SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            rect.x(),
            rect.y(),
            rect.width(),
            rect.height(),
            SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
          )?;
        }

        Ok(Self {
          hwnd,
          start_offset_x: 0.,
          end_offset_x: 0.,
          _d3d_device: d3d_device,
          _d3d_context: d3d_context,
          dcomp_device,
          _target: target,
          visual,
          _surface: surface,
        })
      })();

      if result.is_err() {
        unsafe {
          let _ = DestroyWindow(hwnd);
        }
        invalidate_shared_devices();
      }

      result
    })
  }

  pub fn start_transition(
    &mut self,
    old: &WorkspaceAnimationDcompFrame,
    direction: i32,
    duration: Duration,
  ) -> crate::Result<()> {
    let result = (|| {
      let frame = self.capture_frame_behind(old.rect())?;
      self.prepare_slide(old, &frame, direction)?;
      self.start_slide(duration)
    })();
    if result.is_err() {
      invalidate_shared_devices();
    }
    result
  }

  pub fn capture_frame_behind(
    &self,
    rect: &Rect,
  ) -> crate::Result<WorkspaceAnimationDcompFrame> {
    unsafe {
      DwmFlush()?;
    }

    WorkspaceAnimationDcompFrame::capture(rect)
  }

  pub fn prepare_slide(
    &mut self,
    old_frame: &WorkspaceAnimationDcompFrame,
    new_frame: &WorkspaceAnimationDcompFrame,
    direction: i32,
  ) -> crate::Result<()> {
    if old_frame.rect != new_frame.rect {
      return Err(crate::Error::Platform(
        "Workspace animation frames have mismatched rectangles."
          .to_string(),
      ));
    }

    let rect = &old_frame.rect;
    let (width, height, _) = validate_frame_rect(rect)?;
    let start_offset_x = if direction < 0 { -(width as f32) } else { 0. };
    let end_offset_x = if direction < 0 { 0. } else { -(width as f32) };
    let surface_width = width.checked_mul(2).ok_or_else(|| {
      crate::Error::Platform(
        "DComp workspace animation surface is too wide.".to_string(),
      )
    })?;

    let surface = unsafe {
      self.dcomp_device.CreateSurface(
        surface_width as u32,
        height as u32,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_ALPHA_MODE_PREMULTIPLIED,
      )
    }?;

    draw_slide_surface(
      &surface,
      width,
      height,
      &old_frame.pixels,
      &new_frame.pixels,
      direction,
    )?;

    unsafe {
      self.visual.SetContent(&surface)?;
      self.visual.SetOffsetX2(start_offset_x)?;
      self.dcomp_device.Commit()?;
      SetWindowPos(
        self.hwnd,
        HWND_TOPMOST,
        rect.x(),
        rect.y(),
        rect.width(),
        rect.height(),
        SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
      )?;
    }

    self.start_offset_x = start_offset_x;
    self.end_offset_x = end_offset_x;
    self._surface = surface;

    Ok(())
  }

  /// Submits the complete easing curve to the compositor. No per-frame
  /// calls or cross-thread COM transfers are needed after this commit.
  pub fn start_slide(&self, duration: Duration) -> crate::Result<()> {
    let seconds = duration.as_secs_f64().max(0.001);
    let [constant, linear, quadratic, cubic] = slide_coefficients(
      self.start_offset_x,
      self.end_offset_x,
      seconds as f32,
    );
    // SAFETY: All COM resources are created and accessed on their owning
    // thread. The visual retains the animation after the local reference
    // is released; Windows evaluates it on the compositor timeline.
    unsafe {
      let animation = self.dcomp_device.CreateAnimation()?;
      animation.AddCubic(0.0, constant, linear, quadratic, cubic)?;
      animation.End(seconds, self.end_offset_x)?;
      self.visual.SetOffsetX(&animation)?;
      self.dcomp_device.Commit()?;
    }
    Ok(())
  }
}

fn invalidate_shared_devices() {
  let devices =
    SHARED_DCOMP_DEVICES.with(|devices| devices.borrow_mut().take());
  drop(devices);
}

/// Expands start + delta * (1 - (1 - t / duration)^3) in seconds.
fn slide_coefficients(start: f32, end: f32, seconds: f32) -> [f32; 4] {
  let velocity = (end - start) / seconds;
  [
    start,
    3.0 * velocity,
    -3.0 * velocity / seconds,
    velocity / (seconds * seconds),
  ]
}

#[cfg(test)]
mod compositor_curve_tests {
  use super::*;

  /// Verifies both directions and durations without creating native
  /// windows.
  #[test]
  fn curve_preserves_easing_endpoints_and_monotonic_motion() {
    for seconds in [0.001, 0.320, 1.0] {
      for (start, end) in [(0.0, -3840.0), (-3840.0, 0.0)] {
        let [a, b, c, d] = slide_coefficients(start, end, seconds);
        let mut previous = start;
        for step in 0..=100 {
          let progress = step as f32 / 100.0;
          let t = progress * seconds;
          let actual = a + t * (b + t * (c + t * d));
          let expected =
            start + (end - start) * (1.0 - (1.0 - progress).powi(3));
          assert!((actual - expected).abs() < 0.01);
          assert!((actual - previous) * (end - start).signum() >= -0.01);
          previous = actual;
        }
        assert!((previous - end).abs() < 0.01);
      }
    }
  }
}

impl Drop for WorkspaceAnimationDcompOverlay {
  fn drop(&mut self) {
    unsafe {
      let _ = self.visual.SetContent(None::<&IUnknown>);
      let _ = self._target.SetRoot(None::<&IDCompositionVisual>);
      let _ = self.dcomp_device.Commit();
      self._d3d_context.ClearState();
      self._d3d_context.Flush();
      let _ = DestroyWindow(self.hwnd);
    }
  }
}

fn create_overlay_window(rect: &Rect) -> crate::Result<HWND> {
  let hwnd = unsafe {
    CreateWindowExW(
      WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
      w!("GlazeWMWorkspaceAnimationDcompOverlay"),
      w!("GlazeWMWorkspaceAnimationDcompOverlay"),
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
    return Err(crate::Error::Platform(
      "Failed to create DComp workspace animation overlay.".to_string(),
    ));
  }

  unsafe {
    let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
  }

  Ok(hwnd)
}

fn create_d3d_device() -> crate::Result<(ID3D11Device, ID3D11DeviceContext)>
{
  let mut device = None;
  let mut context = None;

  unsafe {
    D3D11CreateDevice(
      None,
      D3D_DRIVER_TYPE_HARDWARE,
      None,
      D3D11_CREATE_DEVICE_BGRA_SUPPORT,
      None,
      D3D11_SDK_VERSION,
      Some(&mut device),
      None,
      Some(&mut context),
    )?;
  }

  Ok((
    device.ok_or_else(|| {
      crate::Error::Platform("Failed to create D3D11 device.".to_string())
    })?,
    context.ok_or_else(|| {
      crate::Error::Platform(
        "Failed to create D3D11 device context.".to_string(),
      )
    })?,
  ))
}

fn shared_dcomp_devices(
) -> crate::Result<(ID3D11Device, ID3D11DeviceContext, IDCompositionDevice)>
{
  SHARED_DCOMP_DEVICES.with(|shared_devices| {
    let mut shared_devices = shared_devices.borrow_mut();

    if shared_devices.is_none() {
      let (d3d_device, d3d_context) = create_d3d_device()?;
      let dxgi_device: IDXGIDevice = d3d_device.cast()?;
      let dcomp_device: IDCompositionDevice =
        unsafe { DCompositionCreateDevice(&dxgi_device) }?;

      *shared_devices = Some(SharedDcompDevices {
        d3d_device,
        d3d_context,
        dcomp_device,
      });
    }

    let shared_devices = shared_devices.as_ref().ok_or_else(|| {
      crate::Error::Platform(
        "Failed to initialize shared DComp devices.".to_string(),
      )
    })?;

    Ok((
      shared_devices.d3d_device.clone(),
      shared_devices.d3d_context.clone(),
      shared_devices.dcomp_device.clone(),
    ))
  })
}

fn capture_rect_pixels(rect: &Rect) -> crate::Result<Vec<u8>> {
  validate_frame_rect(rect)?;

  let screen_dc = unsafe { GetDC(HWND(0)) };
  if screen_dc.0 == 0 {
    return Err(crate::Error::Platform(
      "Failed to get screen DC for DComp workspace animation.".to_string(),
    ));
  }

  let result = capture_rect_pixels_with_screen_dc(rect, screen_dc);

  unsafe {
    ReleaseDC(HWND(0), screen_dc);
  }

  result
}

fn capture_rect_pixels_with_screen_dc(
  rect: &Rect,
  screen_dc: HDC,
) -> crate::Result<Vec<u8>> {
  let mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
  if mem_dc.0 == 0 {
    return Err(crate::Error::Platform(
      "Failed to create memory DC for DComp workspace animation."
        .to_string(),
    ));
  }

  let result = capture_rect_pixels_with_mem_dc(rect, screen_dc, mem_dc);

  unsafe {
    let _ = DeleteDC(mem_dc);
  }

  result
}

fn capture_rect_pixels_with_mem_dc(
  rect: &Rect,
  screen_dc: HDC,
  mem_dc: HDC,
) -> crate::Result<Vec<u8>> {
  let (width, height, _) = validate_frame_rect(rect)?;
  let bitmap_info = BITMAPINFO {
    bmiHeader: BITMAPINFOHEADER {
      biSize: size_of::<BITMAPINFOHEADER>() as u32,
      biWidth: width,
      // Negative height requests top-down pixels, which matches D2D.
      biHeight: -height,
      biPlanes: 1,
      biBitCount: 32,
      biCompression: BI_RGB.0,
      ..Default::default()
    },
    ..Default::default()
  };
  let mut bits = null_mut::<c_void>();
  let bitmap = unsafe {
    CreateDIBSection(
      mem_dc,
      &raw const bitmap_info,
      DIB_RGB_COLORS,
      &mut bits,
      None,
      0,
    )
  }?;

  if bits.is_null() {
    unsafe {
      let _ = DeleteObject(HGDIOBJ(bitmap.0));
    }

    return Err(crate::Error::Platform(
      "Failed to map DComp workspace animation bitmap.".to_string(),
    ));
  }

  let result =
    capture_selected_dib_pixels(rect, screen_dc, mem_dc, bitmap, bits);

  unsafe {
    let _ = DeleteObject(HGDIOBJ(bitmap.0));
  }

  result
}

fn capture_selected_dib_pixels(
  rect: &Rect,
  screen_dc: HDC,
  mem_dc: HDC,
  bitmap: HBITMAP,
  bits: *mut c_void,
) -> crate::Result<Vec<u8>> {
  let (width, height, byte_len) = validate_frame_rect(rect)?;
  let old_object = unsafe { SelectObject(mem_dc, HGDIOBJ(bitmap.0)) };
  let blit_result = unsafe {
    BitBlt(
      mem_dc,
      0,
      0,
      width,
      height,
      screen_dc,
      rect.x(),
      rect.y(),
      SRCCOPY,
    )
  };

  unsafe {
    SelectObject(mem_dc, old_object);
  }

  blit_result?;

  let mut pixels = vec![0; byte_len];
  unsafe {
    copy_nonoverlapping(bits.cast::<u8>(), pixels.as_mut_ptr(), byte_len);
  }

  Ok(pixels)
}

fn draw_frame_surface(
  surface: &IDCompositionSurface,
  width: i32,
  height: i32,
  pixels: &[u8],
) -> crate::Result<()> {
  let mut update_offset = POINT::default();
  let dxgi_surface: IDXGISurface =
    unsafe { surface.BeginDraw(None, &mut update_offset) }?;
  let d2d_factory: ID2D1Factory =
    unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }?;
  let render_target_props = D2D1_RENDER_TARGET_PROPERTIES {
    r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
    pixelFormat: D2D1_PIXEL_FORMAT {
      format: DXGI_FORMAT_UNKNOWN,
      alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
    },
    dpiX: 96.,
    dpiY: 96.,
    usage: D2D1_RENDER_TARGET_USAGE_NONE,
    minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
  };
  let render_target = unsafe {
    d2d_factory.CreateDxgiSurfaceRenderTarget(
      &dxgi_surface,
      &raw const render_target_props,
    )
  }?;

  let draw_result =
    draw_frame_pixels(&render_target, width, height, pixels);
  let end_draw_result = unsafe { surface.EndDraw() };

  draw_result?;
  end_draw_result?;

  Ok(())
}

fn draw_slide_surface(
  surface: &IDCompositionSurface,
  width: i32,
  height: i32,
  old_pixels: &[u8],
  new_pixels: &[u8],
  direction: i32,
) -> crate::Result<()> {
  let mut update_offset = POINT::default();
  let dxgi_surface: IDXGISurface =
    unsafe { surface.BeginDraw(None, &mut update_offset) }?;
  let d2d_factory: ID2D1Factory =
    unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }?;
  let render_target_props = D2D1_RENDER_TARGET_PROPERTIES {
    r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
    pixelFormat: D2D1_PIXEL_FORMAT {
      format: DXGI_FORMAT_UNKNOWN,
      alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
    },
    dpiX: 96.,
    dpiY: 96.,
    usage: D2D1_RENDER_TARGET_USAGE_NONE,
    minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
  };
  let render_target = unsafe {
    d2d_factory.CreateDxgiSurfaceRenderTarget(
      &dxgi_surface,
      &raw const render_target_props,
    )
  }?;

  let draw_result = draw_slide_pixels(
    &render_target,
    width,
    height,
    old_pixels,
    new_pixels,
    direction,
  );
  let end_draw_result = unsafe { surface.EndDraw() };

  draw_result?;
  end_draw_result?;

  Ok(())
}

fn draw_frame_pixels(
  render_target: &ID2D1RenderTarget,
  width: i32,
  height: i32,
  pixels: &[u8],
) -> crate::Result<()> {
  validate_pixel_buffer(width, height, pixels)?;

  let bitmap_props = D2D1_BITMAP_PROPERTIES {
    pixelFormat: D2D1_PIXEL_FORMAT {
      format: DXGI_FORMAT_B8G8R8A8_UNORM,
      alphaMode: D2D1_ALPHA_MODE_IGNORE,
    },
    dpiX: 96.,
    dpiY: 96.,
  };
  let size = D2D_SIZE_U {
    width: width as u32,
    height: height as u32,
  };
  let pitch = width as u32 * 4;
  let destination = D2D_RECT_F {
    left: 0.,
    top: 0.,
    right: width as f32,
    bottom: height as f32,
  };

  unsafe {
    let bitmap = render_target.CreateBitmap(
      size,
      Some(pixels.as_ptr().cast()),
      pitch,
      &raw const bitmap_props,
    )?;

    render_target.BeginDraw();
    render_target.DrawBitmap(
      &bitmap,
      Some(&raw const destination),
      1.,
      D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
      Some(&raw const destination),
    );
    render_target.EndDraw(None, None)?;
  }

  Ok(())
}

fn draw_slide_pixels(
  render_target: &ID2D1RenderTarget,
  width: i32,
  height: i32,
  old_pixels: &[u8],
  new_pixels: &[u8],
  direction: i32,
) -> crate::Result<()> {
  validate_pixel_buffer(width, height, old_pixels)?;
  validate_pixel_buffer(width, height, new_pixels)?;

  let bitmap_props = D2D1_BITMAP_PROPERTIES {
    pixelFormat: D2D1_PIXEL_FORMAT {
      format: DXGI_FORMAT_B8G8R8A8_UNORM,
      alphaMode: D2D1_ALPHA_MODE_IGNORE,
    },
    dpiX: 96.,
    dpiY: 96.,
  };
  let size = D2D_SIZE_U {
    width: width as u32,
    height: height as u32,
  };
  let pitch = width as u32 * 4;
  let old_left = if direction < 0 { width as f32 } else { 0. };
  let new_left = if direction < 0 { 0. } else { width as f32 };
  let old_destination = D2D_RECT_F {
    left: old_left,
    top: 0.,
    right: old_left + width as f32,
    bottom: height as f32,
  };
  let new_destination = D2D_RECT_F {
    left: new_left,
    top: 0.,
    right: new_left + width as f32,
    bottom: height as f32,
  };
  let source = D2D_RECT_F {
    left: 0.,
    top: 0.,
    right: width as f32,
    bottom: height as f32,
  };

  unsafe {
    let old_bitmap = render_target.CreateBitmap(
      size,
      Some(old_pixels.as_ptr().cast()),
      pitch,
      &raw const bitmap_props,
    )?;
    let new_bitmap = render_target.CreateBitmap(
      size,
      Some(new_pixels.as_ptr().cast()),
      pitch,
      &raw const bitmap_props,
    )?;

    render_target.BeginDraw();
    render_target.DrawBitmap(
      &old_bitmap,
      Some(&raw const old_destination),
      1.,
      D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
      Some(&raw const source),
    );
    render_target.DrawBitmap(
      &new_bitmap,
      Some(&raw const new_destination),
      1.,
      D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
      Some(&raw const source),
    );
    render_target.EndDraw(None, None)?;
  }

  Ok(())
}

fn validate_frame_rect(rect: &Rect) -> crate::Result<(i32, i32, usize)> {
  let width = rect.width();
  let height = rect.height();

  if width <= 0 || height <= 0 {
    return Err(crate::Error::Platform(format!(
      "Invalid DComp workspace animation rect: {rect:?}."
    )));
  }

  let pixel_count = (width as usize)
    .checked_mul(height as usize)
    .ok_or_else(|| {
      crate::Error::Platform(
        "DComp workspace animation frame size overflowed.".to_string(),
      )
    })?;

  if pixel_count > MAX_FRAME_PIXELS {
    return Err(crate::Error::Platform(format!(
      "DComp workspace animation frame is too large: {width}x{height}."
    )));
  }

  let byte_len =
    pixel_count.checked_mul(BYTES_PER_PIXEL).ok_or_else(|| {
      crate::Error::Platform(
        "DComp workspace animation byte size overflowed.".to_string(),
      )
    })?;

  Ok((width, height, byte_len))
}

fn validate_pixel_buffer(
  width: i32,
  height: i32,
  pixels: &[u8],
) -> crate::Result<()> {
  let expected_len = (width as usize)
    .checked_mul(height as usize)
    .and_then(|pixels| pixels.checked_mul(BYTES_PER_PIXEL));

  match expected_len {
    Some(expected_len) if pixels.len() == expected_len => Ok(()),
    Some(expected_len) => Err(crate::Error::Platform(format!(
      "DComp workspace animation pixel buffer has {} bytes, expected {expected_len}.",
      pixels.len()
    ))),
    None => Err(crate::Error::Platform(
      "DComp workspace animation pixel buffer size overflowed.".to_string(),
    )),
  }
}

fn register_dcomp_overlay_class() {
  REGISTER_DCOMP_OVERLAY_CLASS.get_or_init(|| {
    let wnd_class = WNDCLASSW {
      lpszClassName: w!("GlazeWMWorkspaceAnimationDcompOverlay"),
      style: CS_HREDRAW | CS_VREDRAW,
      lpfnWndProc: Some(dcomp_overlay_window_proc),
      ..Default::default()
    };

    unsafe {
      RegisterClassW(&raw const wnd_class);
    }
  });
}

unsafe extern "system" fn dcomp_overlay_window_proc(
  hwnd: HWND,
  msg: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
