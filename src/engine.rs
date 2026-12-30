use std::borrow::Cow;
use std::cell::RefCell;
use std::io;
use std::path::{Component, Path};
use std::sync::{Arc, LazyLock};

use mago_formatter::{
    presets::FormatterPreset,
    settings::{FormatSettings, RawFormatSettings},
};
use mago_php_version::PHPVersion;
use oxc_allocator::{Allocator, ArenaVec};
use oxc_config::GlobSet;
use oxc_formatter::{
    ArrowParentheses, ExpressionLayout, ExpressionRoot, HostSequence, HtmlInJsTemplate,
    JsEmbeddedIn, JsFormatOptions, JsRoot, ProgramLayout, ProgramSemicolons, QuoteProperties,
    QuoteStyle, Semicolons, TrailingCommas,
};
use oxc_formatter_core::{
    CoreFormatOptions, DispatchRequest, DispatchResponse, Document, FormatDispatcher,
    FormatElement, FormatOptions, FormatSession, InputKind, LineMode, SessionServices, Tag,
    map_text_in_ir,
};
use oxc_formatter_css::{CssEmbeddedIn, CssFormatOptions, CssVariant};
use oxc_formatter_htmlish::{
    CssInHtmlStyleAttribute, HtmlishEmbeddedIn, HtmlishFormatOptions, HtmlishVariant, JsAsModule,
    JsInHtmlEventHandler, JsInVueTemplate, SortTailwindcss,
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

const ALLOCATOR_POOL_CAPACITY: usize = 1;

thread_local! {
    static ALLOCATOR_POOL: RefCell<Vec<Allocator>> = const { RefCell::new(Vec::new()) };
}

fn clean_absolute_path(path: &Path) -> io::Result<Cow<'_, Path>> {
    if path.is_absolute()
        && !path
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        Ok(Cow::Borrowed(path))
    } else {
        Ok(Cow::Owned(std::path::absolute(path)?))
    }
}

pub(crate) fn with_allocator<T>(run: impl FnOnce(&Allocator) -> T) -> T {
    struct PooledAllocator(Option<Allocator>);

    impl Drop for PooledAllocator {
        fn drop(&mut self) {
            if let Some(mut allocator) = self.0.take() {
                allocator.reset();
                let _ = ALLOCATOR_POOL.try_with(|pool| {
                    let mut pool = pool.borrow_mut();
                    if pool.len() < ALLOCATOR_POOL_CAPACITY {
                        pool.push(allocator);
                    }
                });
            }
        }
    }

    let allocator = ALLOCATOR_POOL
        .try_with(|pool| pool.borrow_mut().pop())
        .ok()
        .flatten()
        .unwrap_or_default();
    let guard = PooledAllocator(Some(allocator));
    run(guard.0.as_ref().unwrap())
}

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
        let path = clean_absolute_path(path)?;
        let path = path.as_ref();
        let dir_configs = cache.directory_configs(path)?;
        let explicit = explicit.map(clean_absolute_path).transpose()?;
        let config_path = explicit.as_deref().or(dir_configs.oxfmt.as_deref());
        let text_template = crate::format::text_template_for_path(path);
        if config_path.is_none()
            && dir_configs.mago.is_none()
            && dir_configs.editorconfig.is_none()
            && Arc::ptr_eq(&dir_configs.tailwind, &DEFAULT_TAILWIND_SORTER)
        {
            let mut engine = DEFAULT_ENGINE.clone();
            engine.text_template = text_template;
            return Ok(engine);
        }
        let layout = LayoutSettings::for_path_with_first(
            path,
            dir_configs.editorconfig.as_deref(),
            cache,
        )?
        .unwrap_or_default();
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
        let mut engine = oxfmt.into_engine(
            layout,
            mago.as_deref().unwrap_or(&default_mago),
            Arc::clone(&dir_configs.tailwind),
        );
        engine.text_template = text_template;
        Ok(engine)
    }

    pub(crate) fn sort_classes(&self, classes: &str) -> String {
        self.tailwind.sort_class_list(classes)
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
        with_allocator(|allocator| {
            let dispatcher = self.embedded.then(|| self.dispatcher());
            let sorter = Arc::clone(&self.tailwind);
            let session = FormatSession::with_services(
                allocator,
                InputKind::PhysicalFile,
                SessionServices {
                    dispatcher,
                    tailwind_sorter: Some(Arc::new(move |classes| {
                        Ok(classes
                            .into_iter()
                            .map(|classes| sorter.sort_class_list(&classes))
                            .collect())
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
                oxc_formatter_htmlish::format_with_session(&session, input, options.clone())
                    .map_err(|diagnostic| {
                        io::Error::new(io::ErrorKind::InvalidData, diagnostic.to_string())
                    })?;
            if alpine.is_some() || context.layout.is_some() {
                let document = formatted.document();
                let elements = document.elements();
                let mut found = context
                    .layout
                    .map_or_else(Vec::new, |layout| vec![false; layout.node_count()]);
                let mut invalid = false;
                let mut ir = ArenaVec::with_capacity_in(elements.len(), &allocator);
                ir.extend(elements.iter().cloned());
                let ir = map_text_in_ir(ir, allocator, &mut |text, _, out| {
                    if let Some(alpine) = &alpine
                        && alpine.try_insert_text(text, allocator, &options, out)
                    {
                        return true;
                    }
                    if let Some(layout) = context.layout
                        && layout.try_insert_text(
                            text,
                            allocator,
                            options.indent_width,
                            &mut found,
                            &mut invalid,
                            out,
                        )
                    {
                        return true;
                    }
                    false
                });
                if invalid || found.into_iter().any(|seen| !seen) {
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
        })
    }

    fn dispatcher(&self) -> FormatDispatcher {
        let engine = self.clone();
        Arc::new(move |session, request| Ok(engine.dispatch(session, &request)))
    }

    pub fn format_interpolation(&self, source: &str, indent: &str) -> Option<String> {
        if !self.embedded {
            return None;
        }
        with_allocator(|allocator| {
            let session = FormatSession::with_services(
                allocator,
                InputKind::Fragment,
                SessionServices {
                    dispatcher: Some(self.dispatcher()),
                    ..SessionServices::default()
                },
            );
            let request = DispatchRequest {
                host_language: false,
                language: "javascript",
                text: source,
                input_kind: InputKind::Fragment,
                parent_context: Some(&JsInVueTemplate::Interpolation),
                preformatted: None,
            };
            let DispatchResponse::Formatted(formatted) = session.dispatch(request).ok()? else {
                return None;
            };
            print_nested_js(
                &session,
                &formatted.ir,
                source.len(),
                &self.js,
                self.php.depth(indent),
            )
        })
    }

    fn dispatch<'a>(
        &self,
        session: &FormatSession<'a>,
        request: &DispatchRequest<'a, '_>,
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
                    host_suffix: 0,
                    layout: ExpressionLayout::Bare,
                    tailwind_classes: false,
                    ends_at_double_brace: true,
                    reads_as_statements: false,
                    sequence: HostSequence::Code,
                    in_jsx_braces: false,
                    regex_start_in_parens: false,
                }),
                JsEmbeddedIn {
                    inlines_code: true,
                    ..JsEmbeddedIn::default()
                },
                request.preformatted,
            )
        } else if let Ok(source_type) = source_type {
            let source_type = source_type.with_module(
                source_type.is_unambiguous() && request.parent_context_as::<JsAsModule>().is_some(),
            );
            let html_attribute_quote = request
                .parent_context_as::<JsInHtmlEventHandler>()
                .map(|handler| js_quote_style(handler.single_quoted));
            let (layout, semicolons) = if html_attribute_quote.is_some() {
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
                    html_attribute_quote,
                    inlines_code: false,
                    ..JsEmbeddedIn::default()
                },
                request.preformatted,
            )
        } else {
            match language {
                "css" | "postcss" | "scss" | "less" => {
                    let (variant, context) = if request
                        .parent_context_as::<oxc_formatter::CssInJsTemplate>()
                        .is_some()
                    {
                        (
                            CssVariant::Scss,
                            Some(CssEmbeddedIn::CssInJsTemplate(
                                oxc_formatter::CssInJsTemplate::PLACEHOLDER,
                            )),
                        )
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
                            placeholder: Some(HtmlInJsTemplate::PLACEHOLDER),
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
            .map_err(Into::into)
        };
        formatted.map_or(
            DispatchResponse::PreserveOriginal,
            DispatchResponse::Formatted,
        )
    }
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
            Some(overrides) => serde_json::from_value::<Option<Vec<ConfigOverride>>>(overrides)?
                .unwrap_or_default(),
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
            sort_tailwindcss: Some(SortTailwindcss::default()),
            ..HtmlishFormatOptions::default()
        };
        html.apply_core(core);

        let mut js = JsFormatOptions {
            quote_style: js_quote_style(self.single_quote),
            jsx_quote_style: js_quote_style(self.jsx_single_quote),
            semicolons: if self.semi == Some(false) {
                Semicolons::AsNeeded
            } else {
                Semicolons::Always
            },
            bracket_spacing: self.bracket_spacing.unwrap_or(true).into(),
            bracket_same_line: self.bracket_same_line,
            single_attribute_per_line: self.single_attribute_per_line,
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
            object_wrap: match self.object_wrap {
                Some(ObjectWrap::Collapse) => oxc_formatter::ObjectWrap::Collapse,
                _ => oxc_formatter::ObjectWrap::Preserve,
            },
            ..JsFormatOptions::default()
        };
        js.apply_core(core);

        let mut css = CssFormatOptions {
            quote_style: if self.single_quote {
                oxc_formatter_css::QuoteStyle::Single
            } else {
                oxc_formatter_css::QuoteStyle::Double
            },
            ..CssFormatOptions::default()
        };
        let mut json = JsonFormatOptions {
            quote_style: if self.single_quote {
                oxc_formatter_json::QuoteStyle::Single
            } else {
                oxc_formatter_json::QuoteStyle::Double
            },
            bracket_spacing: self.bracket_spacing.unwrap_or(true).into(),
            quote_properties: match self.quote_props {
                Some(QuoteProps::Consistent) => oxc_formatter_json::QuoteProperties::Consistent,
                Some(QuoteProps::Preserve) => oxc_formatter_json::QuoteProperties::Preserve,
                _ => oxc_formatter_json::QuoteProperties::AsNeeded,
            },
            object_wrap: match self.object_wrap {
                Some(ObjectWrap::Collapse) => oxc_formatter_json::ObjectWrap::Collapse,
                _ => oxc_formatter_json::ObjectWrap::Preserve,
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

fn js_quote_style(single: bool) -> QuoteStyle {
    if single {
        QuoteStyle::Single
    } else {
        QuoteStyle::Double
    }
}

pub(crate) fn print_nested_js<'a>(
    session: &FormatSession<'a>,
    ir: &[FormatElement<'a>],
    source_len: usize,
    options: &JsFormatOptions,
    depth: usize,
) -> Option<String> {
    // A hard line applies the enclosing HTML indentation before measuring the JS.
    let mut elements = ArenaVec::with_capacity_in(ir.len() + depth * 2 + 1, &session.allocator());
    for _ in 0..depth {
        elements.push(FormatElement::Tag(Tag::StartIndent));
    }
    if depth > 0 {
        elements.push(FormatElement::Line(LineMode::Hard));
    }
    elements.extend(ir.iter().cloned());
    for _ in 0..depth {
        elements.push(FormatElement::Tag(Tag::EndIndent));
    }
    let printed = Document::new(elements, Vec::new())
        .print(source_len, options.as_print_options())
        .ok()?
        .into_code();
    Some(
        printed
            .trim_start_matches([' ', '\t', '\r', '\n'])
            .to_owned(),
    )
}
