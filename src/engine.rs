use std::io;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use mago_formatter::{
    presets::FormatterPreset,
    settings::{FormatSettings, RawFormatSettings},
};
use mago_php_version::PHPVersion;
use oxc_allocator::{Allocator, ArenaVec};
use oxc_config::GlobSet;
use oxc_formatter::{
    ArrowParentheses, AttributePosition, Expand, ExpressionLayout, ExpressionRoot,
    HtmlInJsTemplate, JsEmbeddedIn, JsFormatOptions, JsRoot, ProgramLayout, ProgramSemicolons,
    QuoteProperties, QuoteStyle, Semicolons, TrailingCommas,
};
use oxc_formatter_core::{
    CoreFormatOptions, DispatchRequest, DispatchResponse, Document, FormatDispatcher,
    FormatElement, FormatOptions, FormatSession, InputKind, SessionServices, map_text_in_ir,
};
use oxc_formatter_css::{CssEmbeddedIn, CssFormatOptions, CssVariant};
use oxc_formatter_htmlish::{
    CssInHtmlStyleAttribute, HtmlishEmbeddedIn, HtmlishFormatOptions, HtmlishVariant,
    JsInHtmlEventHandler, JsInVueTemplate,
};
use oxc_formatter_json::{JsonFormatOptions, JsonVariant};
use oxc_span::SourceType;
use serde::Deserialize;

use crate::config_cache::{ConfigCache, DEFAULT_TAILWIND_SORTER};
use crate::editorconfig::LayoutSettings;
use crate::php::PhpFormatter;
use crate::tailwind;

#[derive(Clone)]
pub struct Engine {
    html: HtmlishFormatOptions,
    js: JsFormatOptions,
    css: CssFormatOptions,
    json: JsonFormatOptions,
    core: CoreFormatOptions,
    embedded: bool,
    final_newline: bool,
    tailwind: Arc<tailwind::Sorter>,
    pub php: PhpFormatter,
    pub(crate) text_template: Option<crate::format::TextTemplate>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct MarkupContext<'a> {
    pub(crate) layout: Option<&'a crate::format::layout::Layout>,
    pub(crate) alpine_fragments: &'a [(usize, crate::format::script::CodeFragment)],
    pub(crate) skip_alpine: bool,
}

static DEFAULT_ENGINE: LazyLock<Engine> = LazyLock::new(|| {
    OxfmtConfig::default().into_engine(
        LayoutSettings::default(),
        &MagoConfig::default(),
        Arc::clone(&DEFAULT_TAILWIND_SORTER),
    )
});

impl Engine {
    pub(super) fn with_defaults() -> Self {
        DEFAULT_ENGINE.clone()
    }

    pub fn load(path: &Path, explicit: Option<&Path>) -> io::Result<Self> {
        Self::load_cached(path, explicit, &ConfigCache::default())
    }

    pub fn load_cached(
        path: &Path,
        explicit: Option<&Path>,
        cache: &ConfigCache,
    ) -> io::Result<Self> {
        let abs_buf;
        let path = if path.is_absolute() {
            path
        } else {
            abs_buf = std::path::absolute(path)?;
            abs_buf.as_path()
        };
        let dir_configs = cache.directory_configs(path)?;
        let explicit_buf;
        let config_path = match explicit {
            Some(explicit_path) if explicit_path.is_absolute() => Some(explicit_path),
            Some(explicit_path) => {
                explicit_buf = std::path::absolute(explicit_path)?;
                Some(explicit_buf.as_path())
            }
            None => dir_configs.oxfmt.as_deref(),
        };
        let mut engine = if !dir_configs.has_editorconfig
            && config_path.is_none()
            && dir_configs.mago.is_none()
            && Arc::ptr_eq(&dir_configs.tailwind, &DEFAULT_TAILWIND_SORTER)
        {
            DEFAULT_ENGINE.clone()
        } else {
            let layout = if dir_configs.has_editorconfig {
                LayoutSettings::for_path_cached(path, cache)?.unwrap_or_default()
            } else {
                LayoutSettings::default()
            };
            let mago = match dir_configs.mago.as_deref() {
                Some(mago_path) => Some(cache.mago_config(mago_path, |source| {
                    toml::from_str(source)
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
                })?),
                None => None,
            };
            let oxfmt = match config_path {
                Some(config_path) => {
                    let parsed = cache.oxfmt_config(config_path, ParsedOxfmtConfig::from_json)?;
                    parsed.resolve(path, config_path)?
                }
                None => OxfmtConfig::default(),
            };
            let default_mago = MagoConfig::default();
            oxfmt.into_engine(
                layout,
                mago.as_deref().unwrap_or(&default_mago),
                Arc::clone(&dir_configs.tailwind),
            )
        };
        engine.text_template = crate::format::text_template_for_path(path);
        Ok(engine)
    }

    pub(crate) fn sort_classes(&self, classes: &str) -> String {
        self.tailwind.sort_class_list(classes.to_owned())
    }

    pub fn format_html(&self, source: &str) -> io::Result<String> {
        self.format_markup(source, HtmlishVariant::Html, MarkupContext::default())
    }

    pub(crate) fn format_markup(
        &self,
        source: &str,
        variant: HtmlishVariant,
        context: MarkupContext<'_>,
    ) -> io::Result<String> {
        if source.trim().is_empty() {
            return Ok(String::new());
        }

        let mut code = self.print_html(source, variant, context)?;
        if !self.final_newline {
            code.truncate(code.trim_end().len());
        }
        Ok(code)
    }

    fn print_html(
        &self,
        source: &str,
        variant: HtmlishVariant,
        context: MarkupContext<'_>,
    ) -> io::Result<String> {
        let allocator = Allocator::default();
        let dispatcher = self.embedded.then(|| self.dispatcher());
        let sorter = Arc::clone(&self.tailwind);
        let session = FormatSession::with_services(
            &allocator,
            InputKind::PhysicalFile,
            SessionServices {
                dispatcher,
                tailwind_sorter: Some(Arc::new(move |classes| {
                    classes
                        .into_iter()
                        .map(|classes| sorter.sort_class_list(classes))
                        .collect()
                })),
                ..SessionServices::default()
            },
        );
        let options = HtmlishFormatOptions {
            variant,
            ..self.html.clone()
        };
        let alpine = (self.embedded && !context.skip_alpine)
            .then(|| {
                crate::alpine::Projection::new(
                    &session,
                    source,
                    &options,
                    &self.js,
                    context.alpine_fragments,
                )
            })
            .flatten();
        let input = alpine
            .as_ref()
            .map_or(source, |projection| projection.source.as_str());
        let formatted =
            oxc_formatter_htmlish::format_with_session(&session, input, options.clone()).map_err(
                |diagnostic| io::Error::new(io::ErrorKind::InvalidData, diagnostic.to_string()),
            )?;
        if alpine.is_some() || context.layout.is_some() {
            let document = formatted.document();
            let elements = document.elements();
            let mut found = context
                .layout
                .map_or_else(Vec::new, |layout| vec![false; layout.node_count()]);
            let mut invalid = false;
            let has_alpine = alpine.is_some();
            let has_layout = context.layout.is_some();
            let ir = if let Some(rewritten) = rewrite_elements_direct(
                elements,
                &allocator,
                has_alpine,
                has_layout,
                &mut |text, out| {
                    if let Some(alpine) = &alpine
                        && alpine.try_insert_text(text, &allocator, &options, out)
                    {
                        return true;
                    }
                    if let Some(layout) = context.layout
                        && layout.try_insert_text(
                            text,
                            &allocator,
                            options.indent_width,
                            &mut found,
                            &mut invalid,
                            out,
                        )
                    {
                        return true;
                    }
                    false
                },
            ) {
                rewritten
            } else {
                found.fill(false);
                invalid = false;
                let mut ir = ArenaVec::with_capacity_in(elements.len(), &&allocator);
                ir.extend(elements.iter().cloned());
                map_text_in_ir(ir, &allocator, &mut |text, out| {
                    if let Some(alpine) = &alpine
                        && alpine.try_insert_text(text, &allocator, &options, out)
                    {
                        return true;
                    }
                    if let Some(layout) = context.layout
                        && layout.try_insert_text(
                            text,
                            &allocator,
                            options.indent_width,
                            &mut found,
                            &mut invalid,
                            out,
                        )
                    {
                        return true;
                    }
                    false
                })
            };
            if has_layout && (invalid || found.into_iter().any(|seen| !seen)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "could not place Blade nodes in the HTML layout",
                ));
            }
            return Document::new(ir, document.sorted_tailwind_classes().to_vec())
                .print(source.len(), options.as_print_options())
                .map(|printed| printed.into_code())
                .map_err(io::Error::other);
        }
        Ok(formatted.print().map_err(io::Error::other)?.into_code())
    }

    fn dispatcher(&self) -> FormatDispatcher {
        let engine = self.clone();
        Arc::new(move |session, request| Ok(engine.dispatch(session, &request)))
    }

    pub fn format_interpolation(&self, source: &str, indent: &str) -> Option<String> {
        if !self.embedded {
            return None;
        }
        let allocator = Allocator::default();
        let session = FormatSession::with_services(
            &allocator,
            InputKind::Fragment,
            SessionServices {
                dispatcher: Some(self.dispatcher()),
                ..SessionServices::default()
            },
        );
        let request = DispatchRequest {
            language: "javascript",
            text: source,
            input_kind: InputKind::Fragment,
            parent_context: Some(&JsInVueTemplate::Interpolation),
        };
        let DispatchResponse::Formatted(formatted) = session.dispatch(request).ok()? else {
            return None;
        };
        let depth = self.php.depth(indent).try_into().ok()?;
        let output = Document::new(formatted.ir, Vec::new())
            .print_with_indent(source.len(), self.js.as_print_options(), depth)
            .ok()?
            .into_code();
        Some(output.trim_start_matches([' ', '\t']).to_owned())
    }

    fn dispatch<'a>(
        &self,
        session: &FormatSession<'a>,
        request: &DispatchRequest<'_>,
    ) -> DispatchResponse<'a> {
        let source = request.text;
        let language = request.language;
        let source_type = SourceType::from_extension(match language {
            "javascript" => "js",
            "typescript" | "angular-ts" => "ts",
            _ => language,
        });
        let formatted = if let Ok(source_type) = source_type
            && request.parent_context_as::<JsInVueTemplate>()
                == Some(&JsInVueTemplate::Interpolation)
        {
            oxc_formatter::format_to_ir(
                session,
                source,
                source_type,
                self.js.clone(),
                JsRoot::Expression(ExpressionRoot {
                    layout: ExpressionLayout::Bare,
                    tailwind_classes: false,
                    ends_at_double_brace: true,
                    reads_as_statements: false,
                    in_parens: false,
                }),
                JsEmbeddedIn {
                    in_html_attribute: false,
                    inlines_code: true,
                },
            )
        } else if let Ok(source_type) = source_type {
            let in_attribute = request
                .parent_context_as::<JsInHtmlEventHandler>()
                .is_some();
            let (layout, semicolons) = if in_attribute {
                (
                    ProgramLayout::Indented,
                    ProgramSemicolons::LoneExpressionOmitted,
                )
            } else {
                (ProgramLayout::Bare, ProgramSemicolons::AsOptions)
            };
            oxc_formatter::format_to_ir(
                session,
                source,
                source_type,
                self.js.clone(),
                JsRoot::Program { layout, semicolons },
                JsEmbeddedIn {
                    in_html_attribute: in_attribute,
                    inlines_code: false,
                },
            )
        } else {
            match language {
                "css" | "postcss" | "scss" | "less" => {
                    let (variant, context) = if request
                        .parent_context_as::<oxc_formatter::CssInJsTemplate>()
                        .is_some()
                    {
                        (CssVariant::Scss, Some(CssEmbeddedIn::CssInJsTemplate))
                    } else {
                        let variant = match language {
                            "scss" => CssVariant::Scss,
                            "less" => CssVariant::Less,
                            _ => CssVariant::Css,
                        };
                        let context = request
                            .parent_context_as::<CssInHtmlStyleAttribute>()
                            .map(|_| CssEmbeddedIn::HtmlStyleAttribute);
                        (variant, context)
                    };
                    oxc_formatter_css::format_to_ir(
                        session,
                        source,
                        CssFormatOptions {
                            variant,
                            ..self.css
                        },
                        context,
                    )
                }
                "json" | "jsonc" | "json5" => {
                    let variant = match language {
                        "jsonc" => JsonVariant::Jsonc,
                        "json5" => JsonVariant::Json5,
                        _ => JsonVariant::Json,
                    };
                    oxc_formatter_json::format_to_ir(
                        session,
                        source,
                        JsonFormatOptions {
                            variant,
                            ..self.json
                        },
                    )
                }
                "graphql" | "gql" => {
                    let mut options = oxc_formatter_graphql::GraphqlFormatOptions::default();
                    options.apply_core(self.core);
                    oxc_formatter_graphql::format_to_ir(session, source, options)
                }
                "html" | "xhtml" => {
                    let context = request.parent_context_as::<HtmlInJsTemplate>().map_or_else(
                        HtmlishEmbeddedIn::default,
                        |part| HtmlishEmbeddedIn {
                            indent_multiple_roots: part.indent_multiple_roots,
                            placeholder: Some(part.placeholder),
                        },
                    );
                    let variant = if language == "xhtml" {
                        HtmlishVariant::Xhtml
                    } else {
                        HtmlishVariant::Html
                    };
                    let options = HtmlishFormatOptions {
                        variant,
                        ..self.html.clone()
                    };
                    oxc_formatter_htmlish::format_to_ir(session, source, options, Some(context))
                }
                _ => return DispatchResponse::PreserveOriginal,
            }
        };
        formatted.map_or(
            DispatchResponse::PreserveOriginal,
            DispatchResponse::Formatted,
        )
    }
}

fn rewrite_elements_direct<'a, F>(
    elements: &[FormatElement<'a>],
    allocator: &'a Allocator,
    has_alpine: bool,
    has_layout: bool,
    map_text: &mut F,
) -> Option<ArenaVec<'a, FormatElement<'a>>>
where
    F: FnMut(&'a str, &mut ArenaVec<'a, FormatElement<'a>>) -> bool,
{
    let min_len = if has_layout {
        crate::format::layout::ANCHOR.len()
    } else {
        22
    };
    let mut out = ArenaVec::with_capacity_in(elements.len(), &allocator);
    for element in elements {
        match element {
            FormatElement::Text { text, .. } | FormatElement::Token { text } => {
                let s = text.as_str();
                if s.len() < min_len || !map_text(s, &mut out) {
                    out.push(element.clone());
                }
            }
            FormatElement::Interned(interned) => {
                if subtree_has_marker(interned, has_alpine, has_layout, min_len) {
                    return None;
                }
                out.push(element.clone());
            }
            FormatElement::BestFitting(best_fitting) => {
                if best_fitting
                    .variants()
                    .iter()
                    .any(|variant| subtree_has_marker(variant, has_alpine, has_layout, min_len))
                {
                    return None;
                }
                out.push(element.clone());
            }
            _ => out.push(element.clone()),
        }
    }
    Some(out)
}

fn subtree_has_marker(
    elements: &[FormatElement<'_>],
    has_alpine: bool,
    has_layout: bool,
    min_len: usize,
) -> bool {
    for element in elements {
        match element {
            FormatElement::Text { text, .. } | FormatElement::Token { text } => {
                let s = text.as_str();
                if s.len() >= min_len
                    && ((has_alpine && crate::alpine::contains_marker(s))
                        || (has_layout && crate::format::layout::contains_anchor(s)))
                {
                    return true;
                }
            }
            FormatElement::Interned(interned) => {
                if subtree_has_marker(interned, has_alpine, has_layout, min_len) {
                    return true;
                }
            }
            FormatElement::BestFitting(best_fitting) => {
                if best_fitting
                    .variants()
                    .iter()
                    .any(|variant| subtree_has_marker(variant, has_alpine, has_layout, min_len))
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub(crate) struct MagoConfig {
    php_version: Option<PHPVersion>,
    formatter: MagoFormatterConfig,
}

#[derive(Default, Deserialize)]
struct MagoFormatterConfig {
    preset: Option<FormatterPreset>,
    #[serde(flatten)]
    settings: RawFormatSettings,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfigOverride {
    files: GlobSet,
    #[serde(default)]
    exclude_files: GlobSet,
    #[serde(default)]
    options: serde_json::Map<String, serde_json::Value>,
}

pub(crate) struct ParsedOxfmtConfig {
    base: OxfmtConfig,
    base_options: serde_json::Map<String, serde_json::Value>,
    overrides: Vec<ConfigOverride>,
}

impl ParsedOxfmtConfig {
    fn from_json(source: &str) -> io::Result<Self> {
        let mut source = source.to_owned();
        json_strip_comments::strip(&mut source)?;
        let mut options: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&source)?;
        let overrides = match options.remove("overrides") {
            Some(overrides) => {
                serde_json::from_value::<Option<Vec<ConfigOverride>>>(overrides)?
                    .unwrap_or_default()
            }
            None => Vec::new(),
        };
        let base = serde_json::from_value(serde_json::Value::Object(options.clone()))?;
        Ok(Self {
            base,
            base_options: options,
            overrides,
        })
    }

    fn resolve(&self, path: &Path, config_path: &Path) -> io::Result<OxfmtConfig> {
        if self.overrides.is_empty() {
            return Ok(self.base.clone());
        }
        let relative = path
            .strip_prefix(config_path.parent().unwrap_or(Path::new("")))
            .unwrap_or(path)
            .to_string_lossy();
        let mut matched = false;
        let mut options = None;
        for entry in &self.overrides {
            if entry.files.is_match(&relative) && !entry.exclude_files.is_match(&relative) {
                matched = true;
                options
                    .get_or_insert_with(|| self.base_options.clone())
                    .extend(entry.options.clone());
            }
        }
        if !matched {
            return Ok(self.base.clone());
        }
        Ok(serde_json::from_value(serde_json::Value::Object(
            options.unwrap(),
        ))?)
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OxfmtConfig {
    single_attribute_per_line: bool,
    bracket_same_line: bool,
    bracket_spacing: Option<bool>,
    embedded_language_formatting: Option<EmbeddedFormatting>,
    single_quote: bool,
    jsx_single_quote: bool,
    semi: Option<bool>,
    trailing_comma: Option<TrailingComma>,
    arrow_parens: Option<ArrowParens>,
    quote_props: Option<QuoteProps>,
    object_wrap: Option<ObjectWrap>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum EmbeddedFormatting {
    Auto,
    Off,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum TrailingComma {
    All,
    Es5,
    None,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ArrowParens {
    Always,
    Avoid,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum QuoteProps {
    AsNeeded,
    Consistent,
    Preserve,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ObjectWrap {
    Preserve,
    Collapse,
}

impl OxfmtConfig {
    fn into_engine(
        self,
        layout: LayoutSettings,
        mago: &MagoConfig,
        tailwind: Arc<tailwind::Sorter>,
    ) -> Engine {
        let core = layout.core;
        let mut html = HtmlishFormatOptions {
            sort_tailwindcss: Some(Vec::new()),
            ..HtmlishFormatOptions::default()
        };
        html.apply_core(core);

        let quote = |single| {
            if single {
                QuoteStyle::Single
            } else {
                QuoteStyle::Double
            }
        };
        let mut js = JsFormatOptions {
            quote_style: quote(self.single_quote),
            jsx_quote_style: quote(self.jsx_single_quote),
            semicolons: if self.semi == Some(false) {
                Semicolons::AsNeeded
            } else {
                Semicolons::Always
            },
            bracket_spacing: self.bracket_spacing.unwrap_or(true).into(),
            bracket_same_line: self.bracket_same_line.into(),
            attribute_position: if self.single_attribute_per_line {
                AttributePosition::Multiline
            } else {
                AttributePosition::Auto
            },
            arrow_parentheses: match self.arrow_parens {
                Some(ArrowParens::Avoid) => ArrowParentheses::AsNeeded,
                _ => ArrowParentheses::Always,
            },
            trailing_commas: match self.trailing_comma {
                Some(TrailingComma::Es5) => TrailingCommas::Es5,
                Some(TrailingComma::None) => TrailingCommas::None,
                _ => TrailingCommas::All,
            },
            quote_properties: match self.quote_props {
                Some(QuoteProps::Consistent) => QuoteProperties::Consistent,
                Some(QuoteProps::Preserve) => QuoteProperties::Preserve,
                _ => QuoteProperties::AsNeeded,
            },
            expand: match self.object_wrap {
                Some(ObjectWrap::Collapse) => Expand::Never,
                _ => Expand::Auto,
            },
            ..JsFormatOptions::default()
        };
        js.apply_core(core);

        let mut css = CssFormatOptions {
            single_quote: self.single_quote.into(),
            ..CssFormatOptions::default()
        };
        let mut json = JsonFormatOptions {
            single_quote: self.single_quote.into(),
            bracket_spacing: self.bracket_spacing.unwrap_or(true).into(),
            quote_props: match self.quote_props {
                Some(QuoteProps::Consistent) => oxc_formatter_json::QuoteProps::Consistent,
                Some(QuoteProps::Preserve) => oxc_formatter_json::QuoteProps::Preserve,
                _ => oxc_formatter_json::QuoteProps::AsNeeded,
            },
            expand: match self.object_wrap {
                Some(ObjectWrap::Collapse) => oxc_formatter_json::Expand::Never,
                _ => oxc_formatter_json::Expand::Auto,
            },
            ..JsonFormatOptions::default()
        };
        if let Some(commas) = self.trailing_comma {
            use oxc_formatter_css::TrailingCommas as CssCommas;
            use oxc_formatter_json::TrailingCommas as JsonCommas;
            (css.trailing_commas, json.trailing_commas) = match commas {
                TrailingComma::None => (CssCommas::Never, JsonCommas::Never),
                _ => (CssCommas::Always, JsonCommas::Always),
            };
        }
        css.apply_core(core);
        json.apply_core(core);

        let php_version = mago.php_version.unwrap_or(PHPVersion::PHP84);
        let php_defaults = FormatSettings {
            parentheses_in_new_expression: php_version < PHPVersion::PHP84,
            inline_empty_control_braces: true,
            inline_single_breaking_value_argument: true,
            array_table_style_alignment: false,
            ..Default::default()
        };
        let mut php_settings = mago.formatter.settings.clone().merge_with(
            mago.formatter
                .preset
                .map_or(php_defaults, FormatterPreset::settings),
        );
        php_settings.print_width = core.line_width.value().into();
        php_settings.tab_width = core.indent_width.value().into();
        php_settings.use_tabs = core.indent_style.is_tab();
        let php = PhpFormatter {
            version: php_version,
            settings: php_settings,
        };

        Engine {
            core,
            html,
            js,
            css,
            json,
            embedded: !matches!(
                self.embedded_language_formatting,
                Some(EmbeddedFormatting::Off)
            ),
            final_newline: layout.final_newline,
            tailwind,
            php,
            text_template: None,
        }
    }
}
