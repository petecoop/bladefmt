use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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
    FormatOptions, FormatSession, IndentStyle, InputKind, LineEnding, SessionServices,
};
use oxc_formatter_css::{CssEmbeddedIn, CssFormatOptions, CssVariant};
use oxc_formatter_htmlish::{
    CssInHtmlStyleAttribute, HtmlishEmbeddedIn, HtmlishFormatOptions, HtmlishVariant,
    JsInHtmlEventHandler, JsInVueTemplate, WhitespaceSensitivity,
};
use oxc_formatter_json::{JsonFormatOptions, JsonVariant};
use oxc_span::SourceType;
use serde::Deserialize;

use crate::html_attributes::{
    AttributeOrder, SortHtmlAttributes, align_attributes, expand_attributes,
};
use crate::html_spacing::BlankLines;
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
    attribute_order: AttributeOrder,
    expand_attributes_at: Option<usize>,
    aligned_attributes: Option<(usize, bool)>,
    no_multiple_empty_lines: Option<bool>,
    tailwind: Option<Arc<tailwind::Sorter>>,
    pub php: PhpFormatter,
    pub component_prefixes: Vec<String>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct MarkupContext<'a> {
    pub(crate) layout: Option<&'a crate::format::layout::Layout>,
    pub(crate) alpine_values: &'a [(usize, crate::ast::AlpineBladeValue)],
}

impl Engine {
    pub(super) fn with_defaults() -> Self {
        Config::default()
            .into_engine(
                MagoConfig::default(),
                Some(Arc::new(tailwind::Sorter::new(None))),
            )
            .expect("built-in formatting settings are valid")
    }

    pub fn load(path: &Path, explicit: Option<&Path>) -> io::Result<Self> {
        let path = std::path::absolute(path)?;
        let config_path = match explicit {
            Some(path) => Some(std::path::absolute(path)?),
            None => find_config(&path, &[".oxfmtrc.json", ".oxfmtrc.jsonc"])?,
        };
        let mago = match find_config(&path, &["mago.toml"])? {
            Some(path) => read_config(&path, |source| {
                toml::from_str(source)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
            })?,
            None => MagoConfig::default(),
        };

        let Some(config_path) = config_path else {
            let mut config = Config::default();
            let tailwind = config.tailwind_sorter(&path, None)?;
            return config.into_engine(mago, tailwind);
        };
        read_config(&config_path, |source| {
            let mut config = Config::from_json(source, &path, &config_path)?;
            let tailwind = config.tailwind_sorter(&path, config_path.parent())?;
            config.into_engine(mago, tailwind)
        })
    }

    pub fn format_html(&self, source: &str) -> io::Result<String> {
        self.format_markup(source, HtmlishVariant::Html, MarkupContext::default())
    }

    pub(crate) fn supports_ast_layout(&self) -> bool {
        matches!(self.attribute_order, AttributeOrder::AsWritten)
            && self.expand_attributes_at.is_none()
            && self.aligned_attributes.is_none()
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

        let source = self.attribute_order.apply(source);
        let mut code = if let Some(part) = self
            .no_multiple_empty_lines
            .and_then(|collapse| BlankLines::project(&source, collapse))
            && let Ok(projected) = self.print_html(&part.html, variant, context)
            && let Some(restored) = part.restore(&projected)
        {
            restored
        } else {
            self.print_html(&source, variant, context)?
        };
        if let Some(minimum) = self.expand_attributes_at {
            let indent = match self.core.indent_style {
                IndentStyle::Tab => "\t".to_owned(),
                IndentStyle::Space => " ".repeat(self.core.indent_width.value().into()),
            };
            if let Some(expanded) =
                expand_attributes(&code, minimum, &indent, self.html.bracket_same_line)
            {
                code = expanded;
            }
        }
        if let Some((minimum, force)) = self.aligned_attributes
            && let Some(aligned) = align_attributes(
                &code,
                minimum,
                force,
                self.core.line_width.value().into(),
                self.core.indent_width.value().into(),
            )
        {
            code = aligned;
        }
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
        let session = FormatSession::with_services(
            &allocator,
            InputKind::PhysicalFile,
            SessionServices {
                dispatcher,
                tailwind_sorter: self.tailwind.clone().map(|sorter| {
                    Arc::new(move |classes: Vec<String>| {
                        classes
                            .into_iter()
                            .map(|classes| sorter.sort_class_list(classes))
                            .collect()
                    }) as oxc_formatter_core::TailwindSorter
                }),
                ..SessionServices::default()
            },
        );
        let options = HtmlishFormatOptions {
            variant,
            ..self.html.clone()
        };
        let alpine = self
            .embedded
            .then(|| {
                crate::alpine::Projection::new(
                    &session,
                    source,
                    &options,
                    &self.js,
                    &self.component_prefixes,
                    context.alpine_values,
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
            let mut ir = ArenaVec::new_in(&&allocator);
            ir.extend(document.elements().iter().cloned());
            if let Some(alpine) = alpine {
                ir = alpine.insert(ir, &allocator, &options);
            }
            if let Some(layout) = context.layout {
                ir = layout
                    .insert(ir, &allocator, options.indent_width)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "could not place Blade nodes in the HTML layout",
                        )
                    })?;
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

fn find_config(path: &Path, filenames: &[&str]) -> io::Result<Option<PathBuf>> {
    for directory in path.ancestors().skip(1) {
        for filename in filenames {
            let config = directory.join(filename);
            if config.try_exists()? {
                return Ok(Some(config));
            }
        }
    }
    Ok(None)
}

fn read_config<T>(path: &Path, parse: impl FnOnce(&str) -> io::Result<T>) -> io::Result<T> {
    fs::read_to_string(path)
        .and_then(|source| parse(source.trim_start_matches('\u{feff}')))
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct MagoConfig {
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

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Config {
    print_width: Option<u16>,
    tab_width: Option<u8>,
    use_tabs: bool,
    end_of_line: Option<String>,
    insert_final_newline: Option<bool>,
    single_attribute_per_line: bool,
    wrap_attributes: Option<WrapAttributes>,
    wrap_attributes_min_attrs: Option<usize>,
    bracket_same_line: bool,
    bracket_spacing: Option<bool>,
    html_whitespace_sensitivity: Option<HtmlWhitespace>,
    embedded_language_formatting: Option<EmbeddedFormatting>,
    single_quote: bool,
    jsx_single_quote: bool,
    semi: Option<bool>,
    trailing_comma: Option<TrailingComma>,
    arrow_parens: Option<ArrowParens>,
    quote_props: Option<QuoteProps>,
    object_wrap: Option<ObjectWrap>,
    component_prefix: Option<Vec<String>>,
    php_version: Option<String>,
    no_single_quote: Option<bool>,
    no_trailing_comma_php: Option<bool>,
    no_php_syntax_check: bool,
    no_multiple_empty_lines: Option<bool>,
    sort_tailwindcss_classes: Option<bool>,
    tailwindcss_config_path: Option<PathBuf>,
    tailwindcss_config: Option<tailwind::Config>,
    sort_html_attributes: SortHtmlAttributes,
    custom_html_attributes_order: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum WrapAttributes {
    ForceExpandMultiline,
    AlignedMultiple,
    ForceAligned,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum HtmlWhitespace {
    Css,
    Strict,
    Ignore,
}

#[derive(Deserialize)]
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

#[derive(Deserialize)]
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

impl Config {
    fn from_json(source: &str, path: &Path, config_path: &Path) -> io::Result<Self> {
        let mut source = source.to_owned();
        json_strip_comments::strip(&mut source)?;
        let mut options: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&source)?;
        if let Some(overrides) = options.remove("overrides") {
            let relative = path
                .strip_prefix(config_path.parent().unwrap_or(Path::new("")))
                .unwrap_or(path)
                .to_string_lossy();
            for entry in serde_json::from_value::<Option<Vec<ConfigOverride>>>(overrides)?
                .unwrap_or_default()
            {
                if entry.files.is_match(&relative) && !entry.exclude_files.is_match(&relative) {
                    options.extend(entry.options);
                }
            }
        }
        Ok(serde_json::from_value(serde_json::Value::Object(options))?)
    }

    fn tailwind_sorter(
        &mut self,
        source: &Path,
        config_dir: Option<&Path>,
    ) -> io::Result<Option<Arc<tailwind::Sorter>>> {
        if self.sort_tailwindcss_classes == Some(false) {
            return Ok(None);
        }
        let options = if let Some(options) = self.tailwindcss_config.take() {
            Some(options)
        } else if let Some(path) = &self.tailwindcss_config_path {
            let path = config_dir.unwrap_or(Path::new("")).join(path);
            Some(tailwind::Config::from_path(&path)?)
        } else {
            tailwind::Config::find(source)?
        };
        Ok(Some(Arc::new(tailwind::Sorter::new(options))))
    }

    fn into_engine(
        self,
        mago: MagoConfig,
        tailwind: Option<Arc<tailwind::Sorter>>,
    ) -> io::Result<Engine> {
        let invalid = |message| io::Error::new(io::ErrorKind::InvalidInput, message);
        let mut core = CoreFormatOptions::default();
        if self.use_tabs {
            core.indent_style = IndentStyle::Tab;
        }
        if let Some(width) = self.print_width {
            core.line_width = width
                .try_into()
                .map_err(|error| invalid(format!("printWidth: {error}")))?;
        }
        if let Some(width) = self.tab_width {
            core.indent_width = width
                .try_into()
                .map_err(|error| invalid(format!("tabWidth: {error}")))?;
        }
        if let Some(ending) = self.end_of_line {
            core.line_ending = ending
                .parse::<LineEnding>()
                .map_err(|error| invalid(format!("endOfLine: {error}")))?;
        }

        let whitespace_sensitivity = match self.html_whitespace_sensitivity {
            None | Some(HtmlWhitespace::Css) => WhitespaceSensitivity::Css,
            Some(HtmlWhitespace::Strict) => WhitespaceSensitivity::Strict,
            Some(HtmlWhitespace::Ignore) => WhitespaceSensitivity::Ignore,
        };
        let wrap_minimum = matches!(
            self.wrap_attributes,
            Some(WrapAttributes::ForceExpandMultiline)
        )
        .then(|| self.wrap_attributes_min_attrs.unwrap_or(2).max(1));
        let mut html = HtmlishFormatOptions {
            whitespace_sensitivity,
            single_attribute_per_line: self.single_attribute_per_line
                || wrap_minimum.is_some_and(|minimum| minimum <= 2),
            bracket_same_line: self.bracket_same_line,
            sort_tailwindcss: tailwind.is_some().then(Vec::new),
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
            html_whitespace_sensitivity_ignore: whitespace_sensitivity
                == WhitespaceSensitivity::Ignore,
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

        let php_version = self
            .php_version
            .as_deref()
            .map_or(
                Ok(mago.php_version.unwrap_or(PHPVersion::PHP84)),
                str::parse,
            )
            .map_err(|error| invalid(format!("phpVersion: {error}")))?;
        let php_defaults = FormatSettings {
            print_width: core.line_width.value().into(),
            tab_width: core.indent_width.value().into(),
            use_tabs: self.use_tabs,
            parentheses_in_new_expression: php_version < PHPVersion::PHP84,
            inline_empty_control_braces: true,
            inline_single_breaking_value_argument: true,
            array_table_style_alignment: false,
            ..Default::default()
        };
        let mut php_settings = mago.formatter.settings.merge_with(
            mago.formatter
                .preset
                .map_or(php_defaults, FormatterPreset::settings),
        );
        if let Some(no_single_quote) = self.no_single_quote {
            php_settings.single_quote = !no_single_quote;
        }
        if let Some(no_trailing_comma) = self.no_trailing_comma_php {
            php_settings.trailing_comma = !no_trailing_comma;
        }
        let php = PhpFormatter {
            version: php_version,
            settings: php_settings,
            template_layout: core,
            no_syntax_check: self.no_php_syntax_check,
        };

        Ok(Engine {
            core,
            html,
            js,
            css,
            json,
            embedded: !matches!(
                self.embedded_language_formatting,
                Some(EmbeddedFormatting::Off)
            ),
            final_newline: self.insert_final_newline.unwrap_or(true),
            no_multiple_empty_lines: self.no_multiple_empty_lines,
            tailwind,
            attribute_order: self
                .sort_html_attributes
                .compile(self.custom_html_attributes_order)
                .map_err(|error| invalid(format!("sortHtmlAttributes: {error}")))?,
            expand_attributes_at: wrap_minimum.filter(|minimum| *minimum != 2),
            aligned_attributes: match self.wrap_attributes {
                Some(WrapAttributes::AlignedMultiple | WrapAttributes::ForceAligned) => Some((
                    self.wrap_attributes_min_attrs.unwrap_or(2).max(1),
                    matches!(self.wrap_attributes, Some(WrapAttributes::ForceAligned)),
                )),
                _ => None,
            },
            component_prefixes: self
                .component_prefix
                .unwrap_or_else(|| vec!["x-".into(), "livewire:".into()]),
            php,
        })
    }
}
