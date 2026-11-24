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
