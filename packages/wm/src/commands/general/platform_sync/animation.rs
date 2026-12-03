use std::time::{Duration, Instant};

use wm_common::{
  WorkspaceSwitchAnimationConfig, WorkspaceSwitchAnimationRenderer,
};

pub(super) fn capture<O>(
  config: &WorkspaceSwitchAnimationConfig,
  dcomp: impl FnOnce() -> anyhow::Result<Vec<O>>,
  gdi: impl FnOnce() -> anyhow::Result<Vec<O>>,
) -> anyhow::Result<Vec<O>> {
  if !config.enabled {
    return Ok(Vec::new());
  }
  match config.renderer {
    WorkspaceSwitchAnimationRenderer::Dcomp => dcomp(),
    WorkspaceSwitchAnimationRenderer::Gdi => gdi(),
    WorkspaceSwitchAnimationRenderer::Auto => {
      match dcomp() {
        Ok(overlays) if !overlays.is_empty() => return Ok(overlays),
        Ok(_) => {}
        Err(error) => {
          tracing::warn!(%error, "DComp animation unavailable; using GDI")
        }
      }
      gdi()
    }
  }
}

pub(super) struct Animation<O> {
  overlays: Vec<O>,
  started: Instant,
  last_frame: Instant,
  duration: Duration,
  interval: Duration,
}

impl<O> Animation<O> {
  pub(super) fn next_frame_at(&self) -> Instant {
    (self.last_frame + self.interval).min(self.started + self.duration)
  }

  pub(super) fn start(
    overlays: Vec<O>,
    settings: &WorkspaceSwitchAnimationConfig,
    clock: impl FnOnce() -> Instant,
    mut prepare: impl FnMut(O, Duration) -> anyhow::Result<O>,
  ) -> Option<Self> {
    if !settings.enabled {
      return None;
    }
    let duration = Duration::from_millis(settings.duration_ms.max(1));
    let overlays: Vec<_> = overlays
      .into_iter()
      .filter_map(|overlay| match prepare(overlay, duration) {
        Ok(overlay) => Some(overlay),
        Err(error) => {
          tracing::warn!(%error, "Animation preparation failed");
          None
        }
      })
      .collect();
    let now = clock();
    (!overlays.is_empty()).then_some(Self {
      overlays,
      started: now,
      last_frame: now,
      duration,
      interval: Duration::from_millis(settings.frame_interval_ms.max(1)),
    })
  }

  pub(super) fn advance(
    animation: &mut Option<Self>,
    now: Instant,
    enabled: bool,
    mut draw: impl FnMut(&O, f32) -> anyhow::Result<()>,
  ) {
    let Some(active) = animation else {
      return;
    };
    let elapsed = now.saturating_duration_since(active.started);
    if !enabled || elapsed >= active.duration {
      *animation = None;
      return;
    }
    if now.saturating_duration_since(active.last_frame) < active.interval {
      return;
    }
    active.last_frame = now;
    let progress = elapsed.as_secs_f32() / active.duration.as_secs_f32();
    for overlay in &active.overlays {
      if let Err(error) = draw(overlay, progress) {
        tracing::warn!(%error, "Animation frame failed");
        *animation = None;
        return;
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::{cell::Cell, rc::Rc};

  use super::*;

  struct Overlay(Rc<Cell<usize>>);

  impl Drop for Overlay {
    fn drop(&mut self) {
      self.0.set(self.0.get() + 1);
    }
  }

  fn settings() -> WorkspaceSwitchAnimationConfig {
    WorkspaceSwitchAnimationConfig {
      enabled: true,
      duration_ms: 100,
      frame_interval_ms: 10,
      renderer: WorkspaceSwitchAnimationRenderer::Auto,
    }
  }

  #[test]
  fn disabled_animation_neither_captures_nor_keeps_an_old_overlay() {
    let mut config = settings();
    let released = Rc::new(Cell::new(0));
    let now = Instant::now();
    let mut active = Animation::start(
      vec![Overlay(released.clone())],
      &config,
      || now,
      |overlay, _| Ok(overlay),
    );
    config.enabled = false;
    let captured = capture::<Overlay>(
      &config,
      || panic!("DComp disabled"),
      || panic!("GDI disabled"),
    )
    .unwrap();
    assert!(captured.is_empty());
    Animation::advance(&mut active, now, config.enabled, |_, _| {
      panic!("draw disabled")
    });
    assert!(active.is_none());
    assert_eq!(released.get(), 1);
  }

  #[test]
  fn compositor_capture_failure_falls_back_only_in_auto_mode() {
    let mut config = settings();
    let overlays = capture(
      &config,
      || anyhow::bail!("DComp unavailable"),
      || Ok(vec!["GDI"]),
    )
    .unwrap();
    assert_eq!(overlays, ["GDI"]);
    config.renderer = WorkspaceSwitchAnimationRenderer::Dcomp;
    let failure = capture::<()>(
      &config,
      || anyhow::bail!("DComp unavailable"),
      || panic!("explicit renderer"),
    );
    assert!(failure.is_err());
  }

  #[test]
  fn compositor_start_or_frame_failure_releases_its_overlays() {
    let config = settings();
    let released = Rc::new(Cell::new(0));
    let now = Instant::now();
    let failed = Animation::start(
      vec![Overlay(released.clone())],
      &config,
      || now,
      |_, _| anyhow::bail!("commit failed"),
    );
    assert!(failed.is_none());
    assert_eq!(released.get(), 1);

    let mut active = Animation::start(
      vec![Overlay(released.clone())],
      &config,
      || now,
      |overlay, _| Ok(overlay),
    );
    Animation::advance(&mut active, now, true, |_, _| {
      panic!("frame not due")
    });
    Animation::advance(
      &mut active,
      now + Duration::from_millis(10),
      true,
      |_, progress| {
        assert!((progress - 0.1).abs() < 0.001);
        anyhow::bail!("frame failed");
      },
    );
    assert!(active.is_none());
    assert_eq!(released.get(), 2);
  }
}
