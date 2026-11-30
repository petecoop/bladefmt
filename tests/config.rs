use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn bladefmt(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bladefmt"));
    command.current_dir(root).env_remove("PATH");
    command
}

fn format_stdin(root: &Path, path: &str, source: &str, args: &[&str]) -> String {
    let mut child = bladefmt(root)
        .args(args)
        .args(["--stdin-filepath", path])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(source.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn editorconfig_owns_template_layout_and_oxfmt_overrides_style_embedded_code() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let input = r#"<main id='demo' data-theme='dark'>
<script>const message="hello";</script>
<style>.demo{font-family:"example"}</style>
</main>"#;
    fs::create_dir(root.join("views")).unwrap();
    for name in ["views/show.blade.php", "views/skip.blade.php"] {
        fs::write(root.join(name), input).unwrap();
    }
    fs::write(
        root.join(".editorconfig"),
        "root = true\n[*.php]\nindent_size = 8\n[views/*.blade.php]\nindent_size = 2\n[views/skip.blade.php]\nindent_size = unset\n",
    )
    .unwrap();
    fs::write(
        root.join(".oxfmtrc.jsonc"),
        r#"{
          // Project settings apply to embedded JavaScript and CSS.
          "tabWidth": 12,
          "useTabs": true,
          "printWidth": 8,
          "endOfLine": "crlf",
          "insertFinalNewline": false,
          "wrapAttributes": "force-expand-multiline",
          "sortHtmlAttributes": "alphabetical",
          "singleQuote": true,
          "semi": false,
          "overrides": [
            {
              "files": ["views/*.blade.php"],
              "excludeFiles": ["views/skip.blade.php"],
              "options": { "singleAttributePerLine": true, "singleQuote": false },
            },
          ],
        }"#,
    )
    .unwrap();

    let output = bladefmt(root).arg("views").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(root.join("views/show.blade.php")).unwrap(),
        r#"<main id="demo" data-theme="dark">
  <script>
    const message = "hello"
  </script>
  <style>
    .demo {
      font-family: "example";
    }
  </style>
</main>
"#
    );
    assert_eq!(
        fs::read_to_string(root.join("views/skip.blade.php")).unwrap(),
        r#"<main id="demo" data-theme="dark">
    <script>
        const message = 'hello'
    </script>
    <style>
        .demo {
            font-family: 'example';
        }
    </style>
</main>
"#
    );
    let output = bladefmt(root).args(["--check", "views"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn discovers_mago_from_the_stdin_path_and_formats_nested_php() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("project")).unwrap();
    let path = "project/views/show.blade.php";
    let input = r#"<main>
<p>{{ new Widget }} {{ render('hello',true) }}</p>
@foreach([true,false] as $enabled)
<p>{{ $enabled }}</p>
@endforeach
@php
if(true){ echo 'hello'; }
@endphp
</main>"#;
    assert_eq!(
        format_stdin(root, path, input, &[]),
        r#"<main>
    <p>{{ new Widget }} {{ render('hello', true) }}</p>
    @foreach ([true, false] as $enabled)
        <p>{{ $enabled }}</p>
    @endforeach
    @php
        if (true) {
            echo 'hello';
        }
    @endphp
</main>
"#
    );
    fs::write(
        root.join("project/mago.toml"),
        r#"php-version = "8.3"

[source]
paths = ["src"]

[formatter]
single-quote = false
uppercase-literal-keyword = true
control-brace-style = "always-next-line"
inline-empty-control-braces = false
tab-width = 3
use-tabs = true
print-width = 8
end-of-line = "crlf"
"#,
    )
    .unwrap();

    let formatted = format_stdin(root, path, input, &[]);
    assert_eq!(
        formatted,
        r#"<main>
    <p>{{ new Widget() }} {{ render("hello", TRUE) }}</p>
    @foreach ([TRUE, FALSE] as $enabled)
        <p>{{ $enabled }}</p>
    @endforeach
    @php
        if (TRUE)
        {
            echo "hello";
        }
    @endphp
</main>
"#
    );
    assert_eq!(format_stdin(root, path, &formatted, &[]), formatted);
}

#[test]
fn nested_editorconfig_merges_rules_and_stops_at_root() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir_all(root.join("project/views")).unwrap();
    for (path, config) in [
        (".editorconfig", "[*]\ninsert_final_newline = false\n"),
        (
            "project/.editorconfig",
            "root = true\n[*.blade.php]\nindent_size = 3\nend_of_line = crlf\n",
        ),
        (
            "project/views/.editorconfig",
            "[tabbed.blade.php]\nindent_style = tab\nindent_size = tab\ntab_width = 6\n",
        ),
    ] {
        fs::write(root.join(path), config).unwrap();
    }
    fs::write(
        root.join("project/mago.toml"),
        "[formatter]\npreset = \"laravel-pint\"\n",
    )
    .unwrap();

    let input = "<main>\n@php\nif($ready){ log_it(); }\n@endphp\n<script>if(ready){ logIt(); }</script>\n</main>";
    for (path, indent) in [
        ("project/views/tabbed.blade.php", "\t"),
        ("project/views/spaced.blade.php", "   "),
    ] {
        let expected = [
            "<main>".to_owned(),
            format!("{indent}@php"),
            format!("{indent}{indent}if ($ready) {{"),
            format!("{indent}{indent}{indent}log_it();"),
            format!("{indent}{indent}}}"),
            format!("{indent}@endphp"),
            format!("{indent}<script>"),
            format!("{indent}{indent}if (ready) {{"),
            format!("{indent}{indent}{indent}logIt();"),
            format!("{indent}{indent}}}"),
            format!("{indent}</script>"),
            "</main>".to_owned(),
            String::new(),
        ]
        .join("\r\n");
        let formatted = format_stdin(root, path, input, &[]);
        assert_eq!(formatted, expected);
        assert_eq!(format_stdin(root, path, &formatted, &[]), formatted);
    }
}

#[test]
fn explicit_oxfmt_config_only_changes_embedded_oxc_options() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(
        root.join(".oxfmtrc.json"),
        r#"{"singleQuote":true,"semi":false}"#,
    )
    .unwrap();
    fs::write(
        root.join("mago.toml"),
        "[formatter]\npreset = \"drupal\"\nsingle-quote = false\n",
    )
    .unwrap();
    fs::write(
        root.join("explicit.json"),
        r#"{"noSingleQuote":false,"phpVersion":"8.2","tabWidth":8}"#,
    )
    .unwrap();
    let input = r#"<script>const message="hello";</script>
<p>{{ render('hello',true) }}</p>"#;
    let path = "view.blade.php";

    assert_eq!(
        format_stdin(root, path, input, &[]),
        "<script>\n    const message = 'hello'\n</script>\n<p>{{ render(\"hello\", TRUE) }}</p>\n"
    );
    let args = ["--config", "explicit.json"];
    let formatted = format_stdin(root, path, input, &args);
    assert_eq!(
        formatted,
        "<script>\n    const message = \"hello\";\n</script>\n<p>{{ render(\"hello\", TRUE) }}</p>\n"
    );
    assert_eq!(format_stdin(root, path, &formatted, &args), formatted);
}

#[test]
fn tailwind_class_sorting_uses_the_template_default() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let path = "view.blade.php";
    let input = "<div class=\"text-white px-4 block\"></div>\n";
    let sorted = "<div class=\"block px-4 text-white\"></div>\n";
    assert_eq!(format_stdin(root, path, input, &[]), sorted);
    assert_eq!(format_stdin(root, path, sorted, &[]), sorted);

    fs::write(root.join(".oxfmtrc.json"), "{}").unwrap();
    fs::write(root.join(path), input).unwrap();
    let output = bladefmt(root).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read_to_string(root.join(path)).unwrap(), sorted);

    fs::write(
        root.join(".oxfmtrc.json"),
        r#"{"sortTailwindcssClasses":false}"#,
    )
    .unwrap();
    assert_eq!(format_stdin(root, path, input, &[]), sorted);
}

#[test]
fn default_sorting_discovers_static_tailwind_settings_and_handles_dynamic_configs() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let path = "views/view.blade.php";
    let config = root.join("tailwind.config.mjs");
    fs::write(&config, r#"export default { prefix: "tw-" };"#).unwrap();
    assert_eq!(
        format_stdin(
            root,
            path,
            r#"<div class="tw-text-white tw-px-4 tw-block"></div>"#,
            &[]
        ),
        "<div class=\"tw-block tw-px-4 tw-text-white\"></div>\n"
    );

    fs::write(&config, r#"export default defineConfig({});"#).unwrap();
    assert_eq!(
        format_stdin(
            root,
            path,
            r#"<div class="text-white px-4 block"></div>"#,
            &[]
        ),
        "<div class=\"block px-4 text-white\"></div>\n"
    );
}

#[test]
fn malformed_mago_config_reports_its_path_and_leaves_the_template_untouched() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let input = "<p>{{ render('hello',true) }}</p>";
    fs::write(root.join("view.blade.php"), input).unwrap();
    fs::write(root.join("mago.toml"), "[formatter]\nsingle-quote = 42").unwrap();
    let output = bladefmt(root).arg("view.blade.php").output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.contains("mago.toml") && error.contains("expected a boolean"),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(root.join("view.blade.php")).unwrap(),
        input
    );
}

#[test]
fn one_run_resolves_the_nearest_config_for_each_directory() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let input = r#"<div class="tw-text-white tw-px-4 tw-block"></div>"#;
    let views = [
        "prefixed/deep/view.blade.php",
        "prefixed/view.blade.php",
        "plain/deep/view.blade.php",
        "plain/view.blade.php",
    ];
    for view in views {
        fs::create_dir_all(root.join(view).parent().unwrap()).unwrap();
        fs::write(root.join(view), input).unwrap();
    }
    fs::write(
        root.join("prefixed/tailwind.config.mjs"),
        r#"export default { prefix: "tw-" };"#,
    )
    .unwrap();

    let output = bladefmt(root).args(["--threads", "1"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    for view in views {
        let expected = if view.starts_with("prefixed/") {
            "<div class=\"tw-block tw-px-4 tw-text-white\"></div>\n"
        } else {
            "<div class=\"tw-text-white tw-px-4 tw-block\"></div>\n"
        };
        assert_eq!(
            fs::read_to_string(root.join(view)).unwrap(),
            expected,
            "{view}"
        );
    }
}
