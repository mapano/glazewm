use crate::{
  models::{Container, TilingContainer},
  traits::{CommonGetters, TilingSizeGetters, MIN_TILING_SIZE},
};

/// Keeps the usual minimum for smaller groups and leaves room to resize
/// when every child cannot have the usual minimum share.
#[allow(clippy::cast_precision_loss)]
fn minimum_for_group(count: usize) -> f32 {
  MIN_TILING_SIZE.min(1.0 / (count + 1) as f32)
}

/// Distributes newly available space above the usual minimum.
pub(super) fn redistribute_tiling_space(
  siblings: &[TilingContainer],
  amount: f32,
) {
  redistribute(siblings, amount, minimum_for_group(siblings.len()));
}

/// Changes the shares by a total amount, weighted by the size above the
/// group minimum. If saved shares are already below the new minimum and
/// there is insufficient space to shrink, scale the shares proportionally.
#[allow(clippy::cast_precision_loss)]
fn redistribute(siblings: &[TilingContainer], amount: f32, minimum: f32) {
  if siblings.is_empty() || amount == 0.0 {
    return;
  }
  let excess =
    |child: &TilingContainer| (child.tiling_size() - minimum).max(0.0);
  let available = siblings.iter().map(excess).sum::<f32>();
  let total = siblings
    .iter()
    .map(TilingSizeGetters::tiling_size)
    .sum::<f32>();
  for sibling in siblings {
    let share = if amount < 0.0 && -amount > available + f32::EPSILON {
      sibling.tiling_size() / total
    } else if available > f32::EPSILON {
      excess(sibling) / available
    } else {
      1.0 / siblings.len() as f32
    };
    sibling.set_tiling_size(sibling.tiling_size() + amount * share);
  }
}

/// Sizes the new child to an equal share and makes space in the group.
#[allow(clippy::cast_precision_loss)]
pub(super) fn allocate_tiling_space(
  child: &Container,
  parent: &Container,
) {
  if let Ok(child) = child.as_tiling_container() {
    let siblings = parent
      .tiling_children()
      .filter(|sibling| sibling.id() != child.id())
      .collect::<Vec<_>>();
    let size = 1.0 / (siblings.len() + 1) as f32;
    child.set_tiling_size(size);
    redistribute(&siblings, -size, minimum_for_group(siblings.len() + 1));
  }
}

/// Resizes a tiling container and gives the difference to its siblings.
#[allow(clippy::cast_precision_loss)]
pub fn resize_tiling_container(child: &TilingContainer, target_size: f32) {
  if !target_size.is_finite() {
    return;
  }
  let siblings = child.tiling_siblings().collect::<Vec<_>>();
  let minimum = minimum_for_group(siblings.len() + 1);
  let target_size = if siblings.is_empty() {
    1.0
  } else {
    target_size.clamp(minimum, 1.0 - siblings.len() as f32 * minimum)
  };
  let difference = child.tiling_size() - target_size;
  child.set_tiling_size(target_size);
  redistribute(&siblings, difference, minimum);
}
