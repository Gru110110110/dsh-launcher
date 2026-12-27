#[cfg(target_os = "macos")]
use std::path::Path;
#[cfg(windows)]
use std::process::Stdio;
#[cfg(unix)]
use std::thread;
use std::{collections::HashSet, path::PathBuf, process::Command};

#[cfg(windows)]
use crate::child_process::configure_process_group;
use crate::{
    AppError, AppResult,
    child_process::new_command,
    model::{BrowserChoice, LauncherPhase, LauncherSnapshot},
};

#[derive(Debug, Clone)]
pub struct BrowserCatalog {
    entries: Vec<BrowserEntry>,
}

#[derive(Debug, Clone)]
struct BrowserEntry {
    choice: BrowserChoice,
    executable: Option<PathBuf>,
}

impl BrowserCatalog {
    pub fn discover() -> Self {
        let mut entries = vec![BrowserEntry {
            choice: BrowserChoice {
                id: "system".into(),
                label: "System default".into(),
            },
            executable: None,
        }];
        #[cfg(target_os = "macos")]
        discover_macos(&mut entries);
        #[cfg(windows)]
        discover_windows(&mut entries);
        let mut seen = HashSet::new();
        entries.retain(|entry| seen.insert(entry.choice.id.clone()));
        Self { entries }
    }

    pub fn choices(&self) -> Vec<BrowserChoice> {
        self.entries
            .iter()
            .map(|entry| entry.choice.clone())
            .collect()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.entries.iter().any(|entry| entry.choice.id == id)
    }

    /// Open the verified Web URL when a managed service becomes ready.
    pub fn open_ready_session(
        &self,
        snapshot: &LauncherSnapshot,
        previous_ready_url: Option<&str>,
    ) -> AppResult<()> {
        if let Some(url) = newly_ready_url(snapshot, previous_ready_url) {
            self.open(&snapshot.selected_browser_id, url)?;
        }
        Ok(())
    }

    pub fn open(&self, id: &str, url: &str) -> AppResult<()> {
        url::Url::parse(url).map_err(|_| AppError::new("invalidWebUrl"))?;
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.choice.id == id)
            .or_else(|| self.entries.first())
            .ok_or_else(|| AppError::new("browserUnavailable"))?;
        match &entry.executable {
            #[cfg(target_os = "macos")]
            Some(app) => spawn(new_command("open").arg("-a").arg(app).arg(url)),
            #[cfg(windows)]
            Some(executable) => spawn(new_command(executable).arg(url)),
            #[cfg(not(any(target_os = "macos", windows)))]
            Some(executable) => spawn(new_command(executable).arg(url)),
            None => open_default(url),
        }
    }
}

fn newly_ready_url<'a>(
    snapshot: &'a LauncherSnapshot,
    previous_ready_url: Option<&str>,
) -> Option<&'a str> {
    if snapshot.phase != LauncherPhase::Ready {
        return None;
    }
    snapshot
        .web_url
        .as_deref()
        .filter(|url| Some(*url) != previous_ready_url)
}

fn spawn(command: &mut Command) -> AppResult<()> {
    #[cfg(windows)]
    {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(command);
    }
    let child = command
        .spawn()
        .map_err(|error| AppError::io("browserOpenFailed", &error))?;
    #[cfg(unix)]
    thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
    });
    #[cfg(not(unix))]
    drop(child);
    Ok(())
}

#[cfg(target_os = "macos")]
fn open_default(url: &str) -> AppResult<()> {
    spawn(new_command("open").arg(url))
}

#[cfg(windows)]
fn open_default(url: &str) -> AppResult<()> {
    spawn(
        new_command("rundll32.exe")
            .arg("url.dll,FileProtocolHandler")
            .arg(url),
    )
}

#[cfg(not(any(target_os = "macos", windows)))]
fn open_default(url: &str) -> AppResult<()> {
    spawn(new_command("xdg-open").arg(url))
}

#[cfg(target_os = "macos")]
fn discover_macos(entries: &mut Vec<BrowserEntry>) {
    let candidates = [
        ("safari", "Safari", "/Applications/Safari.app"),
        ("chrome", "Google Chrome", "/Applications/Google Chrome.app"),
        ("edge", "Microsoft Edge", "/Applications/Microsoft Edge.app"),
        ("firefox", "Firefox", "/Applications/Firefox.app"),
        ("arc", "Arc", "/Applications/Arc.app"),
    ];
    for (id, label, path) in candidates {
        if Path::new(path).is_dir() {
            entries.push(BrowserEntry {
                choice: BrowserChoice {
                    id: id.into(),
                    label: label.into(),
                },
                executable: Some(path.into()),
            });
        }
    }
}

#[cfg(windows)]
fn discover_windows(entries: &mut Vec<BrowserEntry>) {
    let roots = [
        std::env::var_os("PROGRAMFILES"),
        std::env::var_os("PROGRAMFILES(X86)"),
        std::env::var_os("LOCALAPPDATA"),
    ];
    let candidates = [
        (
            "edge",
            "Microsoft Edge",
            "Microsoft/Edge/Application/msedge.exe",
        ),
        (
            "chrome",
            "Google Chrome",
            "Google/Chrome/Application/chrome.exe",
        ),
        ("firefox", "Firefox", "Mozilla Firefox/firefox.exe"),
    ];
    for root in roots.into_iter().flatten() {
        for (id, label, relative) in candidates {
            let path = PathBuf::from(&root).join(relative);
            if path.is_file() {
                entries.push(BrowserEntry {
                    choice: BrowserChoice {
                        id: id.into(),
                        label: label.into(),
                    },
                    executable: Some(path),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_handoff_occurs_once_per_ready_web_session() {
        let first = "http://127.0.0.1:3080/?token=first-fixture";
        let second = "http://127.0.0.1:3080/?token=second-fixture";
        let mut snapshot = LauncherSnapshot::initial("test");

        snapshot.phase = LauncherPhase::Starting;
        snapshot.web_url = Some(first.into());
        assert_eq!(newly_ready_url(&snapshot, None), None);

        snapshot.phase = LauncherPhase::Ready;
        assert_eq!(newly_ready_url(&snapshot, None), Some(first));
        snapshot.selected_browser_id = "chrome".into();
        assert_eq!(newly_ready_url(&snapshot, Some(first)), None);

        snapshot.web_url = Some(second.into());
        assert_eq!(newly_ready_url(&snapshot, Some(first)), Some(second));
        assert_eq!(newly_ready_url(&snapshot, Some(second)), None);

        snapshot.web_url = None;
        assert_eq!(newly_ready_url(&snapshot, Some(second)), None);
    }
}
