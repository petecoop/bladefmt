/// The template compiler that owns a start tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ElementKind {
    Html,
    Blade,
    Livewire,
    Custom,
    Dotted,
}

impl ElementKind {
    pub(crate) fn classify(tag: &str) -> Self {
        if tag.starts_with("x-") {
            Self::Blade
        } else if tag.starts_with("livewire:") {
            Self::Livewire
        } else if tag.contains('.') {
            Self::Dotted
        } else if tag.contains(':') {
            Self::Custom
        } else {
            Self::Html
        }
    }

    pub(crate) fn may_bind_php(self, self_closing: bool) -> bool {
        self.is_component() || (self == Self::Dotted && self_closing)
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
                    Self::Custom | Self::Dotted => UnknownBinding,
                }
            };
        }
        if !name.starts_with("x-") && !name.starts_with('@') {
            return Plain;
        }
        let directive = name.split('.').next().unwrap();
        let alpine = match directive {
            "x-bind" => Alpine::Binding,
            "x-data" | "x-show" | "x-text" | "x-html" | "x-model" | "x-modelable" | "x-if"
            | "x-id" => Alpine::Expression,
            "x-init" | "x-effect" => Alpine::Statements,
            "x-for" => Alpine::For,
            "x-intersect" | "x-intersect:enter" | "x-intersect:leave" => Alpine::Handler,
            "x-cloak" | "x-ignore" | "x-ref" | "x-teleport" | "x-transition" => return Plain,
            _ if directive.starts_with("x-bind:") => Alpine::Binding,
            _ if directive.starts_with("x-on:")
                || name
                    .strip_prefix('@')
                    .is_some_and(|event| !event.is_empty()) =>
            {
                Alpine::Handler
            }
            _ => return Plain,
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
        for (tag, name, expected) in [
            ("input", ":value", AttributeKind::Alpine(Alpine::Binding)),
            ("x-input", ":value", AttributeKind::BladeBinding),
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
                ElementKind::classify(tag).attribute(name),
                expected,
                "{tag} {name}",
            );
        }
    }
}
