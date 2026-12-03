use std::fs;
use std::io;
use std::path::Path;
use std::process::ExitCode;

const GUIDELINE_PATH: &str = ".ai/guidelines/bladefmt.md";
const BOOST_PACKAGE: &str = "laravel/boost";

const GUIDELINE: &str = r#"### Formatting Blade Files

Use bladefmt for formatting `.blade.php` files. It formats embedded PHP using the `mago.toml` settings and embedded JavaScript/CSS using the `.oxfmtrc.json` settings.

```bash
# Format all Blade files
bladefmt

# Check formatting without writing changes
bladefmt --check

# Format only specific files or directories
bladefmt resources/views/welcome.blade.php
bladefmt resources/views/components resources/views/layouts
```

To skip formatting part of a Blade file, wrap it in `{{-- bladefmt-ignore-start --}}` and `{{-- bladefmt-ignore-end --}}`.
"#;

pub fn run(project_root: &Path) -> Result<ExitCode, String> {
    require_boost(project_root)?;
    let path = project_root.join(GUIDELINE_PATH);
    let previous = fs::read_to_string(&path).ok();
    if previous.as_deref() == Some(GUIDELINE) {
        println!("{GUIDELINE_PATH} is already up to date.");
        return Ok(ExitCode::SUCCESS);
    }
    write_guideline(&path).map_err(|error| format!("could not write {GUIDELINE_PATH}: {error}"))?;
    let action = if previous.is_some() {
        "Updated"
    } else {
        "Created"
    };
    println!("{action} {GUIDELINE_PATH}. Run `php artisan boost:update` to apply it.");
    Ok(ExitCode::SUCCESS)
}

fn require_boost(project_root: &Path) -> Result<(), String> {
    let manifest = fs::read_to_string(project_root.join("composer.json")).map_err(|_| {
        "no composer.json found; run bladefmt boost from the root of a Laravel project".to_string()
    })?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest)
        .map_err(|error| format!("could not parse composer.json: {error}"))?;
    let requires_boost = ["require", "require-dev"]
        .iter()
        .any(|section| manifest[section].get(BOOST_PACKAGE).is_some());
    if requires_boost {
        Ok(())
    } else {
        Err(format!(
            "{BOOST_PACKAGE} is not in composer.json; install it with `composer require {BOOST_PACKAGE} --dev`"
        ))
    }
}

fn write_guideline(path: &Path) -> io::Result<()> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    fs::write(path, GUIDELINE)
}
