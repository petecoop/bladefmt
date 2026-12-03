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
            format!("bladefmt {}\n", env!("BLADEFMT_VERSION"))
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
    }
}

#[test]
fn self_update_refuses_copies_not_installed_by_the_installer_script() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_bladefmt"))
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("LOCALAPPDATA", home.path())
        .arg("--self-update")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("installer script"),
        "{output:?}"
    );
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
        let stderr = String::from_utf8(output.stderr).unwrap();
        let diagnostic = format!(
            "{} skipped (line 2: unmatched or unsupported directive @endif)\n",
            path.display()
        );
        if mode == "--stdin-filepath" {
            assert_eq!(stderr, diagnostic);
            assert_eq!(output.stdout, source.as_bytes());
        } else {
            assert!(stderr.starts_with(&diagnostic), "{stderr}");
            assert_summary(stderr.strip_prefix(&diagnostic).unwrap(), 1, Some(1));
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
    }
}

fn assert_summary(summary: &str, files: usize, threads: Option<usize>) {
    let rest = summary.strip_prefix("Finished in ").unwrap();
    let (elapsed, rest) = rest.split_once("ms on ").unwrap();
    elapsed.parse::<u128>().unwrap();
    let noun = if files == 1 { "file" } else { "files" };
    let (selection, workers) = rest.split_once(" using ").unwrap();
    assert_eq!(selection, format!("{files} {noun}"));
    let (count, unit) = workers.split_once(' ').unwrap();
    let count: usize = count.parse().unwrap();
    assert!((1..=files).contains(&count), "{summary}");
    if let Some(threads) = threads {
        assert_eq!(count, threads, "{summary}");
    }
    let unit_noun = if count == 1 { "thread" } else { "threads" };
    assert_eq!(unit, format!("{unit_noun}.\n"));
}

#[test]
fn file_runs_report_elapsed_time_and_selected_file_count() {
    let directory = tempfile::tempdir().unwrap();
    for name in ["one.blade.php", "two.blade.php"] {
        fs::write(directory.path().join(name), "<p>hello</p>\n").unwrap();
    }

    for mode in ["--write", "--check"] {
        let output = Command::new(env!("CARGO_BIN_EXE_bladefmt"))
            .current_dir(directory.path())
            .arg(mode)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_summary(&String::from_utf8(output.stderr).unwrap(), 2, None);
    }
}

#[test]
fn check_reports_summary_without_changing_its_file_list_or_exit_code() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("view.blade.php"), "<p   >hello</p>").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_bladefmt"))
        .current_dir(directory.path())
        .arg("--check")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"view.blade.php\n");
    assert_summary(&String::from_utf8(output.stderr).unwrap(), 1, Some(1));
}

#[test]
fn thread_counts_from_the_flag_or_environment_format_every_file() {
    let directory = tempfile::tempdir().unwrap();
    let names: Vec<String> = (0..8)
        .map(|index| format!("view{index}.blade.php"))
        .collect();
    for name in &names {
        fs::write(directory.path().join(name), "<p   >hello</p>").unwrap();
    }

    for (args, env_threads, expected_threads) in [
        (vec!["--check", "--threads", "4"], None, 4),
        (vec!["--check", "--threads=1"], Some("abc"), 1),
        (vec!["--check"], Some("3"), 3),
        (vec!["--check", "--threads", "64"], None, names.len()),
        (vec!["--check", "--threads", "0"], Some("3"), 0),
        (vec!["--check"], Some("0"), 0),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bladefmt"));
        command.current_dir(directory.path()).args(&args);
        if let Some(threads) = env_threads {
            command.env("BLADEFMT_THREADS", threads);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let listed = String::from_utf8(output.stdout).unwrap();
        assert_eq!(listed.lines().collect::<Vec<_>>(), names, "{args:?}");
        assert_summary(
            &String::from_utf8(output.stderr).unwrap(),
            names.len(),
            (expected_threads > 0).then_some(expected_threads),
        );
    }
}

#[test]
fn invalid_thread_counts_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    for (args, env_threads) in [
        (vec!["--threads", "-1"], None),
        (vec!["--threads=many"], None),
        (vec!["--threads"], None),
        (vec![], Some("two")),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bladefmt"));
        command.current_dir(directory.path()).args(&args);
        if let Some(threads) = env_threads {
            command.env("BLADEFMT_THREADS", threads);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?} {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("--threads") || stderr.contains("BLADEFMT_THREADS"),
            "{stderr}"
        );
    }
}

fn run_boost(directory: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_bladefmt"))
        .current_dir(directory)
        .arg("--boost")
        .output()
        .unwrap()
}

#[test]
fn boost_writes_guideline_only_in_projects_requiring_laravel_boost() {
    let directory = tempfile::tempdir().unwrap();
    let guideline = directory.path().join(".ai/guidelines/bladefmt.md");

    let output = run_boost(directory.path());
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("composer.json"));

    fs::write(
        directory.path().join("composer.json"),
        r#"{"require": {"laravel/framework": "^12.0"}}"#,
    )
    .unwrap();
    let output = run_boost(directory.path());
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("laravel/boost"));
    assert!(!guideline.exists());

    fs::write(
        directory.path().join("composer.json"),
        r#"{"require": {"laravel/framework": "^12.0"}, "require-dev": {"laravel/boost": "^1.0"}}"#,
    )
    .unwrap();
    let output = run_boost(directory.path());
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("Created"));
    let contents = fs::read_to_string(&guideline).unwrap();
    assert!(contents.contains("bladefmt --check"));
    assert!(contents.contains("bladefmt-ignore-start"));

    let output = run_boost(directory.path());
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("already up to date"));

    fs::write(&guideline, "stale").unwrap();
    let output = run_boost(directory.path());
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("Updated"));
    assert_eq!(fs::read_to_string(&guideline).unwrap(), contents);
}

#[test]
fn subcommand_help_describes_the_command_without_running_it() {
    let directory = tempfile::tempdir().unwrap();
    for (command, usage) in [
        ("--boost", "Usage: bladefmt --boost"),
        ("--self-update", "Usage: bladefmt --self-update [VERSION]"),
    ] {
        for flag in ["-h", "--help"] {
            let output = Command::new(env!("CARGO_BIN_EXE_bladefmt"))
                .current_dir(directory.path())
                .args([command, flag])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stdout).starts_with(usage),
                "{output:?}"
            );
        }
    }
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
}

#[test]
fn command_flags_leave_directories_with_the_same_names_formattable() {
    let directory = tempfile::tempdir().unwrap();
    for name in ["boost", "self-update"] {
        let folder = directory.path().join(name);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("view.blade.php"), "<div   >hello</div>").unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_bladefmt"))
            .current_dir(directory.path())
            .args(["--check", name])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{name}/view.blade.php\n")
        );
    }
}

#[test]
fn command_flags_must_come_first() {
    let output = Command::new(env!("CARGO_BIN_EXE_bladefmt"))
        .args(["--check", "--boost"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).starts_with("--boost must be the first argument"),
        "{output:?}"
    );
}
