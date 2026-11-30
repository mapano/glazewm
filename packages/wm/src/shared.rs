//! Immutable shared values with copy-on-write mutation and unchanged JSON
//! shape.
use std::{
  ops::{Deref, DerefMut},
  sync::Arc,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shared<T>(Arc<T>);

impl<T> From<T> for Shared<T> {
  fn from(value: T) -> Self {
    Self(Arc::new(value))
  }
}
impl<T: Default> Default for Shared<T> {
  fn default() -> Self {
    T::default().into()
  }
}
impl<T> Deref for Shared<T> {
  type Target = T;
  fn deref(&self) -> &T {
    &self.0
  }
}
impl<T: Clone> DerefMut for Shared<T> {
  fn deref_mut(&mut self) -> &mut T {
    Arc::make_mut(&mut self.0)
  }
}
impl<T: serde::Serialize> serde::Serialize for Shared<T> {
  fn serialize<S: serde::Serializer>(
    &self,
    serializer: S,
  ) -> Result<S::Ok, S::Error> {
    self.0.as_ref().serialize(serializer)
  }
}
