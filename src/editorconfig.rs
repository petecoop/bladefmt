use std::{io, path::Path};

use ec4rs::property::{self, FinalNewline, IndentSize, MaxLineLen, TabWidth};
use oxc_formatter_core::{CoreFormatOptions, IndentStyle, LineEnding};

use crate::config_cache::ConfigCache;

pub(crate) struct LayoutSettings {
    pub core: CoreFormatOptions,
    pub final_newline: bool,
}

impl Default for LayoutSettings {
    fn default() -> Self {
        Self {
            core: CoreFormatOptions {
                indent_width: 4.try_into().expect("valid default indentation"),
                ..CoreFormatOptions::default()
            },
            final_newline: true,
        }
    }
}

impl LayoutSettings {
    pub fn for_path_with_first(
        path: &Path,
        first: Option<&Path>,
        cache: &ConfigCache,
    ) -> io::Result<Option<Self>> {
        let Some(properties) = cache.editorconfig_properties_from(path, first)? else {
            return Ok(None);
        };
        Ok(Some(Self::from_properties(&properties)))
    }

    fn from_properties(properties: &ec4rs::Properties) -> Self {
        let mut settings = Self::default();
        let core = &mut settings.core;

        if let Ok(property::IndentStyle::Tabs) = properties.get() {
            core.indent_style = IndentStyle::Tab;
        }
        let indent_size = match properties.get() {
            Ok(IndentSize::Value(size)) => Some(size),
            _ => None,
        };
        let tab_width = match properties.get() {
            Ok(TabWidth::Value(width)) => Some(width),
            _ => None,
        };
        let width = if core.indent_style.is_tab() {
            tab_width.or(indent_size)
        } else {
            indent_size.or(tab_width)
        };
        if let Some(width) = width
            && let Ok(width) = u8::try_from(width)
            && let Ok(width) = width.try_into()
        {
            core.indent_width = width;
        }

        core.line_ending = match properties.get() {
            Ok(property::EndOfLine::CrLf) => LineEnding::Crlf,
            Ok(property::EndOfLine::Cr) => LineEnding::Cr,
            _ => LineEnding::Lf,
        };
        if let Ok(MaxLineLen::Value(width)) = properties.get()
            && let Ok(width) = u16::try_from(width)
            && let Ok(width) = width.try_into()
        {
            core.line_width = width;
        }
        if let Ok(FinalNewline::Value(enabled)) = properties.get() {
            settings.final_newline = enabled;
        }
        settings
    }
}
