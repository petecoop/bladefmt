/// The template compiler that owns a start tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ElementKind {
    Html,
    Blade,
    Livewire,
    Custom,
}

impl ElementKind {
    pub(crate) fn classify(tag: &str, component_prefixes: &[String]) -> Self {
        if component_prefixes
            .iter()
            .any(|prefix| !prefix.is_empty() && tag.starts_with(prefix))
        {
            if tag.starts_with("livewire:") {
                Self::Livewire
            } else {
                Self::Blade
            }
        } else if tag.contains(['.', ':']) {
            Self::Custom
        } else {
            Self::Html
        }
    }

    pub(crate) fn is_component(self) -> bool {
        matches!(self, Self::Blade | Self::Livewire)
    }

    /// A bare colon on a component binds PHP. Blade's double colon escapes
    /// that rule, leaving the client with a single-colon Alpine binding.
    pub(crate) fn attribute(self, name: &str) -> AttributeKind {
        use AttributeKind::{BladeBinding, Livewire, Plain, UnknownBinding};
        if name.starts_with("wire:") || (self == Self::Livewire && name == ":key") {
            return Livewire;
        }
        if let Some(binding) = name.strip_prefix(':') {
            if let Some(binding) = binding.strip_prefix(':') {
                return if self == Self::Blade && !binding.is_empty() && !binding.starts_with(':') {
                    AttributeKind::Alpine(Alpine::Binding)
                } else {
                    Plain
                };
            }
            return if binding.is_empty() {
                Plain
            } else {
                match self {
                    Self::Blade | Self::Livewire => BladeBinding,
                    Self::Html => AttributeKind::Alpine(Alpine::Binding),
                    Self::Custom => UnknownBinding,
                }
            };
        }
        let alpine = if name
            .strip_prefix('@')
            .is_some_and(|event| !event.is_empty())
            || name.starts_with("x-on:")
        {
            Alpine::Handler
        } else if name == "x-bind" || name.starts_with("x-bind:") {
            Alpine::Binding
        } else if matches!(
            name,
            "x-data" | "x-show" | "x-text" | "x-html" | "x-model" | "x-if" | "x-id"
        ) || name.starts_with("x-model.")
            || name.starts_with("x-show.")
        {
            Alpine::Expression
        } else if matches!(name, "x-init" | "x-effect") {
            Alpine::Statements
        } else if name == "x-for" {
            Alpine::For
        } else {
            return Plain;
        };
        AttributeKind::Alpine(alpine)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttributeKind {
    Plain,
    BladeBinding,
    Alpine(Alpine),
    Livewire,
    UnknownBinding,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Alpine {
    Binding,
    Expression,
    Handler,
    Statements,
    For,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlpineBladeValue {
    Js,
    Entangle,
}

/// A supported Alpine loop header. Complex alias patterns stay as written.
pub(crate) struct AlpineFor<'a> {
    pub(crate) aliases: &'a str,
    pub(crate) keyword: &'a str,
    pub(crate) iterable: &'a str,
}

impl<'a> AlpineFor<'a> {
    pub(crate) fn parse(source: &'a str) -> Option<Self> {
        static SEPARATOR: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"[ \t\r\n]+(in|of)[ \t\r\n]+").unwrap());
        let separator = SEPARATOR.captures(source)?;
        let span = separator.get(0)?;
        let aliases = source[..span.start()].trim();
        let aliases = aliases
            .strip_prefix('(')
            .and_then(|aliases| aliases.strip_suffix(')'))
            .unwrap_or(aliases);
        let mut count = 0;
        for alias in aliases.split(',').map(str::trim) {
            let mut bytes = alias.bytes();
            if !bytes
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || matches!(first, b'_' | b'$'))
                || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'))
            {
                return None;
            }
            count += 1;
        }
        let iterable = source[span.end()..].trim();
        (count <= 3 && !iterable.is_empty()).then_some(Self {
            aliases,
            keyword: separator.get(1)?.as_str(),
            iterable,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindings_depend_on_the_tag_owner() {
        let prefixes = ["x-".into(), "livewire:".into(), "ui-".into()];
        for (tag, name, expected) in [
            ("input", ":value", AttributeKind::Alpine(Alpine::Binding)),
            ("x-input", ":value", AttributeKind::BladeBinding),
            ("ui-input", ":value", AttributeKind::BladeBinding),
            ("x-input", "::value", AttributeKind::Alpine(Alpine::Binding)),
            (
                "x-input",
                "x-bind:value",
                AttributeKind::Alpine(Alpine::Binding),
            ),
            (
                "input",
                "@click.prevent",
                AttributeKind::Alpine(Alpine::Handler),
            ),
            (
                "x-input",
                "x-data",
                AttributeKind::Alpine(Alpine::Expression),
            ),
            ("input", "x-for", AttributeKind::Alpine(Alpine::For)),
            ("input", "wire:model.live", AttributeKind::Livewire),
            ("livewire:editor", ":key", AttributeKind::Livewire),
            ("livewire:editor", ":document", AttributeKind::BladeBinding),
            ("x-input", "wire:click", AttributeKind::Livewire),
            ("ui.input", ":value", AttributeKind::UnknownBinding),
        ] {
            assert_eq!(
                ElementKind::classify(tag, &prefixes).attribute(name),
                expected,
                "{tag} {name}",
            );
        }
    }
}
