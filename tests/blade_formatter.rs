use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::Command;

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/blade_formatter"
);

fn format_fixture(source: &Path, config: &Path) -> Vec<u8> {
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
    output.stdout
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
    let oxfmt_path = directory.join(format!("{name}.oxfmt.expected.blade"));
    let (expected_path, expected, reference) = match fs::read(&oxfmt_path) {
        Ok(expected) => (oxfmt_path, expected, "Oxfmt reference"),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let path = directory.join(format!("{name}.expected.blade"));
            let expected = fs::read(&path).unwrap();
            (path, expected, "upstream reference")
        }
        Err(error) => panic!("could not read {}: {error}", oxfmt_path.display()),
    };

    let options: Value = serde_json::from_str(options).expect("parse upstream options");
    let mut config = json!({"tabWidth": 4, "printWidth": 120, "endOfLine": "lf"});
    let mut unmapped = Vec::new();

    for (option, value) in options.as_object().expect("upstream options object") {
        match option.as_str() {
            "indentSize" => config["tabWidth"] = value.clone(),
            "wrapLineLength" => config["printWidth"] = value.clone(),
            "useTabs"
            | "phpVersion"
            | "noSingleQuote"
            | "noTrailingCommaPhp"
            | "noPhpSyntaxCheck"
            | "componentPrefix"
            | "sortHtmlAttributes"
            | "customHtmlAttributesOrder" => {
                config[option] = value.clone();
            }
            "wrapAttributes" if value == "force-expand-multiline" => {
                config[option] = value.clone();
            }
            "wrapAttributesMinAttrs" if options["wrapAttributes"] == "force-expand-multiline" => {
                config[option] = value.clone();
            }
            "endOfLine" => config["endOfLine"] = json!(value.as_str().unwrap().to_lowercase()),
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
    assert_output(&actual, &expected, reference);

    // Feed the matched reference back through bladefmt to check idempotence.
    let second_pass = format_fixture(&expected_path, config_file.path());
    assert_output(&second_pass, &expected, "idempotence check");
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
