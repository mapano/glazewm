use uuid::Uuid;

use crate::layout_memory::WorkspaceLayout;

#[derive(Debug, Clone)]
pub struct InsertionTarget {
  pub target_parent_id: Uuid,
  pub workspace_name: String,
  pub neighbor_ids: Vec<Uuid>,
  pub saved_layout: Option<WorkspaceLayout>,
  pub remaining_signature: String,
  pub target_index: usize,
  pub prev_tiling_size: f32,
  pub prev_sibling_count: usize,
}
