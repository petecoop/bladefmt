use std::fs;
use std::process::Command;

#[test]
fn version_aliases_work_without_runtime_git_or_formatting_files() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("view.blade.php");
    let source = "<div   >hello</div>";
    fs::write(&path, source).unwrap();

    for arg in ["version", "-v", "--version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_bladefmt"))
            .current_dir(directory.path())
            .env_remove("PATH")
            .arg(arg)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("bladefmt ({})\n", env!("BLADEFMT_COMMIT"))
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
    }
}

#[test]
fn skip_messages_include_the_issue_and_line_without_changing_the_source() {
    use std::io::Write;
    use std::process::Stdio;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("view.blade.php");
    let source = "<p>hello</p>\n@endif\n";
    fs::write(&path, source).unwrap();
    for mode in ["--write", "--check", "--stdin-filepath"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_bladefmt"))
            .current_dir(directory.path())
            .args([mode, path.to_str().unwrap()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if mode == "--stdin-filepath" {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(source.as_bytes())
                .unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!(
                "{} skipped (line 2: unmatched or unsupported directive @endif)\n",
                path.display()
            )
        );
        if mode == "--stdin-filepath" {
            assert_eq!(output.stdout, source.as_bytes());
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
    }
}
