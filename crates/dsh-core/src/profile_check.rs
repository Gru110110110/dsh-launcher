use std::{
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use crate::{
    AppError, AppResult, ApplicationPaths,
    child_process::{new_command, run_child},
};

const CHECK_SCRIPT: &str = include_str!("../bridge/profile-check.mjs");
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn credential_check_failed(error: &AppError) -> bool {
    matches!(
        error.code.as_str(),
        "credentialsPermissions"
            | "credentialsLegacyFormat"
            | "credentialsPathUnresolved"
            | "credentialsCheckFailed"
    )
}

fn has_installed_package(paths: &ApplicationPaths, package: &str) -> bool {
    paths
        .dsh_dir
        .join("node_modules")
        .join(package)
        .join("package.json")
        .is_file()
}

pub(crate) fn composition_command(paths: &ApplicationPaths, profile: &str) -> Command {
    if has_installed_package(paths, "@deepseek-ai/cordis-plugin-loader")
        && has_installed_package(paths, "@deepseek-ai/cordis-plugin-include")
    {
        return profile_check_command(paths, profile, "composition");
    }
    let mut command = new_command(&paths.node_bin);
    command
        .arg(&paths.dsh_bin)
        .args(["--profile", profile, "--dump-config"]);
    command
}

pub(crate) fn check_credentials(paths: &ApplicationPaths, dsh_home: &Path) -> AppResult<()> {
    if !has_installed_package(paths, "@deepseek-ai/dsh-credentials-local")
        || !has_installed_package(paths, "@deepseek-ai/cordis-plugin-include")
    {
        return Ok(());
    }
    let mut command = profile_check_command(paths, "web", "credentials");
    command
        .env_clear()
        .envs(
            ["SYSTEMROOT", "TEMP", "TMP", "TMPDIR"]
                .into_iter()
                .filter_map(|key| std::env::var_os(key).map(|value| (key, value))),
        )
        .env("HOME", &paths.app_home)
        .env("USERPROFILE", &paths.app_home)
        .env("DSH_HOME", dsh_home)
        .env("DSH_TELEMETRY_DISABLED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (success, output) = run_child(command, CHECK_TIMEOUT)?;
    if success {
        return Ok(());
    }
    let issue = serde_json::from_str::<serde_json::Value>(&output).unwrap_or_default();
    Err(match issue["code"].as_str() {
        Some("credentialsPermissions") => {
            let mode = issue["mode"].as_str().unwrap_or_default();
            if mode.len() == 4 && mode.bytes().all(|byte| matches!(byte, b'0'..=b'7')) {
                AppError::new("credentialsPermissions").value("mode", mode)
            } else {
                AppError::new("credentialsCheckFailed")
            }
        }
        Some("credentialsLegacyFormat") => AppError::new("credentialsLegacyFormat"),
        Some("credentialsPathUnresolved") => AppError::new("credentialsPathUnresolved"),
        _ => AppError::new("credentialsCheckFailed"),
    })
}

fn profile_check_command(paths: &ApplicationPaths, profile: &str, check: &str) -> Command {
    let mut command = new_command(&paths.node_bin);
    command
        .args(["--input-type=module", "--eval", CHECK_SCRIPT, "--"])
        .arg(&paths.dsh_bin)
        .args([profile, check]);
    command
}
