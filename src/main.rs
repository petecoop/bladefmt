mod engine;
mod format;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use engine::Engine;
use format::{FormatResult, format};

const HELP: &str = "\
Usage: bladefmt [--check | --write] [--config PATH] FILE.blade.php
       bladefmt [--config PATH] --stdin-filepath FILE.blade.php

Print formatted content to stdout by default. Use --check to exit 1 if formatting
would change the file, or --write to update it. Unsupported templates are reported
as skipped.";

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Print,
    Check,
    Write,
}

struct Options {
    mode: Mode,
    path: PathBuf,
    stdin: bool,
    config: Option<PathBuf>,
}

fn parse_args(mut args: impl Iterator<Item = OsString>) -> Result<Option<Options>, String> {
    let mut mode = Mode::Print;
    let mut path = None;
    let mut stdin = false;
    let mut config = None;

    while let Some(arg) = args.next() {
        let value = |args: &mut dyn Iterator<Item = OsString>| {
            args.next()
                .map(PathBuf::from)
                .ok_or_else(|| format!("missing value for {}", arg.to_string_lossy()))
        };
        match arg.to_str() {
            Some("-h" | "--help") => return Ok(None),
            Some("--check" | "--write") if mode == Mode::Print => {
                mode = if arg == "--check" {
                    Mode::Check
                } else {
                    Mode::Write
                };
            }
            Some("--check" | "--write") => return Err("choose either --check or --write".into()),
            Some("--config") => config = Some(value(&mut args)?),
            Some("--stdin-filepath") if path.is_none() => {
                stdin = true;
                path = Some(value(&mut args)?);
            }
            _ if arg.to_string_lossy().starts_with('-') => {
                return Err(format!("unexpected argument {}", arg.to_string_lossy()));
            }
            _ if path.is_none() => path = Some(arg.into()),
            _ => return Err("provide one .blade.php file at a time".into()),
        }
    }

    let path = path.ok_or("provide a .blade.php file")?;
    if !path
        .file_name()
        .is_some_and(|name| name.to_string_lossy().ends_with(".blade.php"))
    {
        return Err("expected a .blade.php path".into());
    }
    if stdin && mode != Mode::Print {
        return Err("--stdin-filepath requires stdout mode".into());
    }
    Ok(Some(Options {
        mode,
        path,
        stdin,
        config,
    }))
}

fn run(options: Options) -> io::Result<ExitCode> {
    let source = if options.stdin {
        let mut source = String::new();
        io::stdin().read_to_string(&mut source)?;
        source
    } else {
        fs::read_to_string(&options.path)?
    };

    let engine = Engine::load(&options.path, options.config.as_deref())?;
    let output = match format(&source, &engine)? {
        FormatResult::Formatted(output) => output,
        FormatResult::Skipped(reason) => {
            eprintln!("{} skipped ({reason})", options.path.display());
            source.clone()
        }
    };
    let changed = output != source;
    match options.mode {
        Mode::Print => io::stdout().lock().write_all(output.as_bytes())?,
        Mode::Write if changed => fs::write(&options.path, output)?,
        Mode::Check if changed => return Ok(ExitCode::from(1)),
        _ => {}
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let result = match parse_args(env::args_os().skip(1)) {
        Ok(Some(options)) => run(options).map_err(|error| error.to_string()),
        Ok(None) => {
            println!("{HELP}");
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
