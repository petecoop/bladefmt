use crate::php::echo_end;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EchoKind {
    Escaped,
    Raw,
    Client,
    EscapedRaw,
}

impl EchoKind {
    pub(crate) fn delimiters(self) -> (&'static str, &'static str) {
        match self {
            Self::Escaped => ("{{", "}}"),
            Self::Raw => ("{!!", "!!}"),
            Self::Client => ("@{{", "}}"),
            Self::EscapedRaw => ("@{!!", "!!}"),
        }
    }

    pub(crate) fn is_client(self) -> bool {
        matches!(self, Self::Client | Self::EscapedRaw)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Echo<'a> {
    pub kind: EchoKind,
    pub source: &'a str,
    pub expression: &'a str,
}

impl<'a> Echo<'a> {
    pub fn parse(source: &'a str) -> Option<(Self, usize)> {
        let kind = if source.starts_with("@{{") {
            EchoKind::Client
        } else if source.starts_with("@{!!") {
            EchoKind::EscapedRaw
        } else if source.starts_with("{{") && !source.starts_with("{{--") {
            EchoKind::Escaped
        } else if source.starts_with("{!!") {
            EchoKind::Raw
        } else {
            return None;
        };
        let (open, close) = kind.delimiters();
        let tail = &source[open.len()..];
        let end = echo_end(tail, close)?;
        let code = &tail[..end];
        let width = open.len() + end + close.len();
        Some((
            Self {
                kind,
                source: &source[..width],
                expression: code,
            },
            width,
        ))
    }
}
