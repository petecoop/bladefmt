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
            "        @if($someValue)\n            <p>test</p>\n",
            "        @else\n            <div><p>test</p></div>\n        @endif\n",
            "        <footer>after the conditional</footer>\n",
            "    </body>\n</html>\n",
        ),
    );
    assert_eq!(successfully_formatted(blade_output(&formatted)), formatted);
}

#[test]
fn mixed_script_component_and_cross_branch_markup_are_preserved() {
    for source in [
        "<script>\n  const settings = @js($settings);\n   console.log(settings);\n</script>\n",
        "<x-badge :$count class='pill' />\n",
        "@if ($enabled)\n<section>\n@else\n<article>\n@endif\n",
        "@if ($enabled)\n<div>\n@else\n<p>Empty</p>\n@endif\n",
        "@if ($enabled)\n@if ($nested)\n<div>Nested</div>\n@endif\n@endif\n",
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
