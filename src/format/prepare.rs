use super::{
    Boundary, LoweredTemplate, MARKER, SCRIPT_SOURCE_MARKER, STYLE_RULE_MARKER, SkipReason,
    TemplateProjection, ValidatedTemplate,
    component::{BindingPass, format_parsed_bindings, is_variable_name},
    embedded::{self, Language, Layout},
    inline::{self, InlineProjection},
    normal_markup_context, record_parent, related_opening,
};
use crate::ast::{AttributeKind, ElementKind, template::BoundaryKind};
use crate::engine::{Engine, with_allocator};
use oxc_allocator::Allocator;
use oxc_formatter_htmlish::{
    HtmlishFormatOptions, HtmlishVariant, ParsedHtmlish, parse_for_format,
};
use oxc_htmlish_parser::{
    Dialect, Parser,
    ast::{Element, Namespace, Node, NodeId, NodeKind, Quote, Root},
};
use std::{borrow::Cow, fmt::Write as _};

pub(super) struct MaskedMarkup {
    pub text: String,
    pub locations: Vec<(usize, Option<usize>)>,
}

impl MaskedMarkup {
    fn location(&self, offset: usize) -> Option<usize> {
        let next = self
            .locations
            .partition_point(|(start, _)| *start <= offset);
        self.locations.get(next.checked_sub(1)?)?.1
    }
}

#[derive(Default)]
struct Contexts {
    has_self_closing_html: bool,
    has_alpine: bool,
    has_component_bindings: bool,
    script_sources: Vec<String>,
    parents: Vec<NodeId>,
    style_rules: usize,
    embedded_bodies: Vec<(NodeId, String)>,
    replacements: Vec<(String, String)>,
    boundary_deltas: Vec<(usize, isize)>,
}

fn unsupported(line: Option<usize>) -> SkipReason {
    SkipReason::new(
        "Blade syntax is in an unsupported HTML, attribute, script, or style context",
        line,
    )
}

impl<'parsed, 'a> LoweredTemplate<'parsed, 'a> {
    pub(super) fn validate_and_prepare(
        mut self,
        markup: MaskedMarkup,
        engine: &Engine,
    ) -> Result<TemplateProjection<'parsed, 'a>, SkipReason> {
        with_allocator(|allocator| {
            let masked = markup.text.as_str();
            let location = |offset| markup.location(offset);
            let parsed = parse_for_format(
                allocator,
                masked,
                &HtmlishFormatOptions {
                    variant: HtmlishVariant::Xhtml,
                    ..HtmlishFormatOptions::default()
                },
            )
            .map_err(|error| {
                let label = error
                    .labels
                    .first()
                    .map(|label| (label.offset() as usize, label.len() as usize));
                let snippet = label
                    .and_then(|(offset, len)| masked.get(offset..offset + len))
                    .filter(|text| !text.contains(MARKER))
                    .map(|text| {
                        if text.contains(inline::MARKER) {
                            Cow::Owned(self.inline.restore_raw(text))
                        } else {
                            Cow::Borrowed(text)
                        }
                    })
                    .filter(|text| {
                        text.len() <= 80
                            && !text.contains(['\r', '\n'])
                            && !text.contains(inline::MARKER)
                    });
                let mut message = html_error_message(&error.to_string(), snippet.as_deref());
                if let Some((offset, _)) = label
                    && error.to_string().contains("unexpected end tag")
                    && let Some(hint) = self.unclosed_element_hint(masked, offset, location)
                {
                    write!(message, ": {hint}").unwrap();
                }
                SkipReason::new(message, label.and_then(|(offset, _)| location(offset)))
            })?;

            let mut contexts = Contexts::default();
            for node in &parsed.root.nodes {
                match &node.kind {
                    NodeKind::Element(element) => {
                        contexts.inspect_element(element, parsed.source, location)?
                    }
                    NodeKind::Text(_) => {
                        self.inspect_embedded(&parsed, node, &mut contexts, location)?
                    }
                    NodeKind::Comment(_) => {
                        self.inspect_boundary(&parsed, node, &mut contexts, location)?
                    }
                    _ => {}
                }
            }
            let Contexts {
                parents,
                style_rules,
                embedded_bodies,
                replacements,
                boundary_deltas,
                has_self_closing_html,
                has_alpine,
                has_component_bindings,
                script_sources,
            } = contexts;
            let validated = match self
                .inline
                .validate(parsed.root, parsed.source, &embedded_bodies)
            {
                Ok(validated)
                    if parents.len() == self.boundaries.len()
                        && style_rules == self.style_rules =>
                {
                    validated
                }
                Ok(_) => {
                    let line = self
                        .boundaries
                        .get(parents.len())
                        .and_then(|boundary| boundary.line);
                    return Err(unsupported(line));
                }
                Err((offset, message)) => {
                    if let Some(offset) = self
                        .inline
                        .unquoted_block_directive(parsed.root, parsed.source)
                    {
                        return Err(SkipReason::new(
                            "Blade block directive in an unquoted attribute value; quote the value",
                            location(offset),
                        ));
                    }
                    return Err(SkipReason::new(message, offset.and_then(location)));
                }
            };

            self.inline.use_validated(validated);
            let mut html_changed = !replacements.is_empty();
            if !replacements.is_empty() {
                let mut html = String::with_capacity(self.html.len());
                let mut remaining = self.html.as_str();
                for (markup, script) in replacements {
                    let Some((before, after)) = remaining.split_once(&markup) else {
                        return Err(unsupported(None));
                    };
                    html.push_str(before);
                    html.push_str(&script);
                    remaining = after;
                }
                html.push_str(remaining);
                self.html = html;
            }
            if let Some(html) = self.inline.measure_at_depth(
                &self.html,
                parsed.source,
                parsed.root,
                &boundary_deltas,
                &engine.php,
            ) {
                self.html = html;
                html_changed = true;
            }
            let reusable_root = (!html_changed
                && self.boundaries.is_empty()
                && self.style_rules == 0
                && parsed.source.len() == masked.len())
            .then_some(parsed.root);
            let validated = ValidatedTemplate {
                html: self.html,
                boundaries: self.boundaries,
                inline: self.inline,
                script_sources,
                variant: if has_self_closing_html {
                    HtmlishVariant::Xhtml
                } else {
                    HtmlishVariant::Html
                },
                has_alpine,
                has_component_bindings,
            };
            validated.prepare_layout(allocator, reusable_root, engine)
        })
    }
}

impl Contexts {
    fn inspect_element(
        &mut self,
        element: &Element<'_>,
        source: &str,
        location: impl Fn(usize) -> Option<usize>,
    ) -> Result<(), SkipReason> {
        self.has_self_closing_html |=
            element.namespace == Namespace::Html && element.self_closing && !element.void;
        let tag = element.name.slice(source);
        let owner = ElementKind::classify(tag);
        for attribute in &element.attributes {
            let name = attribute.name.slice(source);
            let kind = owner.attribute(name);
            if matches!(kind, AttributeKind::Alpine(_))
                && attribute
                    .value
                    .is_some_and(|value| value.quote != Quote::None)
            {
                self.has_alpine = true;
            }
            if kind == AttributeKind::BladeBinding && owner.is_component() {
                if let Some(variable) = name.strip_prefix(":$") {
                    if attribute.value.is_some() || !is_variable_name(variable) {
                        return Err(SkipReason::new(
                            format!("ambiguous component binding `{name}`"),
                            location(attribute.name.start as usize),
                        ));
                    }
                } else if attribute.value.is_none() {
                    return Err(SkipReason::new(
                        format!("ambiguous component binding `{name}`"),
                        location(attribute.name.start as usize),
                    ));
                } else {
                    self.has_component_bindings = true;
                }
            } else if owner.may_bind_php(element.self_closing)
                && kind == AttributeKind::UnknownBinding
                && attribute.value.is_some()
            {
                self.has_component_bindings = true;
            }
        }

        Ok(())
    }
}

impl LoweredTemplate<'_, '_> {
    fn inspect_embedded(
        &mut self,
        parsed: &ParsedHtmlish<'_>,
        node: &Node<'_>,
        contexts: &mut Contexts,
        location: impl Fn(usize) -> Option<usize>,
    ) -> Result<(), SkipReason> {
        let Some(parent) = node.parent else {
            return Ok(());
        };
        let NodeKind::Element(element) = &parsed.root[parent].kind else {
            return Ok(());
        };
        if !matches!(element.key, "script" | "style")
            || !matches!(element.namespace, Namespace::Html | Namespace::Svg)
        {
            return Ok(());
        }
        let Contexts {
            parents,
            style_rules,
            embedded_bodies,
            replacements,
            ..
        } = contexts;
        let text = node.span.slice(parsed.source);
        let style_rule_count = if element.key == "style" {
            let count = text.matches(STYLE_RULE_MARKER).count();
            *style_rules += count;
            count
        } else {
            0
        };
        if text.matches(MARKER).count() > style_rule_count {
            let language = if element.key == "script" {
                inline::script_type(element, parsed.source, true).map(Language::Script)
            } else {
                embedded::style_variant(element, parsed.source).map(Language::Style)
            };
            let boundary_line = self
                .boundaries
                .get(parents.len())
                .and_then(|boundary| boundary.line);
            let Some(language) = language else {
                return Err(SkipReason::new(
                    format!(
                        "unsupported language for Blade directives in <{}>",
                        element.key
                    ),
                    boundary_line,
                ));
            };
            let first = self
                .boundaries
                .get(parents.len())
                .map(|boundary| boundary.marker.clone());
            let first_replacement = replacements.len();
            let Some(body) = embedded::project(
                text,
                language,
                &mut self.boundaries,
                parents,
                parent,
                replacements,
            ) else {
                return Err(SkipReason::new(
                    format!(
                        "Blade boundaries split unsupported code in <{}>",
                        element.key
                    ),
                    boundary_line,
                ));
            };
            if matches!(language, Language::Script(_))
                && let Some(attribute) = element.attributes.iter().find(|attribute| {
                    attribute.value.is_some()
                        && attribute
                            .name
                            .slice(parsed.source)
                            .eq_ignore_ascii_case("src")
                })
            {
                let Some((prefix, _)) = first.as_deref().and_then(|marker| text.split_once(marker))
                else {
                    return Err(unsupported(location(node.span.start as usize)));
                };
                let tag = element.start_tag.slice(parsed.source);
                let name = attribute.name.slice(parsed.source);
                let start = (attribute.name.start - element.start_tag.start) as usize;
                let mut temporary = tag.to_owned();
                let id = contexts.script_sources.len();
                temporary.replace_range(
                    start..start + name.len(),
                    &format!("{SCRIPT_SOURCE_MARKER}{id}"),
                );
                let (before, after) = &mut replacements[first_replacement];
                *before = format!("{tag}{prefix}{before}");
                *after = format!("{temporary}{prefix}{after}");
                contexts.script_sources.push(name.to_owned());
            }
            embedded_bodies.push((parent, body));
        }

        Ok(())
    }

    fn inspect_boundary(
        &mut self,
        parsed: &ParsedHtmlish<'_>,
        node: &Node<'_>,
        contexts: &mut Contexts,
        location: impl Fn(usize) -> Option<usize> + Copy,
    ) -> Result<(), SkipReason> {
        let Contexts {
            parents,
            replacements,
            boundary_deltas,
            ..
        } = contexts;
        let comment = node.span.slice(parsed.source);
        if !comment.contains(MARKER) {
            return Ok(());
        }
        let Some(boundary) = self.boundaries.get_mut(parents.len()) else {
            return Err(unsupported(location(node.span.start as usize)));
        };
        let Some(parent) = node.parent else {
            return Err(unsupported(location(node.span.start as usize)));
        };
        if comment != boundary.marker {
            return Err(unsupported(location(node.span.start as usize)));
        }
        if !normal_markup_context(parsed.root, parent, true) {
            return Err(unsupported(boundary.line));
        }

        let opening = related_opening(boundary.kind);
        if !record_parent(boundary, parents, parent) {
            let line = boundary.line;
            let current = boundary.directive_source().map(str::to_owned);
            let opener_boundary = opening.and_then(|index| self.boundaries.get(index));
            let opener = opener_boundary.and_then(Boundary::directive_source);
            let opener_line = opener_boundary.and_then(|boundary| boundary.line);
            let open_parent = opening.and_then(|index| parents.get(index).copied());
            let element_note = crossing_element_note(
                parsed.root,
                parsed.source,
                &self.inline,
                open_parent,
                parent,
                location,
            );
            let message = match opener {
                Some(opener) => {
                    let opener_ref = match opener_line {
                        Some(opener_line) => format!("`{opener}` (line {opener_line})"),
                        None => format!("`{opener}`"),
                    };
                    let current_ref = match current {
                        Some(current) => format!("`{current}`"),
                        None => "this directive".to_owned(),
                    };
                    match element_note {
                        Some(note) => format!(
                            "Blade branches cross HTML tag boundaries; {opener_ref} and {current_ref} are in different HTML elements ({note})"
                        ),
                        None => format!(
                            "Blade branches cross HTML tag boundaries; {opener_ref} and {current_ref} are in different HTML elements"
                        ),
                    }
                }
                None => "Blade branches cross HTML tag boundaries".to_owned(),
            };
            return Err(SkipReason::new(message, line));
        }
        if !matches!(boundary.kind, BoundaryKind::Literal) {
            let layout = match &parsed.root[parent].kind {
                NodeKind::Element(element) if element.namespace == Namespace::Svg => Layout::Svg,
                _ if !normal_markup_context(parsed.root, parent, false) => Layout::Phrasing,
                _ => Layout::Markup,
            };
            if !matches!(layout, Layout::Markup) {
                let markup = boundary.project();
                boundary.layout = layout;
                replacements.push((markup, boundary.project()));
            }
            match boundary.kind {
                BoundaryKind::Open | BoundaryKind::OpenCase { .. } => {
                    boundary_deltas.push((node.span.start as usize, 1));
                }
                BoundaryKind::Close(_) => {
                    boundary_deltas.push((node.span.start as usize, -1));
                }
                _ => {}
            }
        }

        Ok(())
    }

    /// Names the innermost element still open at a rejected end tag, and the
    /// directive that ends its branch first.
    fn unclosed_element_hint(
        &self,
        masked: &str,
        end_tag_offset: usize,
        location: impl Fn(usize) -> Option<usize>,
    ) -> Option<String> {
        let before_end_tag = masked.get(..end_tag_offset)?;
        let allocator = Allocator::default();
        let parsed = parse_for_format(
            &allocator,
            before_end_tag,
            &HtmlishFormatOptions {
                variant: HtmlishVariant::Xhtml,
                ..HtmlishFormatOptions::default()
            },
        )
        .ok()?;
        let open_element = parsed
            .root
            .nodes
            .iter()
            .rev()
            .find_map(|node| match &node.kind {
                NodeKind::Element(element)
                    if element.end_tag.is_none()
                        && !element.void
                        && !element.self_closing
                        && node.span.end as usize == before_end_tag.len() =>
                {
                    Some(element)
                }
                _ => None,
            })?;
        let raw_name = open_element.name.slice(parsed.source);
        if raw_name.contains(MARKER) {
            return None;
        }
        let name: Cow<'_, str> = if raw_name.contains(inline::MARKER) {
            let restored = self.inline.restore_raw(raw_name);
            if restored.contains(inline::MARKER)
                || restored.contains(['\r', '\n'])
                || restored.len() > 80
            {
                return None;
            }
            Cow::Owned(restored)
        } else {
            Cow::Borrowed(raw_name)
        };
        let element_start = open_element.start_tag.start as usize;
        let element = match location(element_start) {
            Some(line) => format!("`<{name}>` opened on line {line}"),
            None => format!("`<{name}>`"),
        };
        let marker_offsets: Vec<_> = self
            .boundaries
            .iter()
            .map(|boundary| masked.find(&boundary.marker))
            .collect();
        let branch_end = self
            .boundaries
            .iter()
            .zip(&marker_offsets)
            .find(|(boundary, offset)| {
                let (BoundaryKind::Switch(related) | BoundaryKind::Close(related)) = boundary.kind
                else {
                    return false;
                };
                let opened_before_element = marker_offsets
                    .get(related.opening)
                    .copied()
                    .flatten()
                    .is_some_and(|opening| opening < element_start);
                opened_before_element
                    && offset
                        .is_some_and(|offset| (element_start..end_tag_offset).contains(&offset))
            });
        let Some((boundary, _)) = branch_end else {
            return Some(format!("{element} is still open"));
        };
        let directive = boundary.directive_source().map_or_else(
            || "the end of its Blade branch".to_owned(),
            |source| format!("`{source}`"),
        );
        Some(match boundary.line {
            Some(line) => format!("{element} is not closed before {directive} on line {line}"),
            None => format!("{element} is not closed before {directive}"),
        })
    }
}

fn html_error_message(error: &str, snippet: Option<&str>) -> String {
    let error = error
        .rsplit_once(" at ")
        .filter(|(_, span)| {
            span.split_once("..").is_some_and(|(start, end)| {
                [start, end]
                    .iter()
                    .all(|offset| offset.parse::<usize>().is_ok())
            })
        })
        .map_or(error, |(message, _)| message);
    let error = error.strip_prefix("Syntax error: ").unwrap_or(error);
    match snippet {
        Some(snippet) if !snippet.trim().is_empty() => {
            format!(
                "template HTML could not be parsed: {error} `{}`",
                snippet.trim()
            )
        }
        _ => format!("template HTML could not be parsed: {error}"),
    }
}

fn crossing_element_note(
    root: &Root<'_>,
    source: &str,
    inline: &InlineProjection<'_, '_>,
    open_parent: Option<NodeId>,
    current_parent: NodeId,
    location: impl Fn(usize) -> Option<usize>,
) -> Option<String> {
    let format_tag = |id: NodeId| -> Option<(String, Option<usize>)> {
        let NodeKind::Element(element) = &root[id].kind else {
            return None;
        };
        let raw_name = element.name.slice(source);
        if raw_name.contains(MARKER) {
            return None;
        }
        let name = if raw_name.contains(inline::MARKER) {
            let restored = inline.restore_raw(raw_name);
            if restored.contains(inline::MARKER)
                || restored.contains(['\r', '\n'])
                || restored.len() > 80
            {
                return None;
            }
            restored
        } else {
            raw_name.to_owned()
        };
        Some((name, location(element.start_tag.start as usize)))
    };
    let mut ancestor = current_parent;
    let is_descendant = open_parent.is_some_and(|open| {
        while ancestor != NodeId::DOCUMENT {
            if ancestor == open {
                return true;
            }
            ancestor = root[ancestor].parent.unwrap_or(NodeId::DOCUMENT);
        }
        open == NodeId::DOCUMENT && current_parent != NodeId::DOCUMENT
    });
    if is_descendant && let Some((name, line)) = format_tag(current_parent) {
        return Some(match line {
            Some(line) => format!("`<{name}>` opened on line {line} is still open"),
            None => format!("`<{name}>` is still open"),
        });
    }
    if let Some(open) = open_parent
        && let Some((name, line)) = format_tag(open)
    {
        return Some(match line {
            Some(line) => format!("`<{name}>` opened on line {line} was closed inside this branch"),
            None => format!("`<{name}>` was closed inside this branch"),
        });
    }
    None
}

struct LayoutMarkup<'h> {
    allocator: &'h Allocator,
    html: &'h str,
    parsed: std::cell::OnceCell<Option<&'h Root<'h>>>,
}

impl<'h> LayoutMarkup<'h> {
    fn new(allocator: &'h Allocator, html: &'h str) -> Self {
        Self {
            allocator,
            html,
            parsed: std::cell::OnceCell::new(),
        }
    }

    fn with_parsed(allocator: &'h Allocator, html: &'h str, root: Option<&'h Root<'h>>) -> Self {
        let parsed = std::cell::OnceCell::new();
        if let Some(root) = root {
            let _ = parsed.set(Some(root));
        }
        Self {
            allocator,
            html,
            parsed,
        }
    }

    fn with_root<T>(&self, apply: impl FnOnce(&'h str, &'h Root<'h>) -> Option<T>) -> Option<T> {
        let root = *self
            .parsed
            .get_or_init(|| {
                Parser::new(self.allocator, self.html, Dialect::Xhtml)
                    .parse()
                    .ok()
                    .map(|root| &*self.allocator.alloc(root))
            })
            .as_ref()?;
        apply(self.html, root)
    }
}

impl<'parsed, 'a> ValidatedTemplate<'parsed, 'a> {
    fn prepare_layout<'h>(
        mut self,
        allocator: &'h Allocator,
        reusable_root: Option<&'h Root<'h>>,
        engine: &Engine,
    ) -> Result<TemplateProjection<'parsed, 'a>, SkipReason> {
        // Each step reuses the parsed markup until one of them rewrites it.
        let mut html = self.html;
        let mut markup = LayoutMarkup::with_parsed(allocator, &html, reusable_root);
        if !self.inline.is_empty() || self.has_component_bindings {
            let protected = markup
                .with_root(|html, root| self.inline.protect_literals(html, root))
                .ok_or_else(|| unsupported(None))?;
            if let Cow::Owned(protected) = protected {
                html = protected;
                markup = LayoutMarkup::new(allocator, &html);
            }
            if self.inline.has_directives()
                && let Some(separated) = markup.with_root(|html, root| {
                    self.inline.separate_attribute_names_with_root(html, root)
                })
            {
                html = separated;
                markup = LayoutMarkup::new(allocator, &html);
                self.has_alpine = true;
                self.has_component_bindings = true;
            }
            if self.has_component_bindings {
                let result = markup.with_root(|html, root| {
                    Some(format_parsed_bindings(
                        html,
                        root,
                        engine,
                        BindingPass::BeforeLayout,
                    ))
                });
                match result {
                    Some(bindings) => {
                        self.has_component_bindings = bindings.needs_after_layout;
                        if let Some(bound) = bindings.html {
                            html = bound;
                            markup = LayoutMarkup::new(allocator, &html);
                        }
                    }
                    None => {}
                }
            }
        } else if !self.inline.check_protected_markers(&html) {
            return Err(unsupported(None));
        }
        let ast_layout = if self.inline.has_echoes() {
            markup.with_root(|html, root| self.inline.ast_layout_with_root(html, root, engine))
        } else {
            None
        };
        self.html = html;
        Ok(TemplateProjection {
            validated: self,
            ast_layout,
        })
    }
}
