use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::{Command, Output};

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/blade_formatter"
);

fn format_fixture(source: &Path, config: &Path) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_bladefmt"))
        .env_remove("PATH")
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

fn check_fixture(group: &str, name: &str, options: &str) {
    let directory = Path::new(FIXTURES).join(group);
    let input_path = directory.join(format!("{name}.input.blade"));
    let (expected_path, expected, reference) = [
        (".bladefmt", "Blade preservation reference"),
        (".oxfmt", "Oxfmt reference"),
        (".mago", "Mago reference"),
        ("", "upstream reference"),
    ]
    .into_iter()
    .find_map(|(suffix, reference)| {
        let path = directory.join(format!("{name}{suffix}.expected.blade"));
        match fs::read(&path) {
            Ok(expected) => Some((path, expected, reference)),
            Err(error) if !suffix.is_empty() && error.kind() == ErrorKind::NotFound => None,
            Err(error) => panic!("could not read {}: {error}", path.display()),
        }
    })
    .expect("upstream fixture reference");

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

    let mut config_file = tempfile::NamedTempFile::new().expect("create test config");
    serde_json::to_writer(&mut config_file, &config).expect("serialize test config");
    config_file.flush().expect("flush test config");

    let actual = format_fixture(&input_path, config_file.path());
    let unmapped = unmapped.join(", ");
    if !unmapped.is_empty() {
        eprintln!("Upstream options without a bladefmt mapping: {unmapped}");
    }
    let (expected_path, expected) = if let Some(reason) = preservation {
        assert!(
            String::from_utf8_lossy(&actual.stderr).contains("skipped"),
            "expected formatter to preserve ambiguous input ({reason})"
        );
        let source = fs::read(&input_path).unwrap();
        assert_output(&actual.stdout, &source, reason);
        (input_path, source)
    } else {
        assert_output(&actual.stdout, &expected, reference);
        (expected_path, expected)
    };

    // Feed the matched reference back through bladefmt to check idempotence.
    let second_pass = format_fixture(&expected_path, config_file.path());
    assert_output(&second_pass.stdout, &expected, "idempotence check");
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
