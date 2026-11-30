use crate::{
  commands::container::reorder_children, models::Monitor,
  traits::CommonGetters, user_config::UserConfig,
};

/// Sorts a monitor's workspaces by config order.
pub fn sort_workspaces(
  monitor: &Monitor,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let mut workspaces = monitor.workspaces();
  config.sort_workspaces(&mut workspaces);

  reorder_children(
    &monitor.as_container(),
    workspaces.into_iter().map(Into::into).collect(),
  )
}
