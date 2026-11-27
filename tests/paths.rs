use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const UNFORMATTED: &str = "<div   id='preview'>Hello</div>";
const FORMATTED: &str = "<div id=\"preview\">Hello</div>\n";
const CONFIG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/oxfmt.json");

fn write(root: &Path, name: &str, contents: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bladefmt"))
        .current_dir(root)
        .env_remove("PATH")
        .arg("--config")
        .arg(CONFIG)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn defaults_to_writing_blade_files_under_the_working_directory() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let selected = [
        "index.blade.php",
        "resources/views/show.blade.php",
        ".hidden.blade.php",
    ];
    let skipped = [
        "resources/views/plain.php",
        "sample.html",
        "generated/result.blade.php",
        "resources/views/local-ignore.blade.php",
        "fixtures/prettier-ignore.blade.php",
        "node_modules/package/example.blade.php",
        ".git/example.blade.php",
    ];
    for name in selected.iter().chain(&skipped) {
        write(root, name, UNFORMATTED);
    }
    write(root, ".gitignore", "generated/\n");
    write(
        root,
        "resources/views/.gitignore",
        "local-ignore.blade.php\n",
    );
    write(root, ".prettierignore", "fixtures/\n");

    let output = run(root, &[]);
    assert!(output.status.success(), "{output:?}");
    for name in selected {
        assert_eq!(
            fs::read_to_string(root.join(name)).unwrap(),
            FORMATTED,
            "{name}"
        );
    }
    for name in skipped {
        assert_eq!(
            fs::read_to_string(root.join(name)).unwrap(),
            UNFORMATTED,
            "{name}"
        );
    }

    // Git ignores govern discovery. An explicit file can still be formatted.
    let output = run(root, &["generated/result.blade.php"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(root.join("generated/result.blade.php")).unwrap(),
        FORMATTED
    );
}

#[test]
fn unions_files_directories_and_globs_with_global_exclusions() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let selected = [
        "views/view.blade.php",
        "views/[id].blade.php",
        "other/nested/glob.blade.php",
        "other/admin.blade.php",
    ];
    let skipped = [
        "fixtures/big.blade.php",
        "views/omit.blade.php",
        "other/not-included.blade.php",
    ];
    for name in selected.iter().chain(&skipped) {
        write(root, name, UNFORMATTED);
    }
    let targets = [
        "./views",
        "views/[id].blade.php",
        "fixtures/big.blade.php",
        "other/**/{glob,admin}.blade.php",
        "!**/fixtures/*.blade.php",
        "!views/omit.blade.php",
    ];
    let mut check = vec!["--check"];
    check.extend(targets);

    let output = run(root, &check);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let listed = String::from_utf8(output.stdout).unwrap();
    let mut expected = selected.to_vec();
    expected.sort_unstable();
    assert_eq!(listed.lines().collect::<Vec<_>>(), expected);
    for name in selected {
        assert_eq!(fs::read_to_string(root.join(name)).unwrap(), UNFORMATTED);
    }

    let output = run(root, &targets);
    assert!(output.status.success(), "{output:?}");
    for name in selected {
        assert_eq!(fs::read_to_string(root.join(name)).unwrap(), FORMATTED);
    }
    for name in skipped {
        assert_eq!(fs::read_to_string(root.join(name)).unwrap(), UNFORMATTED);
    }
    assert!(run(root, &check).status.success());
}

#[test]
fn exclusion_only_targets_start_from_the_working_directory() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write(root, "nested/include.blade.php", UNFORMATTED);
    write(root, "fixtures/exclude.blade.php", UNFORMATTED);

    let output = run(root, &["!fixtures/"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(root.join("nested/include.blade.php")).unwrap(),
        FORMATTED
    );
    assert_eq!(
        fs::read_to_string(root.join("fixtures/exclude.blade.php")).unwrap(),
        UNFORMATTED
    );
}

#[test]
fn reports_an_unmatched_or_invalid_glob() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let output = run(root, &["--check", "**/*.blade.php"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("No .blade.php files"));

    let output = run(root, &["--no-error-on-unmatched-pattern", "**/*.blade.php"]);
    assert!(output.status.success(), "{output:?}");

    let output = run(root, &["**/[bad.blade.php"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Invalid glob pattern"),
        "{output:?}"
    );
}

#[test]
fn formats_only_blade_syntax_in_envoy_and_boost_guideline_templates() {
    const TEXT: &str = "@task(\"deploy\")\n    cd   /var/www && git pull {{$branch}}\n<div   id='a'>x</div>\n@endtask\n";
    const BLADE_ONLY: &str = "@task('deploy')\n    cd   /var/www && git pull {{ $branch }}\n<div   id='a'>x</div>\n@endtask\n";
    const MARKDOWN: &str = "@task('deploy')\n    cd   /var/www && git pull {{ $branch }}\n<div id=\"a\">x</div>\n@endtask\n";
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let blade_only = [
        ("Envoy.blade.php", BLADE_ONLY),
        ("deploy/envoy.blade.php", BLADE_ONLY),
        ("resources/boost/guidelines/core.blade.php", MARKDOWN),
        (".ai/guidelines/team.blade.php", MARKDOWN),
    ];
    write(root, "index.blade.php", UNFORMATTED);
    for (name, _) in blade_only {
        write(root, name, TEXT);
    }

    let output = run(root, &[]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(root.join("index.blade.php")).unwrap(),
        FORMATTED
    );
    for (name, expected) in blade_only {
        assert_eq!(
            fs::read_to_string(root.join(name)).unwrap(),
            expected,
            "{name}"
        );
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_bladefmt"))
        .current_dir(root)
        .env_remove("PATH")
        .arg("--config")
        .arg(CONFIG)
        .args(["--stdin-filepath", "Envoy.blade.php"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write as _;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(TEXT.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), BLADE_ONLY);
    assert!(output.stderr.is_empty(), "{output:?}");
}
