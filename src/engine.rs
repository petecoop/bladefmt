use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use oxc_allocator::Allocator;
use oxc_formatter::{
    ArrowParentheses, AttributePosition, Expand, HtmlInJsTemplate, JsEmbeddedIn, JsFormatOptions,
    JsRoot, ProgramLayout, ProgramSemicolons, QuoteProperties, QuoteStyle, Semicolons,
    TrailingCommas,
};
use oxc_formatter_core::{
    CoreFormatOptions, DispatchRequest, DispatchResponse, FormatDispatcher, FormatOptions,
    FormatSession, IndentStyle, InputKind, LineEnding, SessionServices,
};
use oxc_formatter_css::{CssEmbeddedIn, CssFormatOptions, CssVariant};
use oxc_formatter_htmlish::{
    CssInHtmlStyleAttribute, HtmlishEmbeddedIn, HtmlishFormatOptions, HtmlishVariant,
    JsInHtmlEventHandler, WhitespaceSensitivity,
};
use oxc_formatter_json::{JsonFormatOptions, JsonVariant};
use oxc_span::SourceType;
use serde::Deserialize;

#[derive(Clone)]
pub struct Engine {
    html: HtmlishFormatOptions,
    js: JsFormatOptions,
    css: CssFormatOptions,
    json: JsonFormatOptions,
    core: CoreFormatOptions,
    embedded: bool,
    final_newline: bool,
}

impl Engine {
    pub fn load(path: &Path, explicit: Option<&Path>) -> io::Result<Self> {
        let config_path = match explicit {
            Some(path) => Some(path.to_owned()),
            None => find_config(path)?,
        };
        let Some(config_path) = config_path else {
            return Config::default().into_engine();
        };

        let load = || {
            let source = fs::read(&config_path)?;
            let reader = json_strip_comments::StripComments::new(source.as_slice());
            let config: Config = serde_json::from_reader(reader)?;
            config.into_engine()
        };
        load().map_err(|error: io::Error| {
            io::Error::new(error.kind(), format!("{}: {error}", config_path.display()))
        })
    }

    pub fn format_html(&self, source: &str) -> io::Result<String> {
        if source.trim().is_empty() {
            return Ok(String::new());
        }

        let allocator = Allocator::default();
        let dispatcher = self.embedded.then(|| self.dispatcher());
        let session = FormatSession::with_services(
            &allocator,
            InputKind::PhysicalFile,
            SessionServices {
                dispatcher,
                ..SessionServices::default()
            },
        );
        let formatted =
            oxc_formatter_htmlish::format_with_session(&session, source, self.html.clone())
                .map_err(|diagnostic| {
                    io::Error::new(io::ErrorKind::InvalidData, diagnostic.to_string())
                })?;
        let mut code = formatted.print().map_err(io::Error::other)?.into_code();
        if !self.final_newline {
            code.truncate(code.trim_end().len());
        }
        Ok(code)
    }

    fn dispatcher(&self) -> FormatDispatcher {
        let engine = self.clone();
        Arc::new(move |session, request| Ok(engine.dispatch(session, &request)))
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
        let formatted = if let Ok(source_type) = source_type {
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

fn find_config(path: &Path) -> io::Result<Option<PathBuf>> {
    let path = std::path::absolute(path)?;
    let Some(directory) = path.parent() else {
        return Ok(None);
    };
    for directory in directory.ancestors() {
        for filename in [".oxfmtrc.json", ".oxfmtrc.jsonc"] {
            let config = directory.join(filename);
            if config.try_exists()? {
                return Ok(Some(config));
            }
        }
    }
    Ok(None)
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
    fn into_engine(self) -> io::Result<Engine> {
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
        let mut html = HtmlishFormatOptions {
            whitespace_sensitivity,
            single_attribute_per_line: self.single_attribute_per_line,
            bracket_same_line: self.bracket_same_line,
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
        })
    }
}
