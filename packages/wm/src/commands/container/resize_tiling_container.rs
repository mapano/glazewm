use crate::{
  models::TilingContainer,
  traits::{CommonGetters, TilingSizeGetters, MIN_TILING_SIZE},
};

pub fn resize_tiling_container(
  container_to_resize: &TilingContainer,
  target_size: f32,
) {
  let tiling_siblings =
    container_to_resize.tiling_siblings().collect::<Vec<_>>();

  // Ignore cases where the container is the only child.
  if tiling_siblings.is_empty() {
    container_to_resize.set_tiling_size(1.);
    return;
  }

  // Prevent the container from being smaller than the minimum size, and
  // larger than the space available from sibling containers.
  #[allow(clippy::cast_precision_loss)]
  let clamped_target_size = target_size.clamp(
    MIN_TILING_SIZE,
    1. - (tiling_siblings.len() as f32 * MIN_TILING_SIZE),
  );

  let size_delta = clamped_target_size - container_to_resize.tiling_size();
  container_to_resize.set_tiling_size(clamped_target_size);

  // Get available tiling size amongst siblings.
  let available_size =
    tiling_siblings.iter().fold(0.0, |sum, container| {
      sum + container.tiling_size() - MIN_TILING_SIZE
    });

  // Distribute the available tiling size amongst its siblings.
  for sibling in &tiling_siblings {
    // Get percentage of resize that affects this container. Siblings are
    // resized in proportion to their current size (i.e. larger containers
    // are shrunk more).
    #[allow(clippy::cast_precision_loss)]
    let resize_factor = if available_size > 0.0 {
      (sibling.tiling_size() - MIN_TILING_SIZE) / available_size
    } else {
      1.0 / tiling_siblings.len() as f32
    };

    let size_delta = resize_factor * size_delta;

    sibling.set_tiling_size(sibling.tiling_size() - size_delta);
  }
}

#[cfg(test)]
mod tests {
  use super::resize_tiling_container;
  use crate::{
    models::{TilingContainer, TilingWindow, Workspace},
    traits::{TilingSizeGetters, MIN_TILING_SIZE},
  };

  #[test]
  fn resizing_tiling_container_does_not_nan_min_sized_siblings() {
    let resized = TilingWindow::mock()
      .tiling_size(1.0 - (MIN_TILING_SIZE * 2.0))
      .call();
    let first_sibling =
      TilingWindow::mock().tiling_size(MIN_TILING_SIZE).call();
    let second_sibling =
      TilingWindow::mock().tiling_size(MIN_TILING_SIZE).call();
    let _workspace = Workspace::mock()
      .tiling_containers(vec![
        resized.clone().into(),
        first_sibling.clone().into(),
        second_sibling.clone().into(),
      ])
      .call();

    resize_tiling_container(&TilingContainer::from(resized), 0.9);

    assert!(first_sibling.tiling_size().is_finite());
    assert!(second_sibling.tiling_size().is_finite());
    assert!((first_sibling.tiling_size() - 0.05).abs() < f32::EPSILON);
    assert!((second_sibling.tiling_size() - 0.05).abs() < f32::EPSILON);
  }
}
