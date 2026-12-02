use anyhow::Context;
use wm_common::{WindowState, WmEvent};

use crate::{
  commands::container::{
    detach_container, flatten_child_split_containers,
  },
  models::WindowContainer,
  traits::{CommonGetters, WindowGetters},
  wm_state::WmState,
};

#[allow(clippy::needless_pass_by_value)]
pub fn ignore_window(
  window: WindowContainer,
  state: &mut WmState,
) -> anyhow::Result<()> {
  // Create iterator of parent, grandparent, and great-grandparent.
  let ancestors = window.ancestors().collect::<Vec<_>>();
  #[cfg(target_os = "windows")]
  {
    use wm_platform::{
      CornerStyle, NativeWindowWindowsExt, OpacityValue, WindowZOrder,
    };
    window
      .native()
      .set_cloaked(false)
      .context("Uncloaking ignored window")?;
    window.native().show().context("Showing ignored window")?;
    // Shell tabs and optional DWM effects are not supported by all
    // windows. A failure here must not make an already-visible window
    // un-ignorable.
    let native = window.native().clone();
    for (operation, result) in [
      ("taskbar visibility", native.set_taskbar_visibility(true)),
      ("border color", native.set_border_color(None)),
      (
        "corner style",
        native.set_corner_style(&CornerStyle::Default),
      ),
      ("title bar", native.set_title_bar_visibility(true)),
      ("z-order", native.set_z_order(&WindowZOrder::Normal)),
      (
        "transparency",
        native.set_transparency(&OpacityValue::from_alpha(u8::MAX)),
      ),
    ] {
      if let Err(error) = result {
        tracing::warn!(
          "Ignored window {}: could not restore {operation}: {error}",
          window.id()
        );
        state.layout_memory.diagnose(
          format!("ignore {}: {operation}", window.id()),
          error.to_string(),
        );
      }
    }
    anyhow::ensure!(
      window.native().is_visible()?,
      "Window has not acknowledged visibility; it remains managed."
    );
  }
  #[cfg(target_os = "macos")]
  {
    use crate::traits::PositionGetters;
    window.native().set_frame(&window.to_rect()?)?;
  }

  state.ignored_windows.push(window.native().clone());
  detach_container(window.clone().into())?;
  state
    .layout_memory
    .sync_tasks
    .failures
    .retain(|(id, _), _| *id != window.id());
  state.pending_sync.acknowledge_minimize(window.id());

  // After detaching the container, flatten any redundant split containers.
  // For example, in the layout V[1 H[2]] where container 1 is detached to
  // become V[H[2]], this will then need to be flattened to V[2].
  for ancestor in &ancestors {
    flatten_child_split_containers(ancestor)?;
  }

  // Sibling containers need to be redrawn if the window was tiling.
  if window.state() == WindowState::Tiling {
    let ancestor_to_redraw = ancestors
      .into_iter()
      .find(|ancestor| !ancestor.is_detached())
      .context("No ancestor to redraw.")?;

    state
      .pending_sync
      .queue_containers_to_redraw(ancestor_to_redraw.tiling_children());
  }

  state.emit_event(WmEvent::WindowUnmanaged {
    unmanaged_id: window.id(),
    #[allow(clippy::cast_possible_wrap, clippy::unnecessary_cast)]
    unmanaged_handle: window.native().id().0 as isize,
  });
  Ok(())
}
