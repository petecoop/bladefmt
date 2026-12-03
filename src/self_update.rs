use std::process::ExitCode;

#[cfg(feature = "self-update")]
pub fn run(version: Option<String>) -> Result<ExitCode, String> {
    use axoupdater::{AxoUpdater, UpdateRequest};

    let mut updater = AxoUpdater::new_for("bladefmt");
    updater
        .load_receipt()
        .map_err(|_| not_installed_by_installer())?;
    if !updater
        .check_receipt_is_for_this_executable()
        .map_err(|error| error.to_string())?
    {
        return Err(not_installed_by_installer());
    }
    if let Ok(token) = std::env::var("BLADEFMT_GITHUB_TOKEN") {
        updater.set_github_token(&token);
    }
    if let Some(version) = version {
        let version = version.strip_prefix('v').unwrap_or(&version).to_owned();
        updater.configure_version_specifier(UpdateRequest::SpecificVersion(version));
        updater.always_update(true);
    }
    match updater.run_sync().map_err(|error| error.to_string())? {
        Some(result) => eprintln!("Updated bladefmt to {}.", result.new_version),
        None => eprintln!(
            "bladefmt {} is already up to date.",
            env!("CARGO_PKG_VERSION")
        ),
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(feature = "self-update"))]
pub fn run(_version: Option<String>) -> Result<ExitCode, String> {
    Err(not_installed_by_installer())
}

fn not_installed_by_installer() -> String {
    "--self-update only works for copies installed with the bladefmt installer script; \
     update this copy with the tool that installed it"
        .to_owned()
}
