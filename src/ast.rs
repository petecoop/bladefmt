//! Source-backed Blade syntax shared by the HTML, PHP, and JavaScript formatters.

mod attributes;
mod comments;
mod custom;
mod directives;
mod echo;
pub(crate) mod grammar;
pub(crate) mod inline;
pub(crate) mod markup;
pub(crate) mod template;

pub(crate) use attributes::{Alpine, AlpineFor, AttributeKind, ElementKind};
pub(crate) use comments::{has_ignore_file_marker, ignored_spans};
pub(crate) use directives::{
    Block as DirectiveBlock, Directives, Event as DirectiveEvent, Header as DirectiveHeader,
    Related as RelatedDirective, Transition as DirectiveTransition,
};
pub(crate) use echo::{Echo, EchoKind};
