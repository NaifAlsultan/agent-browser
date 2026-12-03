//! Saved profiles: Chrome user data directories the user signed in to with `agent-browser login`, kept between
//! sessions. A lock file keeps each to one Chrome at a time, across server processes: a second Chrome on the same
//! directory would hand its launch to the first and exit.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

pub const DEFAULT_NAME: &str = "main";

/// Where saved profiles live: `$XDG_DATA_HOME/agent-browser/profiles`, else `~/.local/share/agent-browser/profiles`.
pub fn root() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|dir| dir.is_absolute());
    let data = data.or_else(|| browse_core::files::home_dir().map(|home| home.join(".local/share")))?;
    Some(data.join("agent-browser/profiles"))
}

pub fn valid_name(name: &str) -> bool {
    (1..=40).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The saved profiles' names, sorted.
pub fn list() -> Vec<String> {
    list_in(root().as_deref())
}

fn list_in(root: Option<&Path>) -> Vec<String> {
    let Some(entries) = root.and_then(|root| std::fs::read_dir(root).ok()) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().join("chrome").is_dir())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| valid_name(name))
        .collect();
    names.sort();
    names
}

pub struct Profile {
    pub name: String,
    dir: PathBuf,
}

/// A profile held for one Chrome; the lock goes with it.
pub struct Held {
    pub name: String,
    pub chrome: PathBuf,
    _lock: File,
}

impl Profile {
    /// A saved profile, for agents: it must exist.
    pub fn saved(name: &str) -> Result<Profile> {
        let profile = Profile::named(name)?;
        if !profile.chrome().is_dir() {
            let saved = list();
            let known = if saved.is_empty() { "There are none yet".to_string() } else { format!("Saved profiles: {}", saved.join(", ")) };
            bail!("There's no saved profile {name:?}. {known}. The user makes one by running `agent-browser login {name}`.");
        }
        Ok(profile)
    }

    /// A profile by name, saved or not.
    pub fn named(name: &str) -> Result<Profile> {
        if !valid_name(name) {
            bail!("A profile name is 1 to 40 letters, digits, - or _, not {name:?}.");
        }
        let root = root().context("can't find a folder for saved profiles: set HOME or XDG_DATA_HOME")?;
        Ok(Profile { name: name.to_string(), dir: root.join(name) })
    }

    pub fn chrome(&self) -> PathBuf {
        self.dir.join("chrome")
    }

    /// Creates the profile's folders if needed and locks it, or fails if another Chrome has it.
    pub fn hold(&self) -> Result<Held> {
        let chrome = self.chrome();
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&chrome).with_context(|| format!("creating {}", chrome.display()))?;
        let path = self.dir.join("lock");
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).with_context(|| format!("opening {}", path.display()))?;
        // SAFETY: flock only reads the descriptor, which the File keeps open.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
                return Err(anyhow!(
                    "The saved profile {:?} is in use by another agent session or by `agent-browser login`. Wait until it's closed, or browse without it.",
                    self.name
                ));
            }
            return Err(anyhow!("locking {}: {error}", path.display()));
        }
        Ok(Held { name: self.name.clone(), chrome, _lock: lock })
    }
}

/// `agent-browser login`: opens the profile in Chrome on the user's screen and waits until they close it.
pub fn login(config: &crate::config::Config, name: &str) -> Result<()> {
    let profile = Profile::named(name)?;
    let held = profile.hold()?;
    let mut command = std::process::Command::new(&config.chrome);
    let output = || if config.debug { std::process::Stdio::inherit() } else { std::process::Stdio::null() };
    command.args(crate::chrome::login_args(&held.chrome, &config.extra_chrome_args)).stdin(std::process::Stdio::null()).stdout(output()).stderr(output());
    eprintln!("Opening Chrome with the saved profile {name:?}. Sign in to the sites your agents should use, then close the window.");
    let mut chrome = crate::process::spawn(command, Vec::new(), false).with_context(|| format!("starting {}", config.chrome))?;
    let status = chrome.wait()?;
    if !status.success() {
        bail!("Chrome exited with {status}. AGENT_BROWSER_DEBUG=1 shows its output.");
    }
    eprintln!("Saved in {}. Agents use it when they navigate with profile {name:?}.", held.chrome.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_plain() {
        assert!(valid_name("main") && valid_name("work-2") && valid_name("a_b"));
        assert!(!valid_name("") && !valid_name("../x") && !valid_name("a b") && !valid_name(&"x".repeat(41)));
    }

    #[test]
    fn lists_profiles_with_a_chrome_folder() {
        let root = std::env::temp_dir().join(format!("agent-browser-profiles-test-{}", std::process::id()));
        for dir in ["b/chrome", "a/chrome", "empty", "bad name/chrome"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        assert_eq!(list_in(Some(&root)), ["a", "b"]);
        assert!(list_in(Some(&root.join("missing"))).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn one_holder_at_a_time() {
        let dir = std::env::temp_dir().join(format!("agent-browser-hold-test-{}", std::process::id()));
        let profile = Profile { name: "t".into(), dir: dir.clone() };
        let held = profile.hold().unwrap();
        assert!(held.chrome.is_dir());
        assert!(profile.hold().err().unwrap().to_string().contains("in use"));
        drop(held);
        assert!(profile.hold().is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
