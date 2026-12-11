//! Blade directive names, argument forms, and relationships.

use crate::php::{condition_end, has_multiple_arguments};

pub(crate) struct Directive<'a> {
    pub(crate) source: &'a str,
    pub(crate) name: &'a str,
    pub(crate) keyword: String,
    pub(crate) arguments: &'a str,
}

impl<'a> Directive<'a> {
    fn new(source: &'a str, name: &'a str, arguments: &'a str) -> Self {
        Self {
            source,
            name,
            keyword: name.to_ascii_lowercase(),
            arguments,
        }
    }

    pub(crate) fn parse(source: &'a str) -> Option<Self> {
        let (name, arguments) = split_directive(source)?;
        Some(Self::new(source, name, arguments))
    }

    pub(crate) fn prefix(&self) -> &'a str {
        &self.source[..self.source.len() - self.arguments.len()]
    }
}

pub(crate) fn split_directive(line: &str) -> Option<(&str, &str)> {
    let directive = line.strip_prefix('@')?;
    if !directive
        .as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
    {
        return None;
    }
    let word_len = |text: &str| {
        text.bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            .count()
    };
    let mut end = word_len(directive);
    if let Some(suffix) = directive[end..].strip_prefix("::") {
        let length = word_len(suffix);
        if length != 0 {
            end += 2 + length;
        }
    }
    let name = &directive[..end];
    // Laravel only reads arguments after spaces or tabs. A condition is the
    // exception: without its arguments it cannot compile, so join the next line.
    let arguments = if space_before_arguments(name) {
        directive[end..].trim_start()
    } else {
        directive[end..].trim_start_matches([' ', '\t'])
    };
    Some((name, arguments))
}

pub(crate) fn directive_head(source: &str) -> Option<Directive<'_>> {
    let (name, arguments) = split_directive(source)?;
    let name_end = name.len() + 1;
    if !(source[name_end..].is_empty()
        || source[name_end..].starts_with([
            ' ', '\t', '\r', '\n', '(', '<', '>', '\'', '"', ',', ';', '.', '!', '?', '{', ')',
            ']', '}',
        ]))
    {
        return None;
    }
    let (arguments, end) = if arguments.starts_with('(') {
        let end = condition_end(arguments)?;
        (&arguments[..end], source.len() - arguments.len() + end)
    } else {
        ("", name_end)
    };
    Some(Directive::new(&source[..end], name, arguments))
}

pub(crate) fn block_opener(name: &str, arguments: &str) -> Option<(&'static [&'static str], bool)> {
    Some(match name {
        "if" | "sectionmissing" | "hasstack" => (&["endif"], false),
        "hassection" => (&["endif", "endhassection"], false),
        "unless" => (&["endunless"], false),
        "isset" => (&["endisset", "endif"], false),
        "empty" if !arguments.is_empty() => (&["endempty"], false),
        "auth" => (&["endauth"], true),
        "guest" => (&["endguest"], true),
        "production" => (&["endproduction"], true),
        "env" => (&["endenv"], false),
        "session" => (&["endsession"], false),
        "context" => (&["endcontext"], false),
        "fragment" => (&["endfragment"], false),
        "lang" if arguments.is_empty() => (&["endlang"], true),
        "style" if arguments.is_empty() => (&["endstyle"], true),
        "persist" => (&["endpersist"], false),
        "assets" if arguments.is_empty() => (&["endassets"], true),
        "script" if arguments.is_empty() => (&["endscript"], true),
        "teleport" => (&["endteleport"], false),
        "can" => (&["endcan"], false),
        "cannot" => (&["endcannot"], false),
        "canany" => (&["endcanany"], false),
        "error" => (&["enderror"], false),
        "for" => (&["endfor"], false),
        "foreach" => (&["endforeach"], false),
        "forelse" => (&["endforelse"], false),
        "while" => (&["endwhile"], false),
        "switch" => (&["endswitch"], false),
        "component" => (&["endcomponent", "endcomponentfirst"], false),
        "componentfirst" => (&["endcomponentfirst"], false),
        "slot" => (&["endslot"], false),
        "section" => (
            &["endsection", "show", "stop", "append", "overwrite"],
            false,
        ),
        "push" => (&["endpush"], false),
        "pushif" => (&["endpushif"], false),
        "prepend" => (&["endprepend"], false),
        "pushonce" => (&["endpushonce"], false),
        "prependonce" => (&["endprependonce"], false),
        "once" => (&["endonce"], true),
        "role" => (&["endrole"], false),
        "hasrole" => (&["endhasrole"], false),
        "hasanyrole" => (&["endhasanyrole"], false),
        "hasallroles" => (&["endhasallroles"], false),
        "hasexactroles" => (&["endhasexactroles"], false),
        "unlessrole" => (&["endunlessrole"], false),
        "permission" => (&["endpermission"], false),
        _ => return None,
    })
}

pub(crate) fn is_custom_leaf(name: &str, arguments: &str) -> bool {
    is_custom_name(name) && is_condition(arguments)
}

pub(super) fn is_custom_name(name: &str) -> bool {
    !name.starts_with("end")
        && !name.starts_with("else")
        && !matches!(
            name,
            "verbatim" | "empty" | "case" | "default" | "show" | "stop" | "append" | "overwrite"
        )
        && !is_argument_leaf(name)
        && !is_leaf(name, "")
        && block_opener(name, "").is_none()
}

pub(crate) fn is_alternate(opener: &str, name: &str, arguments: &str) -> bool {
    if opener == "forelse" {
        return name == "empty" && arguments.is_empty();
    }
    if opener == "pushif" {
        return matches!(name, "elsepushif" | "elsepush") && is_condition(arguments);
    }
    if matches!(
        opener,
        "for"
            | "foreach"
            | "while"
            | "switch"
            | "case"
            | "component"
            | "componentfirst"
            | "slot"
            | "section"
            | "push"
            | "prepend"
            | "pushonce"
            | "prependonce"
            | "fragment"
            | "lang"
            | "style"
            | "persist"
            | "assets"
            | "script"
            | "teleport"
    ) {
        return false;
    }
    if name == "else" {
        return arguments.is_empty();
    }
    if name == "elseif" {
        return is_condition(arguments);
    }
    match (opener, name) {
        ("auth" | "guest", "elseauth" | "elseguest") | ("env", "elseenv") => {
            arguments.is_empty() || is_condition(arguments)
        }
        ("can", "elsecan") | ("cannot", "elsecannot") | ("canany", "elsecanany") => {
            is_condition(arguments)
        }
        _ => name.strip_prefix("else").is_some_and(|name| {
            (name == opener || Some(name) == opener.strip_prefix("unless"))
                && (arguments.is_empty() || is_condition(arguments))
        }),
    }
}

pub(super) fn is_terminal_alternate(name: &str, arguments: &str) -> bool {
    matches!(name, "else" | "empty" | "elsepush")
        || (arguments.is_empty() && matches!(name, "elseauth" | "elseguest" | "elseenv"))
}

pub(crate) fn is_leaf(name: &str, arguments: &str) -> bool {
    match name {
        "csrf" | "parent" | "vitereactrefresh" | "true" | "false" | "this" => arguments.is_empty(),
        "dd"
        | "dump"
        | "vite"
        | "fonts"
        | "fluxscripts"
        | "fluxappearance"
        | "livewirestyles"
        | "livewirescripts"
        | "livewirescriptconfig" => arguments.is_empty() || is_condition(arguments),
        "section" | "slot" => is_condition(arguments) && has_multiple_arguments(arguments),
        "break" | "continue" => arguments.is_empty() || is_condition(arguments),
        _ => is_argument_leaf(name) && is_condition(arguments),
    }
}

fn is_argument_leaf(name: &str) -> bool {
    matches!(
        name,
        "extends"
            | "extendsfirst"
            | "each"
            | "include"
            | "includeif"
            | "includewhen"
            | "includeunless"
            | "includefirst"
            | "includeisolated"
            | "yield"
            | "stack"
            | "lang"
            | "choice"
            | "json"
            | "js"
            | "bool"
            | "inject"
            | "method"
            | "unset"
            | "use"
            | "livewire"
            | "props"
            | "aware"
            | "php"
            | "class"
            | "style"
            | "checked"
            | "selected"
            | "disabled"
            | "readonly"
            | "required"
            | "script"
            | "entangle"
    )
}

pub(crate) fn is_condition(expression: &str) -> bool {
    condition_end(expression).is_some_and(|end| expression[end..].trim().is_empty())
}

pub(crate) fn space_before_arguments(name: &str) -> bool {
    matches!(
        name,
        "if" | "unless" | "elseif" | "for" | "foreach" | "while"
    )
}

pub(crate) fn is_attribute_directive(name: &str) -> bool {
    matches!(
        name,
        "class" | "style" | "bool" | "checked" | "selected" | "disabled" | "readonly" | "required"
    )
}

pub(crate) fn is_script_directive(name: &str) -> bool {
    matches!(name, "js" | "json" | "true" | "false" | "entangle" | "this")
}

pub(crate) fn starts_inline_directive(source: &str) -> bool {
    directive_head(source).is_some_and(|directive| {
        let name = &directive.keyword;
        let arguments = directive.arguments;
        (!arguments.is_empty() && (is_attribute_directive(name) || is_script_directive(name)))
            || (directive.source.len() < source.len()
                && (is_leaf(name, arguments) || is_custom_leaf(name, arguments)))
    })
}
