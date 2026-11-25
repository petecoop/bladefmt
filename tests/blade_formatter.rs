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
    let mut config = json!({
        "tabWidth": 4,
        "printWidth": 120,
        "endOfLine": "lf",
        "sortTailwindcssClasses": false,
    });
    let mut unmapped = Vec::new();

    for (option, value) in options.as_object().expect("upstream options object") {
        match option.as_str() {
            "expectPreserved" => assert!(preservation.is_some(), "expected a preservation reason"),
            "indentSize" => config["tabWidth"] = value.clone(),
            "wrapLineLength" => config["printWidth"] = value.clone(),
            "useTabs"
            | "embeddedLanguageFormatting"
            | "semi"
            | "singleAttributePerLine"
            | "singleQuote"
            | "phpVersion"
            | "noSingleQuote"
            | "noTrailingCommaPhp"
            | "noPhpSyntaxCheck"
            | "noMultipleEmptyLines"
            | "sortTailwindcssClasses"
            | "tailwindcssConfig"
            | "componentPrefix"
            | "sortHtmlAttributes"
            | "customHtmlAttributesOrder" => {
                config[option] = value.clone();
            }
            "wrapAttributes"
                if matches!(
                    value.as_str(),
                    Some("force-expand-multiline" | "aligned-multiple" | "force-aligned")
                ) =>
            {
                config[option] = value.clone();
            }
            "wrapAttributesMinAttrs"
                if matches!(
                    options["wrapAttributes"].as_str(),
                    Some("force-expand-multiline" | "aligned-multiple" | "force-aligned")
                ) =>
            {
                config[option] = value.clone();
            }
            "endOfLine" => config["endOfLine"] = json!(value.as_str().unwrap().to_lowercase()),
            "tailwindcssConfigPath" => {
                config[option] = json!(Path::new(FIXTURES).join(value.as_str().unwrap()));
            }
            // These settings select the native Oxfmt layout with no extra separators.
            "indentInnerHtml" if value == true => {}
            "extraLiners" if value.as_array().is_some_and(Vec::is_empty) => {}
            _ => unmapped.push(option.as_str()),
        }
    }

    let project = tempfile::tempdir().expect("create fixture project");
    let config_path = project.path().join(".oxfmtrc.json");
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).expect("write test config");
    let mago_path = directory.join(format!("{name}.mago.toml"));
    match fs::copy(&mago_path, project.path().join("mago.toml")) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("could not copy {}: {error}", mago_path.display()),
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
