use std::cell::Ref;

use ambassador::delegatable_trait;
use anyhow::Context;
use wm_common::{GapsConfig, TilingDirection};

use super::{CommonGetters, TilingDirectionGetters};
use crate::models::TilingContainer;

pub const MIN_TILING_SIZE: f32 = 0.01;

#[delegatable_trait]
pub trait TilingSizeGetters: CommonGetters {
  fn tiling_size(&self) -> f32;

  fn set_tiling_size(&self, tiling_size: f32);

  fn gaps_config(&self) -> Ref<'_, GapsConfig>;

  fn set_gaps_config(&self, gaps_config: GapsConfig);

  /// Gets the horizontal and vertical gaps between windows in pixels.
  fn inner_gaps(&self) -> anyhow::Result<(i32, i32)> {
    let monitor = self.monitor().context("No monitor.")?;
    let monitor_rect = monitor.native_properties().bounds;
    let gaps_config = self.gaps_config();

    let scale_factor = if gaps_config.scale_with_dpi {
      monitor.native_properties().scale_factor
    } else {
      1.
    };

    Ok((
      gaps_config
        .inner_gap
        .to_px(monitor_rect.height(), Some(scale_factor)),
      gaps_config
        .inner_gap
        .to_px(monitor_rect.width(), Some(scale_factor)),
    ))
  }

  /// Gets the container to resize when resizing a tiling window.
  fn container_to_resize(
    &self,
    is_width_resize: bool,
  ) -> anyhow::Result<Option<TilingContainer>> {
    let resize_direction = if is_width_resize {
      TilingDirection::Horizontal
    } else {
      TilingDirection::Vertical
    };

    // Find the nearest tiling container whose size controls the requested
    // dimension. This deliberately checks the candidate's actual parent
    // direction instead of assuming nested splits alternate directions.
    for candidate in self
      .self_and_ancestors()
      .filter_map(|container| container.as_tiling_container().ok())
    {
      let Some(parent) = candidate
        .parent()
        .and_then(|parent| parent.as_direction_container().ok())
      else {
        continue;
      };

      if parent.tiling_direction() == resize_direction
        && candidate.tiling_siblings().next().is_some()
      {
        return Ok(Some(candidate));
      }
    }

    Ok(None)
  }
}

/// Implements the `TilingSizeGetters` trait for a given struct.
///
/// Expects that the struct has a wrapping `RefCell` containing a struct
/// with a `tiling_size` field.
#[macro_export]
macro_rules! impl_tiling_size_getters {
  ($struct_name:ident) => {
    impl TilingSizeGetters for $struct_name {
      fn tiling_size(&self) -> f32 {
        self.0.borrow().tiling_size
      }

      fn set_tiling_size(&self, tiling_size: f32) {
        self.0.borrow_mut().tiling_size = tiling_size;
      }

      fn gaps_config(&self) -> Ref<'_, GapsConfig> {
        Ref::map(self.0.borrow(), |inner| &inner.gaps_config)
      }

      fn set_gaps_config(&self, gaps_config: GapsConfig) {
        self.0.borrow_mut().gaps_config = gaps_config;
      }
    }
  };
}

#[cfg(test)]
mod tests {
  use wm_common::TilingDirection;

  use super::TilingSizeGetters;
  use crate::{
    models::{SplitContainer, TilingWindow, Workspace},
    traits::CommonGetters,
  };

  #[test]
  fn resize_does_not_assume_nested_split_directions_alternate() {
    let first = TilingWindow::mock().call();
    let second = TilingWindow::mock().call();
    let inner_split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![first.clone().into(), second.into()])
      .call();
    let third = TilingWindow::mock().call();
    let outer_split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![inner_split.into(), third.into()])
      .call();
    let _workspace = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![outer_split.into()])
      .call();

    let width_target = first.container_to_resize(true).unwrap().unwrap();
    let height_target = first.container_to_resize(false).unwrap();

    assert_eq!(width_target.id(), first.id());
    assert!(height_target.is_none());
  }

  #[test]
  fn resize_finds_ancestor_that_controls_requested_dimension() {
    let first = TilingWindow::mock().call();
    let second = TilingWindow::mock().call();
    let inner_split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![first.clone().into(), second.into()])
      .call();
    let third = TilingWindow::mock().call();
    let outer_split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![inner_split.clone().into(), third.into()])
      .call();
    let _workspace = Workspace::mock()
      .tiling_containers(vec![outer_split.into()])
      .call();

    let height_target = first.container_to_resize(false).unwrap().unwrap();

    assert_eq!(height_target.id(), inner_split.id());
  }
}
