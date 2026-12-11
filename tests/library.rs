use std::fs;
use std::io::{ErrorKind, Write};
use std::process::{Command, Stdio};

use bladefmt::{FormatResult, Formatter, format};

#[test]
fn formats_a_blade_string_with_defaults() {
    let source = "<p>{{  $name }}</p>";
    let output = format(source).unwrap();

    assert_eq!(output, "<p>{{ $name }}</p>\n");
    assert_eq!(format(&output).unwrap(), output);
}

#[test]
fn reports_skipped_templates_and_preserves_the_original_text() {
    let source = "@if ($show)\n<div>\n@else\n<section>\n@endif\n";
    let formatter = Formatter::new();

    assert!(matches!(
        formatter.format_with_outcome(source).unwrap(),
        FormatResult::Skipped(_)
    ));
    assert_eq!(formatter.format(source).unwrap(), source);
    assert_eq!(
        format("<div title=\"unclosed>").unwrap_err().kind(),
        ErrorKind::InvalidData
    );
}

#[test]
fn project_settings_match_the_cli_for_an_unsaved_buffer() {
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join(".editorconfig"),
        "root = true\n[*.blade.php]\nindent_size = 6\ninsert_final_newline = false\n",
    )
    .unwrap();
    let path = project.path().join("view.blade.php");
    let source = "<main>\n@if($show)\n<p>{{  $name }}</p>\n@endif\n</main>\n";
    let formatter = Formatter::from_path(&path, None).unwrap();
    let output = formatter.format(source).unwrap();

    assert_eq!(
        output,
        "<main>\n      @if ($show)\n            <p>{{ $name }}</p>\n      @endif\n</main>"
    );

    let mut cli = Command::new(env!("CARGO_BIN_EXE_bladefmt"))
        .arg("--stdin-filepath")
        .arg(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    cli.stdin
        .take()
        .unwrap()
        .write_all(source.as_bytes())
        .unwrap();
    let cli = cli.wait_with_output().unwrap();

    assert!(cli.status.success(), "{}", cli.status);
    assert!(cli.stderr.is_empty(), "{:?}", cli.stderr);
    assert_eq!(output.as_bytes(), cli.stdout);
    assert!(!path.exists());
}

#[test]
fn skip_diagnostics_locate_the_original_blade_construct() {
    let cases = [
        ("<p>é</p>\n@endif\n", 2, "directive @endif"),
        ("<p>okay</p>\n@if\n", 2, "arguments for @if"),
        (
            "\n@if ($show)\n@else\n<p>x</p>\n",
            2,
            "unclosed @if block; expected @endif",
        ),
        (
            "<p>okay</p>\n@case(1)\n",
            2,
            "@case has no matching @switch",
        ),
        ("<p>okay</p>\n<p>{{ $name</p>\n", 2, "Blade echo"),
        ("<p>{{ $first }}\n{{ $second</p>\n", 2, "Blade echo"),
        ("<p>okay</p>\n{{-- unclosed\n", 2, "Blade comment"),
        (
            "@if ($show)\n<div>\n@else\n<section>\n@endif\n",
            3,
            "Blade branches cross HTML tag boundaries",
        ),
        (
            "---\ntitle: example\n---\n\n@endif\n",
            5,
            "directive @endif",
        ),
        ("<p>é</p>\r\n\r\n@endif\r\n", 3, "directive @endif"),
        ("<p>é</p>\r\r@endif\r", 3, "directive @endif"),
        (
            "<p>okay</p>\n<p>bFmt_reserved</p>\n{{ $name }}\n",
            2,
            "reserved formatter marker",
        ),
        (
            "{{-- blade-formatter-disable --}}\n{{ $name }}\n",
            1,
            "formatting disabled",
        ),
        (
            "<x-card\n :missing\n/>\n",
            2,
            "ambiguous component binding `:missing`",
        ),
        (
            "<div>\n@isset($actions)\n{{ $actions }}\n@else\n<p>{{ $description }}</span></p>\n@endisset\n</div>\n",
            5,
            "unexpected end tag `</span>`: `<p>` opened on line 5 is still open",
        ),
        (
            "<div>\n@if ($ready)\n<div class=\"panel\">\n<form wire:submit=\"save\">\n<div>\n</div>\n@endif\n</div>\n",
            8,
            "unexpected end tag `</div>`: `<form>` opened on line 4 is not closed before `@endif` on line 7",
        ),
        (
            "<div>\n<x-slot:title>Title</x-slot>\n@if ($open)\n<section>\n@endif\n</section>\n</div>\n",
            5,
            "`@if ($open)` (line 3) and `@endif` are in different HTML elements (`<section>` opened on line 4 is still open)",
        ),
        (
            "<div>\n@if ($open)\n<button wire:click='stop(true)''>\nStop\n</button>\n@endif\n</div>\n",
            2,
            "@endif on line 6 is inside a tag or quoted value that starts on line 3",
        ),
        (
            "<div>\n<p>Tip: Type <span class=\"font-mono\">{{</span> to reference a shared variable</p>\n</div>\n",
            2,
            "to show a literal `{{`, write `{{ '{{' }}` or `@verbatim{{@endverbatim`",
        ),
        (
            "<div>\n<span class=@if($active) active @endif>Hi</span>\n</div>\n",
            2,
            "Blade block directive in an unquoted attribute value",
        ),
        (
            "@if ($inSidebar)\n@teleport('#sidebar')\n<div>\n@else\n<aside>\n@endif\n",
            4,
            "unexpected @else inside @teleport block (opened on line 2; expected @endteleport first)",
        ),
        (
            "<div>\n@foreach ($items as $item)\n@else\n@endforeach\n</div>\n",
            3,
            "unexpected @else inside @foreach block (opened on line 2; expected @endforeach first)",
        ),
        (
            "<div>\n<{{ $openTag }} class=\"row\">\nHello\n</{{ $closeTag }}>\n</div>\n",
            4,
            "unexpected end tag `</{{ $closeTag }}>`: `<{{ $openTag }}>` opened on line 2 is still open",
        ),
        (
            "<div>\n<x-slot:title>Title</x-slot>\n<script type=\"application/json\">{ @json($settings) }</script>\n</div>\n",
            3,
            "Blade syntax is in an unsupported JSON <script> context",
        ),
    ];
    let formatter = Formatter::new();
    for (source, line, message) in cases {
        let FormatResult::Skipped(reason) = formatter.format_with_outcome(source).unwrap() else {
            panic!("expected source to be skipped: {source:?}");
        };
        assert!(
            !reason.message.contains("bFmt_") && !reason.message.contains("blade-oxc-boundary"),
            "internal marker leaked into diagnostic: {reason}"
        );
        assert_eq!(reason.line, Some(line), "{source:?}: {reason}");
        assert!(reason.message.contains(message), "{source:?}: {reason}");
        assert_eq!(
            reason.to_string(),
            format!("line {line}: {}", reason.message)
        );
        assert_eq!(formatter.format(source).unwrap(), source);
    }
}
