//! Format Laravel Blade templates in-process.

mod alpine;
mod ast;
mod engine;
mod format;
mod html_attributes;
mod html_spacing;
mod php;
mod tailwind;

use std::{io, path::Path};

use engine::Engine;

pub use format::{FormatResult, SkipReason};

/// Format a Blade template with the built-in settings.
///
/// Returns the original text if the formatter skips the template. For project
/// settings or repeated calls, construct a [`Formatter`].
///
/// # Errors
///
/// Returns an error if the input cannot be parsed or printed.
///
/// # Examples
///
/// ```
/// let output = bladefmt::format("<p>{{  $name }}</p>")?;
/// assert_eq!(output, "<p>{{ $name }}</p>\n");
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn format(source: &str) -> io::Result<String> {
    Formatter::new().format(source)
}

/// A Blade formatter with resolved settings that can be reused across inputs.
#[derive(Clone)]
pub struct Formatter {
    engine: Engine,
}

impl Formatter {
    /// Use the built-in settings, without looking up configuration files.
    #[must_use]
    pub fn new() -> Self {
        Self {
            engine: Engine::with_defaults(),
        }
    }

    /// Resolve project settings as the CLI would for the given template path.
    ///
    /// The template path is used to discover configuration and match overrides.
    /// It can be the path of an unsaved buffer. Pass an explicit JSON or JSONC
    /// config path to override Oxfmt config discovery.
    ///
    /// # Errors
    ///
    /// Returns an error if configuration cannot be read or is invalid.
    pub fn from_path(path: &Path, config: Option<&Path>) -> io::Result<Self> {
        Ok(Self {
            engine: Engine::load(path, config)?,
        })
    }

    /// Format the supplied source, returning the original text if skipped.
    ///
    /// # Errors
    ///
    /// Returns an error if the input cannot be parsed or printed.
    pub fn format(&self, source: &str) -> io::Result<String> {
        match self.format_with_outcome(source)? {
            FormatResult::Formatted(output) => Ok(output),
            FormatResult::Skipped(_) => Ok(source.to_owned()),
        }
    }

    /// Format the supplied source and report whether it was skipped.
    ///
    /// # Errors
    ///
    /// Returns an error if the input cannot be parsed or printed.
    pub fn format_with_outcome(&self, source: &str) -> io::Result<FormatResult> {
        format::format(source, &self.engine)
    }
}

impl Default for Formatter {
    fn default() -> Self {
        Self::new()
    }
}
