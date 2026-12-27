use std::{
    ffi::OsStr,
    io::Read,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

use crate::{AppError, AppResult};

pub(crate) const OUTPUT_CAP: usize = 256 * 1024;
const READER_GRACE: Duration = Duration::from_secs(5);

/// Create a subprocess with the launcher's platform-wide visibility policy.
///
/// Windows console executables allocate a visible console unless every call
/// site remembers to opt out. Keeping that policy in the constructor makes
/// hidden execution the default for services, probes, installers, browsers,
/// tests, and future subprocesses alike.
#[allow(clippy::disallowed_methods)]
pub fn new_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    hide_console_window(&mut command);
    command
}

#[cfg(windows)]
fn hide_console_window(command: &mut Command) {
    use std::os::windows::process::CommandExt;

    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console_window(_command: &mut Command) {}

#[cfg(unix)]
pub(crate) fn configure_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    command.process_group(0);
}

#[cfg(windows)]
pub(crate) fn configure_process_group(command: &mut Command) {
    use std::os::windows::process::CommandExt;

    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(
        CREATE_NEW_PROCESS_GROUP | windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
    );
}

/// Run a child to completion with output capture and a hard timeout. Output
/// is delivered over a channel with a bounded grace period so a backgrounded
/// grandchild that keeps the pipes open can never block the caller forever.
pub(crate) fn run_child(mut command: Command, timeout: Duration) -> AppResult<(bool, String)> {
    configure_process_group(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| AppError::io("processSpawnFailed", &error))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (sender, receiver) = std::sync::mpsc::channel::<Vec<u8>>();
    let streams: Vec<Box<dyn Read + Send>> = stdout
        .map(|stream| Box::new(stream) as Box<dyn Read + Send>)
        .into_iter()
        .chain(stderr.map(|stream| Box::new(stream) as Box<dyn Read + Send>))
        .collect();
    let readers = streams.len();
    for mut reader in streams {
        let sender = sender.clone();
        thread::spawn(move || {
            let mut output = Vec::new();
            let mut buffer = [0_u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        if output.len() < OUTPUT_CAP {
                            let take = n.min(OUTPUT_CAP - output.len());
                            output.extend_from_slice(&buffer[..take]);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        log::debug!("child output read failed: {error}");
                        break;
                    }
                }
            }
            let _ = sender.send(output);
        });
    }
    drop(sender);
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = collect_reader_output(&receiver, readers);
                return Ok((
                    status.success(),
                    String::from_utf8_lossy(&output).into_owned(),
                ));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_child(&mut child);
                    let _ = child.wait();
                    let output = collect_reader_output(&receiver, readers);
                    let text = String::from_utf8_lossy(&output).into_owned();
                    return Ok((false, format!("timed out after {timeout:?}; {text}")));
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(error) => {
                let _ = collect_reader_output(&receiver, readers);
                return Err(error.into());
            }
        }
    }
}

fn collect_reader_output(receiver: &std::sync::mpsc::Receiver<Vec<u8>>, readers: usize) -> Vec<u8> {
    let deadline = Instant::now() + READER_GRACE;
    let mut combined = Vec::new();
    for _ in 0..readers {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(output) = receiver.recv_timeout(remaining) else {
            break;
        };
        if combined.len() < OUTPUT_CAP {
            let take = output.len().min(OUTPUT_CAP - combined.len());
            combined.extend_from_slice(&output[..take]);
        }
    }
    combined
}

fn kill_child(child: &mut Child) {
    #[cfg(unix)]
    {
        unsafe {
            let _ = libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        // Kill the whole tree: `child.kill()` only terminates the direct
        // child, and surviving grandchildren holding the output pipes would
        // stall the reader forever.
        crate::runtime::terminate_tree(child.id(), true);
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    #[cfg(windows)]
    use super::*;

    #[test]
    fn windows_process_creation_is_centralized() {
        let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = crate_root
            .parent()
            .and_then(Path::parent)
            .expect("dsh-core must live under the workspace crates directory");
        let policy_file = Path::new(file!());
        let mut violations = Vec::new();

        // Inspect source roots only. Tests must not traverse unrelated
        // workspace directories that may contain signing material or other
        // operator-owned files.
        for root in [
            workspace_root.join("crates"),
            workspace_root.join("src-tauri"),
        ] {
            collect_direct_command_construction(&root, policy_file, &mut violations);
        }

        assert!(
            violations.is_empty(),
            "subprocesses must be created with child_process::new_command so Windows never opens a console; direct Command::new found at:\n{}",
            violations.join("\n")
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_child_command_does_not_allocate_a_console() {
        use std::process::Stdio;

        let mut child = new_command(std::env::current_exe().expect("test executable"))
            .args([
                "--ignored",
                "--exact",
                "child_process::tests::windows_no_console_helper",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("hidden child process must start");
        let status = child.wait().expect("hidden child process must exit");
        assert!(status.success(), "hidden child process reported a console");
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn windows_no_console_helper() {
        let window = unsafe { windows_sys::Win32::System::Console::GetConsoleWindow() };
        assert!(window.is_null(), "child process inherited a console window");
    }

    fn collect_direct_command_construction(
        directory: &Path,
        policy_file: &Path,
        violations: &mut Vec<String>,
    ) {
        let mut entries = fs::read_dir(directory)
            .unwrap_or_else(|error| panic!("could not inspect {}: {error}", directory.display()))
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_else(|error| panic!("could not inspect {}: {error}", directory.display()));
        entries.sort_by_key(|entry| entry.path());
        for entry in entries {
            let path = entry.path();
            let file_type = entry
                .file_type()
                .unwrap_or_else(|error| panic!("could not inspect {}: {error}", path.display()));
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if matches!(
                    entry.file_name().to_str(),
                    Some(".git" | "node_modules" | "target")
                ) {
                    continue;
                }
                collect_direct_command_construction(&path, policy_file, violations);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                inspect_source(&path, policy_file, violations);
            }
        }
    }

    fn inspect_source(path: &Path, policy_file: &Path, violations: &mut Vec<String>) {
        if path.ends_with(policy_file) {
            return;
        }
        let source = fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("could not inspect {}: {error}", path.display()));
        for (index, line) in source.lines().enumerate() {
            if line.contains("Command::new(") || line.contains("std::process::Command::new(") {
                violations.push(format!("{}:{}", path.display(), index + 1));
            }
        }
    }
}
