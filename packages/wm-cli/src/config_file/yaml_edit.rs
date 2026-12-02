//! Locates YAML values without reserializing the configuration or its
//! comments.
use std::{mem::MaybeUninit, ops::Range, ptr::addr_of_mut, slice};

use anyhow::{ensure, Context};
use unsafe_libyaml::{
  yaml_document_delete, yaml_document_t, yaml_node_t, yaml_parser_delete,
  yaml_parser_initialize, yaml_parser_load, yaml_parser_set_input_string,
  yaml_stack_t, YAML_BLOCK_MAPPING_STYLE, YAML_BLOCK_SEQUENCE_STYLE,
  YAML_MAPPING_NODE, YAML_SCALAR_NODE, YAML_SEQUENCE_NODE,
};

pub(super) fn replace_game_processes(
  text: &str,
  entries: &[String],
) -> anyhow::Result<String> {
  let bom = text.starts_with('\u{feff}');
  let input = text.strip_prefix('\u{feff}').unwrap_or(text);
  let document = Document::load(input)?;
  let root = document
    .nodes()
    .first()
    .context("Missing configuration mapping.")?;
  let list = serde_json::to_string(entries)?;
  let (range, value) = match document.field(root, "general") {
    None => document.insert(
      input,
      root,
      &format!("general: {{game_desktop: {{game_processes: {list}}}}}"),
    )?,
    Some(general) => match document.field(general, "game_desktop") {
      None => document.insert(
        input,
        general,
        &format!("game_desktop: {{game_processes: {list}}}"),
      )?,
      Some(games) => match document.field(games, "game_processes") {
        None => document.insert(
          input,
          games,
          &format!("game_processes: {list}"),
        )?,
        Some(sequence) => document.replace_list(sequence, list)?,
      },
    },
  };
  ensure!(
    input.get(range.clone()).is_some(),
    "Invalid YAML edit range."
  );
  let mut candidate = input.to_owned();
  candidate.replace_range(range, &value);
  // Anchors or aliases can point outside the intended field. Verify that
  // the source edit has exactly the requested meaning before saving.
  let mut expected: serde_yaml::Value = serde_yaml::from_str(input)?;
  expected["general"]["game_desktop"]["game_processes"] =
    serde_yaml::to_value(entries)?;
  ensure!(
    serde_yaml::from_str::<serde_yaml::Value>(&candidate)? == expected,
    "Editing the game list would change other settings."
  );
  if bom {
    candidate.insert(0, '\u{feff}');
  }
  Ok(candidate)
}

struct Document(yaml_document_t);

impl Document {
  fn load(input: &str) -> anyhow::Result<Self> {
    let length = input.len().try_into()?;
    let mut parser = MaybeUninit::uninit();
    let mut document = MaybeUninit::uninit();
    // Both structs are initialized by libyaml. The parser borrows input
    // only until load completes, and the document owns the loaded nodes.
    unsafe {
      ensure!(
        yaml_parser_initialize(parser.as_mut_ptr()).ok,
        "Could not initialize the YAML parser."
      );
      yaml_parser_set_input_string(
        parser.as_mut_ptr(),
        input.as_ptr(),
        length,
      );
      let loaded =
        yaml_parser_load(parser.as_mut_ptr(), document.as_mut_ptr()).ok;
      yaml_parser_delete(parser.as_mut_ptr());
      ensure!(loaded, "Could not locate settings in the YAML document.");
      Ok(Self(document.assume_init()))
    }
  }

  fn nodes(&self) -> &[yaml_node_t] {
    stack(&self.0.nodes)
  }

  fn node(&self, id: i32) -> Option<&yaml_node_t> {
    let index = usize::try_from(id).ok()?.checked_sub(1)?;
    self.nodes().get(index)
  }

  fn field(
    &self,
    mapping: &yaml_node_t,
    name: &str,
  ) -> Option<&yaml_node_t> {
    if mapping.type_ != YAML_MAPPING_NODE {
      return None;
    }
    // The node kind selects the initialized union member.
    let pairs = unsafe { &mapping.data.mapping.pairs };
    stack(pairs).iter().find_map(|pair| {
      let key = self.node(pair.key)?;
      if key.type_ != YAML_SCALAR_NODE {
        return None;
      }
      let scalar = unsafe { key.data.scalar };
      let length = usize::try_from(scalar.length).ok()?;
      let bytes = unsafe { slice::from_raw_parts(scalar.value, length) };
      (bytes == name.as_bytes())
        .then(|| self.node(pair.value))
        .flatten()
    })
  }

  fn replace_list(
    &self,
    node: &yaml_node_t,
    list: String,
  ) -> anyhow::Result<(Range<usize>, String)> {
    ensure!(
      node.type_ == YAML_SEQUENCE_NODE,
      "Expected a YAML game list."
    );
    let sequence = unsafe { &node.data.sequence };
    let (end, value) = if sequence.style == YAML_BLOCK_SEQUENCE_STYLE {
      let last_item = stack(&sequence.items)
        .last()
        .and_then(|id| self.node(*id))
        .context("Missing final game list entry.")?;
      // YAML allows a block sequence at the key's own indentation. Flow
      // values need indentation when they continue on the next line.
      (last_item.end_mark.index, format!("  {list}"))
    } else {
      (node.end_mark.index, list)
    };
    Ok((node.start_mark.index.try_into()?..end.try_into()?, value))
  }

  fn insert(
    &self,
    input: &str,
    node: &yaml_node_t,
    entry: &str,
  ) -> anyhow::Result<(Range<usize>, String)> {
    ensure!(node.type_ == YAML_MAPPING_NODE, "Expected a YAML mapping.");
    let mapping = unsafe { &node.data.mapping };
    let pairs = stack(&mapping.pairs);
    if mapping.style == YAML_BLOCK_MAPPING_STYLE {
      let first = pairs
        .first()
        .and_then(|pair| self.node(pair.key))
        .context("Missing configuration key.")?;
      let offset = usize::try_from(first.start_mark.index)?;
      let indent = " ".repeat(first.start_mark.column.try_into()?);
      let newline = if input.contains("\r\n") { "\r\n" } else { "\n" };
      return Ok((offset..offset, format!("{entry}{newline}{indent}")));
    }
    let start = usize::try_from(node.start_mark.index)?;
    let end = usize::try_from(node.end_mark.index)?;
    let node_text = input
      .get(start..end)
      .context("Invalid YAML mapping range.")?;
    let offset = start
      + node_text
        .find('{')
        .context("Missing '{' in flow mapping.")?
      + 1;
    let separator = if pairs.is_empty() { "" } else { ", " };
    Ok((offset..offset, format!("{entry}{separator}")))
  }
}

impl Drop for Document {
  fn drop(&mut self) {
    unsafe {
      yaml_document_delete(addr_of_mut!(self.0));
    }
  }
}

fn stack<T>(stack: &yaml_stack_t<T>) -> &[T] {
  // Libyaml owns these initialized entries until its document is deleted.
  if stack.start.is_null() || stack.start == stack.top {
    return &[];
  }
  unsafe {
    slice::from_raw_parts(
      stack.start,
      stack.top.offset_from(stack.start).cast_unsigned(),
    )
  }
}
