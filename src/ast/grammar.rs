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

    // Candidate role only. The directive stack checks the matching opener.
    pub(crate) fn control_role(&self) -> Option<BlockRole> {
        let name = self.keyword.as_str();
        if let Some(opener) = name.strip_prefix("end") {
            let spec = block_spec(opener)?;
            return (self.arguments.is_empty()
                && spec.kind.is_control_flow()
                && spec.ends.contains(&name))
            .then_some(BlockRole::Close);
        }
        if name.starts_with("else") || (name == "empty" && self.arguments.is_empty()) {
            return Some(BlockRole::Alternate);
        }
        let spec = block_opener(name, self.arguments)?;
        (spec.kind.is_control_flow() && spec.accepts(self.arguments)).then_some(BlockRole::Open)
    }

    pub(super) fn is_unknown_bare(&self) -> bool {
        let name = self.keyword.as_str();
        self.arguments.is_empty()
            && !is_leaf(name, "")
            && block_opener(name, "").is_none()
            && !is_branch_or_closer(name)
            && !matches!(name, "php" | "verbatim" | "case" | "default")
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArgumentPolicy {
    Required,
    Optional,
    Bare,
}

impl ArgumentPolicy {
    fn accepts(self, arguments: &str) -> bool {
        match self {
            ArgumentPolicy::Required => !arguments.is_empty(),
            ArgumentPolicy::Optional => true,
            ArgumentPolicy::Bare => arguments.is_empty(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockKind {
    Conditional,
    Once,
    For,
    Foreach,
    While,
    Forelse,
    PushIf,
    Container,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockRole {
    Open,
    Alternate,
    Close,
}

impl BlockKind {
    fn is_control_flow(self) -> bool {
        self == Self::Conditional || self.is_loop()
    }

    pub(crate) fn is_loop(self) -> bool {
        matches!(
            self,
            Self::For | Self::Foreach | Self::While | Self::Forelse
        )
    }
}

pub(crate) struct BlockSpec {
    pub(crate) ends: &'static [&'static str],
    pub(crate) arguments: ArgumentPolicy,
    pub(crate) kind: BlockKind,
}

impl BlockSpec {
    fn new(ends: &'static [&'static str], arguments: ArgumentPolicy, kind: BlockKind) -> Self {
        Self {
            ends,
            arguments,
            kind,
        }
    }

    pub(crate) fn accepts(&self, arguments: &str) -> bool {
        self.arguments.accepts(arguments)
    }

    pub(crate) fn closers(&self) -> Vec<String> {
        self.ends.iter().map(|end| (*end).into()).collect()
    }
}

pub(crate) fn block_opener(name: &str, arguments: &str) -> Option<BlockSpec> {
    let spec = block_spec(name)?;
    if (name == "empty" && arguments.is_empty())
        || (spec.arguments == ArgumentPolicy::Bare && !arguments.is_empty())
    {
        return None;
    }
    Some(spec)
}

const SECTION_ENDS: &[&str] = &["endsection", "show", "stop", "append", "overwrite"];

pub(crate) fn block_spec(name: &str) -> Option<BlockSpec> {
    use ArgumentPolicy::{Bare, Optional, Required};
    use BlockKind::{Conditional, Container, For, Foreach, Forelse, PushIf, While};
    Some(match name {
        "if" | "sectionmissing" | "hasstack" => BlockSpec::new(&["endif"], Required, Conditional),
        "hassection" => BlockSpec::new(&["endif", "endhassection"], Required, Conditional),
        "unless" => BlockSpec::new(&["endunless"], Required, Conditional),
        "isset" => BlockSpec::new(&["endisset", "endif"], Required, Conditional),
        "empty" => BlockSpec::new(&["endempty"], Required, Conditional),
        "auth" => BlockSpec::new(&["endauth"], Optional, Conditional),
        "guest" => BlockSpec::new(&["endguest"], Optional, Conditional),
        "production" => BlockSpec::new(&["endproduction"], Optional, Conditional),
        "env" => BlockSpec::new(&["endenv"], Required, Conditional),
        "session" => BlockSpec::new(&["endsession"], Required, Conditional),
        "context" => BlockSpec::new(&["endcontext"], Required, Conditional),
        "fragment" => BlockSpec::new(&["endfragment"], Required, Container),
        "lang" => BlockSpec::new(&["endlang"], Bare, Container),
        "style" => BlockSpec::new(&["endstyle"], Bare, Container),
        "persist" => BlockSpec::new(&["endpersist"], Required, Container),
        "assets" => BlockSpec::new(&["endassets"], Bare, Container),
        "script" => BlockSpec::new(&["endscript"], Bare, Container),
        "teleport" => BlockSpec::new(&["endteleport"], Required, Container),
        "can" => BlockSpec::new(&["endcan"], Required, Conditional),
        "cannot" => BlockSpec::new(&["endcannot"], Required, Conditional),
        "canany" => BlockSpec::new(&["endcanany"], Required, Conditional),
        "error" => BlockSpec::new(&["enderror"], Required, Conditional),
        "for" => BlockSpec::new(&["endfor"], Required, For),
        "foreach" => BlockSpec::new(&["endforeach"], Required, Foreach),
        "forelse" => BlockSpec::new(&["endforelse"], Required, Forelse),
        "while" => BlockSpec::new(&["endwhile"], Required, While),
        "switch" => BlockSpec::new(&["endswitch"], Required, Container),
        "component" => BlockSpec::new(&["endcomponent", "endcomponentfirst"], Required, Container),
        "componentfirst" => BlockSpec::new(&["endcomponentfirst"], Required, Container),
        "slot" => BlockSpec::new(&["endslot"], Required, Container),
        "section" => BlockSpec::new(SECTION_ENDS, Required, Container),
        "push" => BlockSpec::new(&["endpush"], Required, Container),
        "pushif" => BlockSpec::new(&["endpushif"], Required, PushIf),
        "prepend" => BlockSpec::new(&["endprepend"], Required, Container),
        "pushonce" => BlockSpec::new(&["endpushonce"], Required, Container),
        "prependonce" => BlockSpec::new(&["endprependonce"], Required, Container),
        "once" => BlockSpec::new(&["endonce"], Optional, BlockKind::Once),
        "role" => BlockSpec::new(&["endrole"], Required, Conditional),
        "hasrole" => BlockSpec::new(&["endhasrole"], Required, Conditional),
        "hasanyrole" => BlockSpec::new(&["endhasanyrole"], Required, Conditional),
        "hasallroles" => BlockSpec::new(&["endhasallroles"], Required, Conditional),
        "hasexactroles" => BlockSpec::new(&["endhasexactroles"], Required, Conditional),
        "unlessrole" => BlockSpec::new(&["endunlessrole"], Required, Conditional),
        "permission" => BlockSpec::new(&["endpermission"], Required, Conditional),
        _ => return None,
    })
}

pub(crate) fn php_control(name: &str) -> Option<&'static str> {
    match block_spec(name)?.kind {
        BlockKind::Foreach | BlockKind::Forelse => Some("foreach"),
        BlockKind::For => Some("for"),
        _ => None,
    }
}

pub(crate) fn is_custom_leaf(name: &str, arguments: &str) -> bool {
    is_custom_name(name) && is_condition(arguments)
}

pub(super) fn is_branch_or_closer(name: &str) -> bool {
    name.starts_with("end")
        || name.starts_with("else")
        || name == "empty"
        || SECTION_ENDS.contains(&name)
}

pub(super) fn is_custom_name(name: &str) -> bool {
    !is_branch_or_closer(name)
        && !matches!(name, "verbatim" | "case" | "default")
        && leaf_spec(name).is_none()
        && block_opener(name, "").is_none()
}

pub(crate) fn is_alternate(opener: &str, name: &str, arguments: &str) -> bool {
    match block_spec(opener).map(|spec| spec.kind) {
        Some(BlockKind::Forelse) => return name == "empty" && arguments.is_empty(),
        Some(BlockKind::PushIf) => {
            return matches!(name, "elsepushif" | "elsepush") && is_condition(arguments);
        }
        Some(kind) if kind.is_loop() || kind == BlockKind::Container => return false,
        _ if opener == "case" => return false,
        _ => {}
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

#[derive(PartialEq, Eq)]
enum LeafKind {
    Output,
    Setup,
    Attribute,
    ScriptValue,
}

struct LeafSpec {
    kind: LeafKind,
    arguments: ArgumentPolicy,
}

fn leaf_spec(name: &str) -> Option<LeafSpec> {
    use ArgumentPolicy::{Bare, Optional, Required};
    use LeafKind::{Attribute, Output, ScriptValue, Setup};
    let (kind, arguments) = match name {
        "csrf" | "parent" | "vitereactrefresh" => (Output, Bare),
        "true" | "false" | "this" => (ScriptValue, Bare),
        "js" | "json" | "entangle" => (ScriptValue, Required),
        "props" | "aware" | "use" | "inject" | "php" | "unset" => (Setup, Required),
        "class" | "style" | "bool" | "checked" | "selected" | "disabled" | "readonly"
        | "required" => (Attribute, Required),
        "dd"
        | "dump"
        | "vite"
        | "fonts"
        | "fluxscripts"
        | "fluxappearance"
        | "livewirestyles"
        | "livewirescripts"
        | "livewirescriptconfig"
        | "break"
        | "continue" => (Output, Optional),
        "extends" | "extendsfirst" | "each" | "include" | "includeif" | "includewhen"
        | "includeunless" | "includefirst" | "includeisolated" | "yield" | "stack" | "lang"
        | "choice" | "method" | "livewire" | "script" => (Output, Required),
        _ => return None,
    };
    Some(LeafSpec { kind, arguments })
}

pub(crate) fn is_leaf(name: &str, arguments: &str) -> bool {
    if matches!(name, "section" | "slot") {
        return is_condition(arguments) && has_multiple_arguments(arguments);
    }
    leaf_spec(name).is_some_and(|spec| {
        spec.arguments.accepts(arguments) && (arguments.is_empty() || is_condition(arguments))
    })
}

pub(crate) fn is_setup_directive(name: &str) -> bool {
    leaf_spec(name).is_some_and(|spec| spec.kind == LeafKind::Setup)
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
    leaf_spec(name).is_some_and(|spec| spec.kind == LeafKind::Attribute)
}

pub(crate) fn is_script_directive(name: &str) -> bool {
    leaf_spec(name).is_some_and(|spec| spec.kind == LeafKind::ScriptValue)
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
