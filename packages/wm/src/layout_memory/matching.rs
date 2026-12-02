//! Matches cached window identities without reading or changing the
//! desktop.
use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use super::schema::{DeferredLayout, WindowIdentity};

/// Pairs saved records with live windows. A live window with conflicting
/// claims stays unavailable to weaker matches.
pub(super) fn match_windows<'a>(
  saved: &[&WindowIdentity],
  live: &'a [WindowIdentity],
) -> HashMap<Uuid, &'a WindowIdentity> {
  let live_ids = live.iter().map(|w| (w.id, w)).collect::<HashMap<_, _>>();
  let mut matches = saved
    .iter()
    .filter_map(|record| Some((record.id, *live_ids.get(&record.id)?)))
    .collect::<HashMap<_, _>>();
  let mut used = matches.keys().copied().collect::<HashSet<_>>();

  let mut live_incarnations = HashMap::<_, Vec<_>>::new();
  for window in live {
    if let Some(key) = incarnation(window) {
      live_incarnations.entry(key).or_default().push(window);
    }
  }
  let mut claims = HashMap::<_, usize>::new();
  for &record in saved.iter().filter(|w| !matches.contains_key(&w.id)) {
    if let Some(key) = incarnation(record) {
      *claims.entry(key).or_default() += 1;
    }
  }

  for &record in saved {
    if matches.contains_key(&record.id) {
      continue;
    }
    if let Some(key) = incarnation(record) {
      if let Some([window]) =
        live_incarnations.get(&key).map(Vec::as_slice)
      {
        if claims[&key] == 1 && used.insert(window.id) {
          matches.insert(record.id, *window);
        }
      }
    }
  }

  let mut saved_apps = HashMap::<_, usize>::new();
  let mut saved_titles = HashMap::<_, usize>::new();
  for &record in saved {
    *saved_apps.entry(app(record)).or_default() += 1;
    *saved_titles.entry(app_and_title(record)).or_default() += 1;
  }
  let mut available_apps = HashMap::<_, Vec<_>>::new();
  let mut available_titles = HashMap::<_, Vec<_>>::new();
  for window in live {
    if used.contains(&window.id)
      || incarnation(window).is_some_and(|key| claims.contains_key(&key))
    {
      continue;
    }
    available_apps.entry(app(window)).or_default().push(window);
    available_titles
      .entry(app_and_title(window))
      .or_default()
      .push(window);
  }
  for &record in saved {
    if matches.contains_key(&record.id)
      || incarnation(record)
        .is_some_and(|key| live_incarnations.contains_key(&key))
    {
      continue;
    }
    let application = app(record);
    let title = app_and_title(record);
    let candidate =
      match available_apps.get(&application).map(Vec::as_slice) {
        Some([window]) if saved_apps[&application] == 1 => Some(*window),
        _ if saved_titles[&title] == 1 => {
          match available_titles.get(&title).map(Vec::as_slice) {
            Some([window]) => Some(*window),
            _ => None,
          }
        }
        _ => None,
      };
    if let Some(window) = candidate {
      matches.insert(record.id, window);
    }
  }
  matches
}

/// Finds an unambiguous outstanding slot for a newly admitted window.
pub(super) fn match_late_window<'a>(
  window: &WindowIdentity,
  live: &[WindowIdentity],
  deferred: impl Iterator<Item = (usize, &'a DeferredLayout)>,
) -> Option<(usize, Uuid)> {
  let live_ids = live.iter().map(|w| w.id).collect::<HashSet<_>>();
  let mut candidates = Vec::new();
  for (index, layout) in deferred {
    for record in layout.workspace.identities() {
      if layout.pending_ids.contains(&record.id)
        && !live_ids.contains(&record.id)
        && app(record) == app(window)
      {
        candidates.push((index, record));
      }
    }
  }
  if candidates.len() > 1 {
    candidates.retain(|(_, record)| record.title == window.title);
  }
  let [(index, record)] = candidates.as_slice() else {
    return None;
  };
  (live
    .iter()
    .filter(|peer| app_and_title(peer) == app_and_title(window))
    .count()
    <= 1)
    .then_some((*index, record.id))
}

/// Groups windows that belong to the same executable and window class.
fn app(window: &WindowIdentity) -> (&str, &str) {
  (&window.process, &window.class)
}

/// Includes the title when an application has several windows.
fn app_and_title(window: &WindowIdentity) -> (&str, &str, &str) {
  (&window.process, &window.class, &window.title)
}

/// A native handle is strong evidence only within the same process
/// lifetime.
fn incarnation(
  window: &WindowIdentity,
) -> Option<(&str, i64, &str, &str)> {
  Some((
    window.process_identity.as_deref()?,
    window.handle,
    &window.process,
    &window.class,
  ))
}

#[cfg(test)]
mod tests {
  use uuid::Uuid;

  use super::{match_windows, WindowIdentity};

  #[test]
  fn conflicting_process_handle_claims_do_not_depend_on_file_order() {
    let live = WindowIdentity {
      process_identity: Some("process lifetime".into()),
      id: Uuid::new_v4(),
      handle: 42,
      process: "example.exe".into(),
      class: "example".into(),
      title: "Window".into(),
    };
    let first = WindowIdentity {
      id: Uuid::new_v4(),
      ..live.clone()
    };
    let second = WindowIdentity {
      id: Uuid::new_v4(),
      ..live.clone()
    };
    let live = [live];

    assert!(match_windows(&[&first, &second], &live).is_empty());
    assert!(match_windows(&[&second, &first], &live).is_empty());

    let first = WindowIdentity {
      id: live[0].id,
      ..first
    };
    let matches = match_windows(&[&second, &first], &live);
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[&first.id].id, live[0].id);
  }
}
