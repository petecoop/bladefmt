mod paths;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use bladefmt::{FormatResult, Formatter};

const HELP: &str = "\
Usage: bladefmt [--check | --write] [--config PATH] [PATH]...
       bladefmt [--config PATH] --stdin-filepath FILE.blade.php
       bladefmt version | -v | --version

PATH accepts files, directories, and quoted globs. Prefix an exclusion with
'!', for example '!**/fixtures/*.blade.php'. With no positive paths, search
the current directory recursively for .blade.php files.

Write changes in place by default. Use --check to list files that would change
and exit 1, or --stdin-filepath to format a buffer to stdout. Use
--no-error-on-unmatched-pattern to allow an empty file selection.";

#[derive(Clone, Copy)]
enum Mode {
    Write,
    Check,
}

struct Options {
    mode: Mode,
    targets: Vec<PathBuf>,
    stdin_path: Option<PathBuf>,
    config: Option<PathBuf>,
    allow_empty: bool,
}

enum Command {
    Format(Options),
    Help,
    Version,
}

fn parse_args(mut args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let mut mode = None;
    let mut targets = Vec::new();
    let mut stdin_path = None;
    let mut config = None;
    let mut allow_empty = false;

    while let Some(arg) = args.next() {
        let value = |args: &mut dyn Iterator<Item = OsString>| {
            args.next()
                .map(PathBuf::from)
                .ok_or_else(|| format!("missing value for {}", arg.to_string_lossy()))
        };
        match arg.to_str() {
            Some("-h" | "--help") => return Ok(Command::Help),
            Some("version" | "-v" | "--version") => return Ok(Command::Version),
            Some("--check" | "--write") if mode.is_none() => {
                mode = Some(if arg == "--check" {
                    Mode::Check
                } else {
                    Mode::Write
                });
            }
            Some("--check" | "--write") => return Err("choose either --check or --write".into()),
            Some("-c" | "--config") => config = Some(value(&mut args)?),
            Some("--stdin-filepath") if stdin_path.is_none() => {
                stdin_path = Some(value(&mut args)?)
            }
            Some("--no-error-on-unmatched-pattern") => allow_empty = true,
            Some("--") => {
                targets.extend(args.map(PathBuf::from));
                break;
            }
            Some(flag) if flag.starts_with("--config=") => {
                config = Some(PathBuf::from(&flag["--config=".len()..]));
            }
            Some(flag) if flag.starts_with("--stdin-filepath=") && stdin_path.is_none() => {
                stdin_path = Some(PathBuf::from(&flag["--stdin-filepath=".len()..]));
            }
            _ if arg.to_string_lossy().starts_with('-') => {
                return Err(format!("unexpected argument {}", arg.to_string_lossy()));
            }
            _ => targets.push(arg.into()),
        }
    }

    if let Some(path) = &stdin_path {
        if !targets.is_empty() || mode.is_some() || allow_empty {
            return Err(
                "--stdin-filepath cannot be combined with file targets or file modes".into(),
            );
        }
        if !paths::is_blade(path) {
            return Err("--stdin-filepath expects a .blade.php path".into());
        }
    }
    Ok(Command::Format(Options {
        mode: mode.unwrap_or(Mode::Write),
        targets,
        stdin_path,
        config,
        allow_empty,
    }))
}

fn format_source(source: &str, path: &Path, config: Option<&Path>) -> io::Result<Option<String>> {
    let formatter = Formatter::from_path(path, config)?;
    match formatter.format_with_outcome(source)? {
        FormatResult::Formatted(output) => Ok(Some(output)),
        FormatResult::Skipped(reason) => {
            eprintln!("{} skipped ({reason})", path.display());
            Ok(None)
        }
    }
}

fn run(options: Options) -> io::Result<ExitCode> {
    let started = Instant::now();
    let config = options.config.as_deref();
    if let Some(path) = options.stdin_path {
        let mut source = String::new();
        io::stdin().read_to_string(&mut source)?;
        let formatted = format_source(&source, &path, config)?;
        io::stdout()
            .lock()
            .write_all(formatted.as_deref().unwrap_or(&source).as_bytes())?;
        return Ok(ExitCode::SUCCESS);
    }

    let cwd = env::current_dir()?;
    let files = paths::discover(&cwd, &options.targets)?;
    if files.is_empty() && !options.allow_empty {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No .blade.php files matched the given paths.",
        ));
    }

    let file_count = files.len();
    let mut changed = false;
    let mut failed = false;
    for path in files {
        let display_path = path.strip_prefix(&cwd).unwrap_or(&path);
        match format_file(&path, config, options.mode) {
            Ok(true) if matches!(options.mode, Mode::Check) => {
                println!("{}", display_path.display());
                changed = true;
            }
            Ok(_) => {}
            Err(error) => {
                eprintln!("{}: {error}", display_path.display());
                failed = true;
            }
        }
    }
    eprintln!(
        "Finished in {}ms on {file_count} {}.",
        started.elapsed().as_millis(),
        if file_count == 1 { "file" } else { "files" },
    );
    Ok(ExitCode::from(if failed {
        2
    } else if changed {
        1
    } else {
        0
    }))
}

fn format_file(path: &Path, config: Option<&Path>, mode: Mode) -> io::Result<bool> {
    let source = fs::read_to_string(path)?;
    let Some(output) = format_source(&source, path, config)? else {
        return Ok(false);
    };
    let changed = source != output;
    if changed && matches!(mode, Mode::Write) {
        fs::write(path, output)?;
    }
    Ok(changed)
}

fn main() -> ExitCode {
    let result = match parse_args(env::args_os().skip(1)) {
        Ok(Command::Format(options)) => run(options).map_err(|error| error.to_string()),
        Ok(Command::Help) => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("bladefmt ({})", env!("BLADEFMT_COMMIT"));
            return ExitCode::SUCCESS;
        }
        Err(error) => Err(format!("{error}\n\n{HELP}")),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}
