//! Logical metadata shared by editors. Select a profile explicitly so ordinary
//! raw tag edits never inherit a client's alias or precedence rules.
//! See TAGFORM-MIGRATION.md, M2. Container bytes remain in [`crate::tags`].

use serde::Serialize;
use std::collections::BTreeMap;

mod diff;
mod matroska;
mod movie;
mod packet;
mod restore;
mod restore_movie;
mod snapshot;
mod transaction;
mod transfer;
mod write_plan;
mod xmp;
pub use restore::{Restoration, restore, restore_matroska};
pub use restore_movie::restore_movie;
pub mod tagform;
pub use diff::{Annotation, Diff, Difference, Inventory, Record, Span, diff};

/// A field value before presentation. Lists retain their original boundaries
/// until the destination calls for a comma-separated text value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Value {
    Text(String),
    List(Vec<String>),
}

impl Value {
    pub fn text(s: impl Into<String>) -> Self {
        Value::Text(s.into())
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Value::Text(s) => s.trim().is_empty(),
            Value::List(v) => v.is_empty(),
        }
    }
}

/// File-wide keys from a reader, or logical edits indexed by field ID.
pub type Values = BTreeMap<String, Value>;

/// The value shape needed to interpret a stored string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Text,
    List,
    Hashtags,
    Choice,
}

/// A storage definition. The profile owns aliases and their precedence.
#[derive(Debug, Serialize)]
pub struct Field {
    pub id: &'static str,
    #[serde(skip)]
    pub shape: Shape,
    /// Canonical write destinations.
    pub mdta: &'static [&'static str],
    /// Accepted lower-case atom names, in priority order.
    pub read: &'static [&'static str],
    pub xmp: &'static [&'static str],
    pub ilst: Option<&'static str>,
}

/// Render lists for a text-only destination.
pub fn atom_text(v: &Value) -> String {
    match v {
        Value::Text(s) => s.clone(),
        Value::List(l) => l.join(", "),
    }
}

/// A cleared field is no values at all, not one empty one: the empty list is
/// how a deletion is spelled from here to the verify.
pub fn xmp_values(v: &Value) -> Vec<String> {
    match v {
        _ if v.is_empty() => Vec::new(),
        Value::Text(s) => vec![s.clone()],
        Value::List(l) => l.clone(),
    }
}
