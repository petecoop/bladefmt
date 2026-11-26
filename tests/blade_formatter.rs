use serde_json::{Value, json};
use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, Output};

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/blade_formatter"
);

fn format_fixture(source: &Path, config: &Path) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_bladefmt"))
        .env_remove("PATH")
        .current_dir(config.parent().unwrap())
        .arg("--config")
        .arg(config)
        .args(["--stdin-filepath", "view.blade.php"])
        .stdin(File::open(source).unwrap())
        .output()
        .expect("run bladefmt");

    assert!(
        output.status.success(),
        "{}: {}\n{}",
        source.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

fn assert_output(actual: &[u8], expected: &[u8], pass: &str) {
    if actual == expected {
        return;
    }

    let line = actual
        .split_inclusive(|byte| *byte == b'\n')
        .zip(expected.split_inclusive(|byte| *byte == b'\n'))
        .take_while(|(actual, expected)| actual == expected)
        .count();
    let display_line = |bytes: &[u8]| {
        let mut lines = bytes.split_inclusive(|byte| *byte == b'\n');
        match lines.nth(line) {
            Some(bytes) => {
                let end = bytes.len().min(200);
                let preview = format!("{:?}", String::from_utf8_lossy(&bytes[..end]));
                if end < bytes.len() {
                    format!("{preview}… ({} bytes in line)", bytes.len())
                } else {
                    preview
                }
            }
            None => "<end of file>".to_owned(),
        }
    };

    panic!(
        "{pass} differs at line {}\nexpected: {}\n  actual: {}",
        line + 1,
        display_line(expected),
        display_line(actual),
    );
}

fn assert_diagnostics(output: &Output, preservation: Option<&str>, pass: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    if let Some(reason) = preservation {
        assert!(
            stderr.contains("skipped"),
            "{pass}: expected formatter to preserve ambiguous input ({reason})\n{stderr}"
        );
    } else {
        assert!(
            stderr.is_empty(),
            "{pass}: unexpected diagnostics\n{stderr}"
        );
    }
}

fn check_fixture(group: &str, name: &str, options: &str) {
    let directory = Path::new(FIXTURES).join(group);
    let input_path = directory.join(format!("{name}.input.blade"));
    let expected_path = directory.join(format!("{name}.expected.blade"));
    let expected = fs::read(&expected_path)
        .unwrap_or_else(|error| panic!("could not read {}: {error}", expected_path.display()));

    let options: Value = serde_json::from_str(options).expect("parse upstream options");
    let preservation = options["expectPreserved"].as_str();
    let project = tempfile::tempdir().expect("create fixture project");
    let root = project.path();
    let mut config = json!({});
    let mut php = String::new();
    let mut unmapped = Vec::new();

    for (option, value) in options.as_object().expect("upstream options object") {
        match option.as_str() {
            "expectPreserved" => assert!(preservation.is_some(), "expected a preservation reason"),
            "indentSize" | "wrapLineLength" | "useTabs" | "endOfLine" | "phpVersion" => {}
            "embeddedLanguageFormatting" | "semi" | "singleAttributePerLine" | "singleQuote" => {
                config[option] = value.clone();
            }
            "noSingleQuote" => {
                php.push_str(&format!("single-quote = {}\n", !value.as_bool().unwrap()));
            }
            "noTrailingCommaPhp" => {
                php.push_str(&format!("trailing-comma = {}\n", !value.as_bool().unwrap()));
            }
            "tailwindcssConfigPath" => {
                fs::copy(
                    Path::new(FIXTURES).join(value.as_str().unwrap()),
                    root.join("tailwind.config.js"),
                )
                .unwrap();
            }
            "tailwindcssConfig" => {
                fs::write(root.join("tailwind.config.json"), value.to_string()).unwrap();
            }
            // These upstream options use bladefmt's fixed template defaults.
            "noPhpSyntaxCheck"
            | "componentPrefix"
            | "wrapAttributes"
            | "wrapAttributesMinAttrs"
            | "sortHtmlAttributes"
            | "customHtmlAttributesOrder"
            | "noMultipleEmptyLines"
            | "sortTailwindcssClasses"
            | "indentInnerHtml"
            | "extraLiners" => {}
            _ => unmapped.push(option.as_str()),
        }
    }

    let style = if options["useTabs"] == true {
        "tab"
    } else {
        "space"
    };
    let width = options["indentSize"].as_u64().unwrap_or(4);
    let line_width = options["wrapLineLength"].as_u64().unwrap_or(120);
    let ending = options["endOfLine"].as_str().unwrap_or("lf").to_lowercase();
    fs::write(root.join(".editorconfig"), format!(
        "root = true\n[*.blade.php]\nindent_style = {style}\nindent_size = {width}\nmax_line_length = {line_width}\nend_of_line = {ending}\n"
    )).unwrap();
    let config_path = root.join(".oxfmtrc.json");
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).expect("write test config");
    let mago_path = directory.join(format!("{name}.mago.toml"));
    let preset = match fs::read_to_string(&mago_path) {
        Ok(preset) => preset,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => panic!("could not read {}: {error}", mago_path.display()),
    };
    let mut mago = String::new();
    if let Some(version) = options["phpVersion"].as_str() {
        mago.push_str(&format!("php-version = {version:?}\n"));
    }
    mago.push_str(&preset);
    if !php.is_empty() {
        if preset.is_empty() {
            mago.push_str("[formatter]\n");
        }
        mago.push_str(&php);
    }
    if !mago.is_empty() {
        fs::write(root.join("mago.toml"), mago).unwrap();
    }

    let actual = format_fixture(&input_path, &config_path);
    let unmapped = unmapped.join(", ");
    if !unmapped.is_empty() {
        eprintln!("Upstream options without a bladefmt mapping: {unmapped}");
    }
    if let Some(reason) = preservation {
        let source = fs::read(&input_path).unwrap();
        assert_output(&expected, &source, reason);
    }
    assert_output(&actual.stdout, &expected, "formatted output");
    assert_diagnostics(&actual, preservation, "first pass");

    // Feed the expected output back through bladefmt to check idempotence.
    let second_pass = format_fixture(&expected_path, &config_path);
    assert_output(&second_pass.stdout, &expected, "idempotence check");
    assert_diagnostics(&second_pass, preservation, "second pass");
    assert!(
        unmapped.is_empty(),
        "output matched; these upstream options still need a bladefmt mapping: {unmapped}",
    );
}

macro_rules! fixture_cases {
    (@options) => { "{}" };
    (@options $options:literal) => { $options };
    ($($group:ident { $(($case:ident $(, $options:literal)?),)* })*) => {
        $(
            mod $group {
                $(
                    #[test]
                    fn $case() {
                        super::check_fixture(
                            stringify!($group),
                            stringify!($case),
                            fixture_cases!(@options $($options)?),
                        );
                    }
                )*
            }
        )*
    };
}

include!("fixtures/blade_formatter/cases.rs");
