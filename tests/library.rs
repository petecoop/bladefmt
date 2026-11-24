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
        project.path().join(".oxfmtrc.json"),
        r#"{"tabWidth": 6, "insertFinalNewline": false}"#,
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
