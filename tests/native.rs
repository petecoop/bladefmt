use std::env;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const CONFIG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/oxfmt.json");

fn stdin_output(command: &mut Command, source: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run formatter");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(source.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn successfully_formatted(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn blade() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bladefmt"));
    command.env_remove("PATH").arg("--config").arg(CONFIG);
    command
}

fn blade_output(source: &str) -> Output {
    stdin_output(blade().args(["--stdin-filepath", "view.blade.php"]), source)
}

#[test]
fn html_javascript_and_css_use_oxc_with_shared_options() {
    let source = r#"<article id='demo' data-mode='light'><p>Before</p><script>const settings={mode:"dark",options:[1,2]};</script><style>.tile{color:red;padding:2px 4px}</style><p>After</p></article>"#;
    let formatted = successfully_formatted(blade_output(source));

    assert_eq!(
        formatted,
        concat!(
            "<article\n    id=\"demo\"\n    data-mode=\"light\"\n>\n",
            "    <p>Before</p>\n",
            "    <script>\n        const settings = { mode: 'dark', options: [1, 2] }\n    </script>\n",
            "    <style>\n        .tile {\n            color: red;\n            padding: 2px 4px;\n        }\n    </style>\n",
            "    <p>After</p>\n</article>\n",
        ),
    );
    assert!(formatted.contains("\n    data-mode=\"light\""));
    assert!(formatted.contains("mode: 'dark'"));
    assert!(formatted.contains("padding: 2px 4px"));
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn dispatches_embedded_typescript_and_json() {
    let source = r#"<script type="application/x-typescript">const option:{name:string}={name:"preview"};</script>
<script type="application/json">{"features":[1,2],"enabled":true}</script>"#;
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(
        formatted,
        concat!(
            "<script type=\"application/x-typescript\">\n",
            "    const option: { name: string } = { name: 'preview' }\n",
            "</script>\n",
            "<script type=\"application/json\">\n",
            "    { \"features\": [1, 2], \"enabled\": true }\n",
            "</script>\n",
        ),
    );
}

#[test]
fn custom_attribute_order_reuses_oxc_layout() {
    let mut config = tempfile::NamedTempFile::new().unwrap();
    let mut options: serde_json::Value =
        serde_json::from_slice(&fs::read(CONFIG).unwrap()).unwrap();
    options["sortHtmlAttributes"] = "custom".into();
    options["customHtmlAttributesOrder"] = serde_json::json!(["id", "aria-.+", "class"]);
    serde_json::to_writer(&mut config, &options).unwrap();
    config.flush().unwrap();

    let source = "<div title='Test' class='card' aria-label='Card' id='demo' data-ready></div>";
    let ordered = "<div id='demo' aria-label='Card' class='card' title='Test' data-ready></div>";
    let format_with_order = |source| {
        successfully_formatted(stdin_output(
            blade()
                .arg("--config")
                .arg(config.path())
                .args(["--stdin-filepath", "view.blade.php"]),
            source,
        ))
    };
    let formatted = format_with_order(source);
    assert_eq!(formatted, successfully_formatted(blade_output(ordered)));
    assert_eq!(format_with_order(&formatted), formatted);
}

#[test]
fn expands_attributes_at_the_configured_threshold_in_nested_blade_markup() {
    let config = tempfile::NamedTempFile::new().unwrap();
    let set_minimum = |minimum| {
        let options = serde_json::json!({
            "wrapAttributes": "force-expand-multiline",
            "wrapAttributesMinAttrs": minimum,
            "useTabs": true,
            "endOfLine": "crlf",
        });
        fs::write(config.path(), options.to_string()).unwrap();
    };
    set_minimum(3);
    let format = |source| {
        successfully_formatted(stdin_output(
            blade()
                .arg("--config")
                .arg(config.path())
                .args(["--stdin-filepath", "view.blade.php"]),
            source,
        ))
    };
    let source = concat!(
        "<main>\n@if($enabled)\n",
        "<div id='first' role='group'></div>\n",
        "<div id='second' role='group' data-ready></div>\n",
        "<script>const state={active:true}</script>\n",
        "@endif\n</main>\n",
    );
    let formatted = format(source);
    assert!(formatted.contains("\r\n\t\t<div id=\"first\" role=\"group\"></div>\r\n"));
    assert!(formatted.contains(concat!(
        "\r\n\t\t<div\r\n",
        "\t\t\tid=\"second\"\r\n\t\t\trole=\"group\"\r\n",
        "\t\t\tdata-ready\r\n\t\t></div>\r\n",
    )));
    assert!(formatted.contains("\r\n\t\t\tconst state = { active: true };\r\n"));
    assert_eq!(format(&formatted), formatted);

    set_minimum(0);
    let formatted = format("<main>\n@if($enabled)\n<div id='first'></div>\n@endif\n</main>");
    assert!(formatted.contains("\r\n\t\t<div\r\n\t\t\tid=\"first\"\r\n\t\t></div>\r\n"));
    assert_eq!(format(&formatted), formatted);
}

#[test]
fn conditional_branches_keep_oxc_layout_at_their_nesting_depth() {
    let first = r#"<main id='dashboard' class='home'><script>const params={name:"dashboard"};</script></main>"#;
    let second = "<aside>Empty</aside>";
    let third = "<footer>Disabled</footer>";
    let source = format!(
        "  @if ($enabled)\n{first}\n  @elseif (feature('preview)'))\n{second}\n  @else\n{third}\n  @endif\n",
    );
    let html_body = |body| {
        let baseline = successfully_formatted(blade_output(&format!("<div>\n{body}\n</div>\n")));
        baseline
            .strip_prefix("<div>\n")
            .unwrap()
            .strip_suffix("</div>\n")
            .unwrap()
            .to_owned()
    };
    let expected = format!(
        "@if ($enabled)\n{}@elseif (feature('preview)'))\n{}@else\n{}@endif\n",
        html_body(first),
        html_body(second),
        html_body(third),
    );
    let formatted = successfully_formatted(blade_output(&source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn formats_a_conditional_inside_a_full_html_document() {
    let source = concat!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n",
        "<head><title>Document</title></head>\n<body>\n",
        "    @if($someValue)\n<p>test</p>\n@else\n",
        "<div><p>test</p></div>\n@endif\n",
        "<footer>after the conditional</footer>\n</body>\n</html>",
    );
    let output = blade_output(source);
    assert!(output.stderr.is_empty(), "{output:?}");
    let formatted = successfully_formatted(output);
    assert_eq!(
        formatted,
        concat!(
            "<!doctype html>\n<html lang=\"en\">\n",
            "    <head>\n        <title>Document</title>\n    </head>\n",
            "    <body>\n",
            "        @if ($someValue)\n            <p>test</p>\n",
            "        @else\n            <div><p>test</p></div>\n        @endif\n",
            "        <footer>after the conditional</footer>\n",
            "    </body>\n</html>\n",
        ),
    );
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn nested_conditionals_match_equivalent_html_and_embedded_layout() {
    let body = concat!(
        "<section id='metrics' aria-label='Dashboard metrics'><span>Ready</span></section>\n",
        "<script>const options={name:'dashboard',mode:'preview'};</script>\n",
        "<style>.tile{color:red;padding:2px 4px}</style>\n",
    );
    let source = format!(
        "<main>\n@if($enabled)\n<article>\n@unless  ($hidden)\n{body}@else\n<p>Hidden</p>\n@endunless\n</article>\n@elseif($loading)\n<p>Loading</p>\n@else\n@endif\n</main>"
    );
    let html = format!(
        "<main>\n<div>\n<article>\n<div>\n{body}</div>\n<div>\n<p>Hidden</p>\n</div>\n</article>\n</div>\n<div>\n<p>Loading</p>\n</div>\n<div></div>\n</main>"
    );
    let baseline = successfully_formatted(blade_output(&html));
    let expected = baseline
        .replace(
            "    <div>\n        <article>",
            "    @if ($enabled)\n        <article>",
        )
        .replace(
            "            <div>\n                <section",
            "            @unless ($hidden)\n                <section",
        )
        .replace(
            "            </div>\n            <div>\n",
            "            @else\n",
        )
        .replace(
            "            </div>\n        </article>",
            "            @endunless\n        </article>",
        )
        .replace("    </div>\n    <div>\n", "    @elseif ($loading)\n")
        .replace("    </div>\n    <div></div>\n", "    @else\n    @endif\n");
    assert!(expected.contains("                <section\n"));
    assert!(expected.contains("                    const options = {\n"));
    assert!(expected.contains("                    .tile {\n"));
    let output = blade_output(&source);
    assert!(output.stderr.is_empty(), "{output:?}");
    let formatted = successfully_formatted(output);
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn formats_directive_indentation_and_embedded_php() {
    let source = concat!(
        "<section>\n@can([\"update\",'read'],$user)\n",
        "@if($count< 3)\n{{$user->foo}}\n",
        "@elseif($count<4)\n        {{-- More results --}}\n@endif\n",
        "@elsecan(['delete'], $user)\n<p>Delete</p>\n@else\n<p>Read</p>\n@endcan\n</section>"
    );
    let expected = concat!(
        "<section>\n    @can(['update', 'read'], $user)\n",
        "        @if ($count < 3)\n            {{ $user->foo }}\n",
        "        @elseif ($count < 4)\n            {{-- More results --}}\n        @endif\n",
        "    @elsecan(['delete'], $user)\n        <p>Delete</p>\n    @else\n        <p>Read</p>\n    @endcan\n</section>\n"
    );
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn formats_echoes_in_text_and_attributes_without_losing_php_quotes() {
    let source = r#"<main>
<p title='{{ $locale["label"] }}'>Hello, {{$user->name}}.</p>
<p>{!! render($content); !!}</p>
</main>"#;
    let expected = concat!(
        "<main>\n",
        "    <p title=\"{{ $locale['label'] }}\">\n",
        "        Hello, {{ $user->name }}.\n",
        "    </p>\n",
        "    <p>{!! render($content) !!}</p>\n",
        "</main>\n",
    );
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn aligns_php_code_and_keeps_newlines_inside_string_literals() {
    let source = "<main>\n@php\n$text=\"Line one\n  Line two\";\n$value=3;\n@endphp\n</main>";
    let expected = concat!(
        "<main>\n    @php\n",
        "        $text = 'Line one\n  Line two';\n        $value = 3;\n",
        "    @endphp\n</main>\n"
    );
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn formats_inline_leaf_directives_in_conditional_branches() {
    let source = concat!(
        "<main>\n@if($enabled)\n",
        "<input type='checkbox'\n@checked(old('active',$user->active)) />\n",
        "<button @disabled($errors->isNotEmpty() )>@lang( 'Submit your changes' )</button>\n",
        "@endif\n</main>\n",
    );
    let equivalent_html = concat!(
        "<main>\n<div>\n",
        "<input type='checkbox' data-checked />\n",
        "<button data-disabled------------------->Submit-your-changes---xyz</button>\n",
        "</div>\n</main>\n",
    );
    let expected = successfully_formatted(blade_output(equivalent_html))
        .replace("    <div>", "    @if ($enabled)")
        .replace("    </div>", "    @endif")
        .replace("data-checked", "@checked(old('active', $user->active))")
        .replace(
            "data-disabled-------------------",
            "@disabled($errors->isNotEmpty())",
        )
        .replace("Submit-your-changes---xyz", "@lang('Submit your changes')");
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn formats_components_with_static_attributes_in_conditional_branches() {
    let source = concat!(
        "<x-app-layout title='Example'>\n@if($enabled)\n",
        "<x-badge label='New'    >Badge</x-badge>\n",
        "@endif\n</x-app-layout>\n",
    );
    let equivalent_html = concat!(
        "<article title='Example'>\n<div>\n",
        "<span label='New'    >Badge</span>\n",
        "</div>\n</article>\n",
    );
    let expected = successfully_formatted(blade_output(equivalent_html))
        .replace("article", "x-app-layout")
        .replace("span", "x-badge")
        .replace("    <div>", "    @if ($enabled)")
        .replace("    </div>", "    @endif");
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn expands_conditional_shorthand_at_the_surrounding_html_depth() {
    let source = concat!(
        "<main>\n",
        "@if($enabled) <script>const state={mode:'active'}</script> ",
        "@elseif($loading) {{ 'waiting @else inside an echo' }} @else <p>Closed</p> @endif\n",
        "</main>\n",
    );
    let equivalent_html = concat!(
        "<main>\n<div>\n<script>const state={mode:'active'}</script>\n</div>\n",
        "<div>\n<!-- waiting -->\n</div>\n<div>\n<p>Closed</p>\n</div>\n</main>\n",
    );
    let expected = successfully_formatted(blade_output(equivalent_html))
        .replace("    </div>\n    <div>\n", "    <div>\n")
        .replacen("    <div>", "    @if ($enabled)", 1)
        .replacen("    <div>", "    @elseif ($loading)", 1)
        .replacen("    <div>", "    @else", 1)
        .replace("    </div>", "    @endif")
        .replace("<!-- waiting -->", "{{ 'waiting @else inside an echo' }}");
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn formats_parenthesized_php_without_opening_a_template_block() {
    let source = "<main>\n@php( $count=1 )\n<p>{{ $count }}</p>\n</main>";
    let expected = "<main>\n    @php($count = 1)\n    <p>{{ $count }}</p>\n</main>\n";
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn formats_blade_script_expressions_with_oxc_at_the_surrounding_depth() {
    let source = concat!(
        "<main>\n@if($enabled)\n<script type='module'>\n",
        "const settings={mode:@js( $settings -> mode )};\n",
        "const errors=[\n@json( $errors -> all(\"display\") ),\notherErrors\n];\n",
        "const count={{$count}};\n",
        "</script>\n@endif\n</main>\n",
    );
    let equivalent_html = concat!(
        "<main>\n<div>\n<script type='module'>\n",
        "const settings={mode:settingsModeValue};\n",
        "const errors=[\nformattedApplicationErrors,\notherErrors\n];\n",
        "const count=counterValue;\n",
        "</script>\n</div>\n</main>\n",
    );
    let expected = successfully_formatted(blade_output(equivalent_html))
        .replace("    <div>", "    @if ($enabled)")
        .replace("    </div>", "    @endif")
        .replace("settingsModeValue", "@js($settings->mode)")
        .replace(
            "formattedApplicationErrors",
            "@json($errors->all('display'))",
        )
        .replace("counterValue", "{{ $count }}");
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn keeps_css_at_rules_in_oxc_style_layout_inside_a_blade_branch() {
    let css = "<style>@media(max-width:40rem){.card+.card{color:red}}</style>";
    let source = format!("<main>\n@if($enabled)\n{css}\n@endif\n</main>\n");
    let equivalent_html = format!("<main>\n<div>\n{css}\n</div>\n</main>\n");
    let expected = successfully_formatted(blade_output(&equivalent_html))
        .replace("    <div>", "    @if ($enabled)")
        .replace("    </div>", "    @endif");
    let formatted = successfully_formatted(blade_output(&source));
    assert!(formatted.contains("\n            @media (max-width: 40rem) {"));
    assert!(formatted.contains("\n                .card + .card {"));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn formats_component_bindings_at_the_surrounding_html_depth() {
    let source = concat!(
        "<main>\n@if($enabled)\n",
        "<x-badge :count=\"$count+1\" :$label ::class=\"{ on: true }\" />\n",
        "@endif\n</main>\n",
    );
    let equivalent_html = concat!(
        "<main>\n<div>\n",
        "<input data-count=\"$count + 1\" data-label data-class=\"{ on: true }\" />\n",
        "</div>\n</main>\n",
    );
    let expected = successfully_formatted(blade_output(equivalent_html))
        .replace("    <div>", "    @if ($enabled)")
        .replace("    </div>", "    @endif")
        .replace("<input", "<x-badge")
        .replace("data-count", ":count")
        .replace("data-label", ":$label")
        .replace("data-class", "::class");
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn formats_bindings_only_for_configured_component_prefixes() {
    let config = tempfile::NamedTempFile::new().unwrap();
    fs::write(
        config.path(),
        r#"{"componentPrefix":["ui:"],"endOfLine":"crlf"}"#,
    )
    .unwrap();
    let format = |source| {
        successfully_formatted(stdin_output(
            blade()
                .arg("--config")
                .arg(config.path())
                .args(["--stdin-filepath", "view.blade.php"]),
            source,
        ))
    };
    let source = concat!(
        "<main>\n",
        "<ui:badge :count=\"$count+1\" />\n",
        "<other:badge :count=\"$count+1\"></other:badge>\n",
        "</main>\n",
    );
    let formatted = format(source);
    assert!(formatted.contains("<ui:badge :count=\"$count + 1\" />\r\n"));
    assert!(formatted.contains("<other:badge :count=\"$count+1\">"));
    assert!(!formatted.contains("</ui:badge>"));
    assert_eq!(format(&formatted), formatted);
}

#[test]
fn formats_around_blade_comments_and_preserves_disabled_regions() {
    let source = concat!(
        "<main>\n@if($enabled)\n",
        "{{--@else\n<div>Unclosed markup in comment\n@endif--}}\n",
        "{{-- blade-formatter-disable-next-line --}}\r\n",
        "  <div   id='preserved'></div>\r\n",
        "{{-- blade-formatter-disable --}}\n",
        "                {{ $enabled}}\r\n",
        "    <p    id='preserved'>Badge</p>\n",
        "{{-- blade-formatter-enable --}}\n",
        "<p    id='formatted'>Visible</p>\n",
        "@endif\n</main>\n",
    );
    let expected = concat!(
        "<main>\n    @if ($enabled)\n",
        "        {{-- @else\n<div>Unclosed markup in comment\n@endif --}}\n",
        "        {{-- blade-formatter-disable-next-line --}}\r\n",
        "  <div   id='preserved'></div>\r\n",
        "        {{-- blade-formatter-disable --}}\n",
        "                {{ $enabled}}\r\n",
        "    <p    id='preserved'>Badge</p>\n",
        "        {{-- blade-formatter-enable --}}\n",
        "        <p id=\"formatted\">Visible</p>\n",
        "    @endif\n</main>\n",
    );
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn preserves_front_matter_before_blade_projection() {
    let header = "\u{feff}---\r\nexample: |\r\n    @else\r\n---\r\n\r\n";
    let body = "<main>\n@if($enabled)\n<p>Visible</p>\n@endif\n</main>\n";
    let expected_body = successfully_formatted(blade_output(body));
    let formatted = successfully_formatted(blade_output(&format!("{header}{body}")));
    assert_eq!(formatted, format!("{header}{expected_body}"));
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn keeps_consecutive_sections_nested_when_both_have_closing_directives() {
    let source = "<main>\n@section('outer')\n@section('inner')\n<p>Body</p>\n@endsection\n@endsection\n</main>\n";
    let expected = concat!(
        "<main>\n    @section('outer')\n        @section('inner')\n",
        "            <p>Body</p>\n        @endsection\n    @endsection\n</main>\n",
    );
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn script_directive_blocks_match_oxc_layout_at_the_surrounding_depth() {
    let source = concat!(
        "<main><script>\n",
        "if(ready){\n",
        "@if($enabled)\n",
        "show({hello:[1,2]});\n",
        "@else\n",
        "hide();\n",
        "@endif\n",
        "}\n",
        "</script></main>\n",
    );
    let equivalent = concat!(
        "<main><script>\n",
        "if(ready){\n",
        "{\n",
        "show({hello:[1,2]});\n",
        "}\n",
        "{\n",
        "hide();\n",
        "}\n",
        "}\n",
        "</script></main>\n",
    );
    let expected = successfully_formatted(blade_output(equivalent));
    let formatted = successfully_formatted(blade_output(source));
    let projected = formatted
        .replace("@if ($enabled)", "{")
        .replace("            @else", "            }\n            {")
        .replace("@endif", "}");
    assert_eq!(projected, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn style_directive_blocks_match_oxc_layout_at_the_surrounding_depth() {
    let source = concat!(
        "<main><style>\n",
        "@if($enabled)\n",
        ".swatch{color:red;margin:0}\n",
        "@endif\n",
        "</style></main>\n",
    );
    let equivalent = source
        .replace("@if($enabled)", "@media all {")
        .replace("@endif", "}");
    let expected = successfully_formatted(blade_output(&equivalent))
        .replace("@media all {", "@if ($enabled)")
        .replace("        }\n    </style>", "        @endif\n    </style>");
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn php_delimiters_inside_strings_and_comments_stay_inside_blade_expressions() {
    let source = concat!(
        "<main>\n",
        "@widget($x/* ) */,   'alpha')\n",
        "<p>{{ '}}' .  $x }}</p>\n",
        "{!! '!!}' .   $x !!}\n",
        "@endwidget\n",
        "</main>\n",
    );
    let formatted = successfully_formatted(blade_output(source));
    assert!(formatted.contains("    @widget("));
    assert!(formatted.contains("        <p>{{ '}}' . $x }}</p>"));
    assert!(formatted.contains("        {!! '!!}' . $x !!}"));
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn balances_blade_branches_inside_one_html_start_tag() {
    let source = concat!(
        "<main>\n",
        "<input id='name'\n",
        "@if($enabled)\n",
        "class='enabled'\n",
        "@else\n",
        "disabled\n",
        "@endif\n",
        ">\n",
        "</main>\n",
    );
    let equivalent = source
        .replace("@if($enabled)", "data-open")
        .replace("@else", "data-else")
        .replace("@endif", "data-close");
    let expected = successfully_formatted(blade_output(&equivalent))
        .replace("data-open", "@if ($enabled)")
        .replace("data-else", "@else")
        .replace("data-close", "@endif");
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn preserves_blade_echo_whitespace_in_raw_html_bodies() {
    let source =
        "<main>\n@if($show)\n<textarea rows='2'>\n {{  $text }}   \n</textarea>\n@endif\n</main>\n";
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(
        formatted,
        "<main>\n    @if ($show)\n        <textarea rows=\"2\">\n {{  $text }}   \n</textarea>\n    @endif\n</main>\n",
    );
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn formats_a_named_slot_containing_a_raw_blade_echo() {
    let source = "<x-card>\n<x-slot:title>\n<pre>Hello {{  $name }}   </pre>\n</x-slot>\n</x-card>";
    let output = blade_output(source);
    assert!(output.stderr.is_empty(), "{output:?}");
    let formatted = successfully_formatted(output);
    assert_eq!(
        formatted,
        "<x-card>\n    <x-slot:title>\n        <pre>Hello {{  $name }}   </pre>\n    </x-slot>\n</x-card>\n",
    );
    let second_pass = blade_output(&formatted);
    assert!(second_pass.stderr.is_empty(), "{second_pass:?}");
    assert_eq!(successfully_formatted(second_pass), formatted);
}

#[test]
fn formats_a_conditional_tag_pair_around_a_raw_echo_inside_a_named_slot() {
    let source = concat!(
        "<x-card>\n<x-slot:title>\n",
        "@if($visible)\n<section>\n@endif\n",
        "<pre>Hello {{  $name }}   </pre>\n",
        "@if($visible)\n</section>\n@endif\n",
        "</x-slot>\n</x-card>",
    );
    let output = blade_output(source);
    assert!(output.stderr.is_empty(), "{output:?}");
    let formatted = successfully_formatted(output);
    assert_eq!(
        formatted,
        concat!(
            "<x-card>\n    <x-slot:title>\n",
            "        @if ($visible)\n            <section>\n        @endif\n",
            "        <pre>Hello {{  $name }}   </pre>\n",
            "        @if ($visible)\n            </section>\n        @endif\n",
            "    </x-slot>\n</x-card>\n",
        ),
    );
    let second_pass = blade_output(&formatted);
    assert!(second_pass.stderr.is_empty(), "{second_pass:?}");
    assert_eq!(successfully_formatted(second_pass), formatted);
}

#[test]
fn preserves_ambiguous_conditional_boundaries() {
    for source in [
        "<script>\nconst settings = '@js($settings)';\n</script>\n",
        "<script>\n// @js($settings)\nconst settings = {};\n</script>\n",
        "<script>\nconst @js($name) = 1;\n</script>\n",
        "<script>\nconst data = { @js($name) };\n</script>\n",
        "<script type='application/json'>@json($settings)</script>\n",
        "<x-badge :$count->value class='pill' />\n",
        "<x-badge :count />\n",
        "<x-badge :count=\"$count\" /></x-badge>\n",
        "<x-badge :live=\"@env('production') enabled @endenv\" />\n",
        "<main>\n@if($enabled)\n<x-badge>\n@else\n<p>Disabled</p>\n@endif\n</x-badge>\n</main>\n",
        "@if ($enabled)\n<section>\n@else\n<article>\n@endif\n",
        "@if ($enabled)\n<div>\n@else\n<p>Empty</p>\n@endif\n",
        "<section>\n@if($enabled)\n</section>\n<section>\n@endif\n</section>",
        "<ul>\n@if($enabled)\n<li>On\n@else\n<li>Off\n@endif\n</ul>",
        "<div\n@if($enabled)\nclass='enabled'\n></div><div\n@endif\n></div>",
        "<div title=\"\n@if($enabled)\nEnabled\n@endif\n\"></div>",
        "<div title=\"\n@if($enabled) Enabled @endif\n\"></div>",
        "<main>\n@if($enabled) <div> @else </div> @endif\n</main>",
        "<!--\n@if($enabled)\n<p>Commented out</p>\n@endif\n-->",
        "<main>\n<pre>\n@if($enabled)\n  literal whitespace\n</pre>\n@endif\n</main>",
        "<x-card>\n<x-slot:title>\n<pre>\n@if($enabled)\n</pre>\n@endif\n</x-slot>\n</x-card>",
        "<script>\nconst literal = `\n@if($enabled)\nconsole.log('enabled');\n@endif\n`;\n</script>",
        "<script>\nconst f = () =>\n@if($enabled)\nfoo();\n@endif\n</script>",
        "<main>\n@widget($enabled)\n<section>\n@endwidget\n</section>\n</main>",
        "<style>\n.tile {\n@if($enabled)\ncolor: red;\n}\nother {\n@endif\ncolor: blue;\n}\n</style>",
        "<script>\nif (ready) {\n@if($enabled)\n}\n{\n@endif\n}\n</script>",
        "<main>\n@media(max-width: 40rem)\n<p>Possible custom directive</p>\n</main>",
        "<main>\n@if($enabled)\n@else\n@elseif($loading)\n@endif\n</main>",
        "<input @if($enabled) checked @else disabled @elseif($loading) readonly @endif>",
        "<main>\n@auth\n@elseauth\n@else\n@endauth\n</main>",
        "@if($open)\n<div>\n@endif\n<span>Content</span>\n@if($close)\n</div>\n@endif\n",
        "@if($enabled)\n<div>\n@endif\n<span>Content</span>\n@if($enabled)\n</section>\n@endif\n",
        "@if($enabled)\n<pre>\n@endif\n  keep  spaces\n@if($enabled)\n</pre>\n@endif\n",
        "<main>\n@if($enabled)\n{{-- prettier-ignore --}}\n<p     id='test'>Test\n@endif\n</p></main>",
        "<div title=\"@checked($enabled)\"></div>",
        "<div data-@checked($enabled)></div>",
        "<main>\n@if($enabled)\n{{-- blade-formatter-disable-next-line --}}\n<section>\n@else\n</section>\n@endif\n</main>",
        "<main>\n@if($enabled)\n{{-- blade-formatter-disable --}}\n@else\n{{-- blade-formatter-enable --}}\n@endif\n</main>",
    ] {
        let output = blade_output(source);
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("skipped"),
            "{output:?}"
        );
        assert_eq!(successfully_formatted(output), source);
    }
}

#[test]
fn malformed_plain_html_reports_an_engine_error() {
    let output = blade_output("<div><section></div>");
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Syntax error"));
}

#[test]
fn check_and_write_agree() {
    let path = env::temp_dir().join(format!("bladefmt-{}.blade.php", std::process::id()));
    struct TempFile<'a>(&'a Path);
    impl Drop for TempFile<'_> {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.0);
        }
    }
    let _temp_file = TempFile(&path);
    let source = "<div     id='test'>hi</div>";
    fs::write(&path, source).unwrap();

    let checked = blade().arg("--check").arg(&path).output().unwrap();
    assert_eq!(checked.status.code(), Some(1));
    assert_eq!(fs::read_to_string(&path).unwrap(), source);

    successfully_formatted(blade().arg("--write").arg(&path).output().unwrap());
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        successfully_formatted(blade_output(source)),
    );

    let checked = blade().arg("--check").arg(&path).output().unwrap();
    assert!(checked.status.success());
}

#[test]
fn preserves_scripts_when_blade_boundaries_split_expressions() {
    for source in [
        "<script>\nconst x = 1\n@if(true)\n+ 2\n@endif\n;\n</script>\n",
        "<script>\n@if(true)\nconst x = 1\n@endif\n+ 2;\n</script>\n",
        "<script>\nlet x = 1\n@if(true)\n(consume)(x)\n@endif\n;\n</script>\n",
        "<script>\nfunction f() {\nreturn\n@if(true)\n42;\n@endif\n}\n</script>\n",
    ] {
        let output = blade_output(source);
        // `return` followed by a newline is already a complete statement.
        if !source.contains("return\n") {
            assert!(String::from_utf8_lossy(&output.stderr).contains("skipped"));
            assert_eq!(successfully_formatted(output), source);
        } else {
            let formatted = successfully_formatted(output);
            assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
        }
    }
}

#[test]
fn chooses_attribute_quotes_after_restoring_echoes() {
    for (source, attribute) in [
        (
            r#"<x-demo label='{{ "hello $name" }}' />"#,
            r#"label='{{ "hello $name" }}'"#,
        ),
        (
            r#"<x-demo label="{{ 'hello' }}" />"#,
            r#"label="{{ 'hello' }}"#,
        ),
        (
            r#"<div title='{!! "hello $name" !!}'></div>"#,
            r#"title='{!! "hello $name" !!}'"#,
        ),
    ] {
        let formatted = successfully_formatted(blade_output(source));
        assert!(formatted.contains(attribute), "{formatted}");
        assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
    }
    // Neither delimiter is safe after restoration: preserve the original.
    let ambiguous =
        r#"<main><x-demo   label='{{ "hello $name's" }}' /><p   id='after'>After</p></main>"#;
    let output = blade_output(ambiguous);
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("skipped"),
        "{output:?}"
    );
    let formatted = successfully_formatted(output);
    assert!(
        formatted.contains(r#"label='{{ "hello $name's" }}'"#),
        "{formatted}"
    );
    assert!(
        formatted.contains(r#"<p id="after">After</p>"#),
        "{formatted}"
    );
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn leaves_word_adjacent_directives_and_html_event_attributes_literal() {
    for source in [
        "<p>foo@if(false) bar@endif</p>",
        "<p>café@if(false) bar@endif</p>",
        "<p>cafe\u{301}@if(false) bar@endif</p>",
        "<p>foo_@if(false) bar@endif</p>",
        "<p>person@example.com</p>",
        "<button @click=\"count++\">Click</button>",
        "<button @click>Click</button>",
        "<button\n@click.prevent=\"count++\"\n>Click</button>",
        "<main>\n@if($ok)\n<p>person@example.com</p>\n<button @click=\"count++\">Click</button>\n@endif\n</main>",
    ] {
        let output = blade_output(source);
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("skipped"),
            "{output:?}"
        );
        let formatted = successfully_formatted(output);
        if source.contains("foo@if") {
            assert!(formatted.contains("foo@if(false) bar@endif"));
        }
        assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
    }
}

#[test]
fn preserves_javascript_literals_containing_unknown_echo_output() {
    for single_quote in [false, true] {
        let config = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            config.path(),
            format!(r#"{{"singleQuote":{single_quote}}}"#),
        )
        .unwrap();
        let run = |source: &str| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_bladefmt"));
            command
                .env_remove("PATH")
                .arg("--config")
                .arg(config.path())
                .args(["--stdin-filepath", "view.blade.php"]);
            successfully_formatted(stdin_output(&mut command, source))
        };
        for literal in [
            "'{!! $msg !!}'",
            "'{!!$msg!!}'",
            "\"{!! $msg !!}\"",
            "'before {!! $msg !!} after'",
            "'{{ $msg }}'",
            "'it\\'s {!! $msg !!}'",
        ] {
            let source = format!("<script>const msg={literal};const data={{x:1}};</script>");
            let formatted = run(&source);
            assert!(formatted.contains(literal), "{formatted}");
            assert!(formatted.contains("const data = { x: 1 }"), "{formatted}");
            assert_eq!(run(&formatted), formatted);
        }
    }
}

#[test]
fn livewire_blocks_keep_the_same_layout_as_equivalent_html() {
    let source = concat!(
        "<main>\n@assets\n<style>.label{color:red}</style>\n@endassets\n",
        "@script\n<script>const options={open:true}</script>\n@endscript\n",
        "@teleport('body')\n<div wire:click=\"dismiss()\">Close</div>\n@endteleport\n</main>\n",
    );
    let html = source
        .replace("@assets", "<div>")
        .replace("@endassets", "</div>")
        .replace("@script", "<div>")
        .replace("@endscript", "</div>")
        .replace("@teleport('body')", "<div>")
        .replace("@endteleport", "</div>");
    let expected = successfully_formatted(blade_output(&html));
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(
        formatted
            .replace("@assets", "<div>")
            .replace("@endassets", "</div>")
            .replace("@script", "<div>")
            .replace("@endscript", "</div>")
            .replace("@teleport('body')", "<div>")
            .replace("@endteleport", "</div>"),
        expected
    );
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn livewire_block_crossing_a_tag_reports_the_original_boundary() {
    let source = "<main>\n@teleport('body')\n</main>\n@endteleport\n";
    let output = blade_output(source);
    assert!(String::from_utf8_lossy(&output.stderr).contains("skipped"));
    assert_eq!(successfully_formatted(output), source);
}

#[test]
fn typed_echo_attributes_wrap_like_equivalent_html_at_the_same_depth() {
    let source = concat!(
        "<main>\n<section>\n",
        "<x-demo id=\"keep-the-following-attributes-wrapped-at-the-same-depth\" ",
        "label='{{ \"Hello $name\" }}' data-status=\"{{ $status }}\" />\n",
        "</section>\n</main>\n",
    );
    // Match the rendered attribute widths so the comparison includes wrapping.
    let equivalent = source
        .replace("'{{ \"Hello $name\" }}'", "\"abcdefghijklmnopqrs\"")
        .replace("{{ $status }}", "0123456789012");
    let html = successfully_formatted(blade_output(&equivalent));
    let expected = html
        .replace("\"abcdefghijklmnopqrs\"", "'{{ \"Hello $name\" }}'")
        .replace("0123456789012", "{{ $status }}");
    let formatted = successfully_formatted(blade_output(source));
    assert_eq!(formatted, expected);
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn nested_branch_bodies_keep_their_own_markup_and_embedded_layout() {
    let source = concat!(
        "<main>\n",
        "@if($active)\n",
        "<script>const options={open:true,count:2}</script>\n",
        "@elseif($enabled)\n",
        "@forelse($items as $item)\n",
        "<button x-on:click=\"count=count+1\" title=\"Item {{  $item }}\">",
        "{{  $item }}</button>\n",
        "@empty\n",
        "<p>Empty</p>\n",
        "@endforelse\n",
        "@else\n",
        "<style>.tile{color:red}</style>\n",
        "@endif\n",
        "</main>\n",
    );
    let surrogate = |text: &str| {
        text.replace("@if ($active)", "<div>")
            .replace("@elseif ($enabled)", "</div>\n    <div>")
            .replace("@forelse($items as $item)", "<div>")
            .replace("@empty", "</div>\n        <div>")
            .replace("@endforelse", "</div>")
            .replace("@else", "</div>\n    <div>")
            .replace("@endif", "</div>")
            .replace("{{ $item }}", "item-name!")
    };
    let formatted = successfully_formatted(blade_output(source));
    let html_source = surrogate(
        &source
            .replace("@if(", "@if (")
            .replace("@elseif(", "@elseif (")
            .replace("{{  $item }}", "{{ $item }}"),
    );
    let equivalent_html = successfully_formatted(blade_output(&html_source));
    assert_eq!(surrogate(&formatted), equivalent_html);
    assert!(formatted.contains("const options = { open: true, count: 2 }"));
    assert!(formatted.contains("x-on:click=\"count = count + 1\""));
    assert!(formatted.contains("title=\"Item {{ $item }}\""));
    assert!(formatted.contains("color: red;"));
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}
