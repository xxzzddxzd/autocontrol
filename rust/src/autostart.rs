//! Start the console at login and keep it running: one launchd agent for autocontrol.
//!
//! Port of `autocontrol/autostart.py`. The agent runs `autocontrol console` and nothing else;
//! projects are registered with the console, never added here. launchd restarts the console only
//! when it fails. A console stopped with SIGTERM, or one that finds another console already
//! running, stays stopped until `launchctl kickstart`.

use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::projects::expand_home;
use crate::storage::private_folder;

pub const LABEL: &str = "local.autocontrol.console";

/// User-local shims and binaries placed ahead of system paths so workers find user-managed
/// interpreters (e.g. `~/.pyenv/shims/python3`) instead of macOS's `/usr/bin/python3`.
const USER_PATH: &[&str] = &["~/.pyenv/shims", "~/.local/bin"];

/// The agent starts with launchd's bare environment; workers still find Homebrew tools (dotnet,
/// luajit) on this search path.
const SEARCH_PATH: &[&str] = &[
    "/opt/homebrew/bin",
    "/opt/homebrew/sbin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
];

/// How a `launchctl` command ended.
#[derive(Debug, Clone, Default)]
pub struct Launched {
    pub success: bool,
    pub output: String,
}

type Launchctl<'a> = Box<dyn Fn(&[&str]) -> io::Result<Launched> + 'a>;

pub struct Agent<'a> {
    plist: PathBuf,
    launchctl: Launchctl<'a>,
}

impl Agent<'static> {
    /// The agent of the person who is logged in.
    pub fn new() -> io::Result<Self> {
        let folder = expand_home(Path::new("~/Library/LaunchAgents"));
        if !folder.is_absolute() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no home directory"));
        }
        Ok(Self::at(
            folder.join(format!("{LABEL}.plist")),
            Box::new(launchctl),
        ))
    }
}

impl<'a> Agent<'a> {
    fn at(plist: PathBuf, launchctl: Launchctl<'a>) -> Self {
        Self { plist, launchctl }
    }

    /// Write the agent and load it; launchd starts the console right away.
    pub fn enable(&self, program: &Path, log: &Path) -> io::Result<&Path> {
        let logs = parent(log)?;
        private_folder(parent(logs)?)?;
        private_folder(logs)?;
        let folder = parent(&self.plist)?;
        fs::create_dir_all(folder)?;
        let temporary = folder.join(format!(".{LABEL}.plist.tmp"));
        fs::write(&temporary, plist(program, log)?)?;
        fs::set_permissions(&temporary, Permissions::from_mode(0o644))?;
        fs::rename(&temporary, &self.plist)?;
        // Not loaded yet is fine.
        (self.launchctl)(&["bootout", &service()])?;
        let loaded = (self.launchctl)(&["bootstrap", &domain(), text(&self.plist)?])?;
        if !loaded.success {
            return Err(io::Error::other("launchctl could not load the agent"));
        }
        Ok(&self.plist)
    }

    /// Unload the agent (a running console gets SIGTERM) and delete it; false without one.
    pub fn disable(&self) -> io::Result<bool> {
        (self.launchctl)(&["bootout", &service()])?;
        match fs::remove_file(&self.plist) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// `running`, `not running` and so on; `None` when the agent is not loaded.
    pub fn state(&self) -> Option<String> {
        let printed = (self.launchctl)(&["print", &service()]).ok()?;
        printed.success.then(|| {
            printed
                .output
                .lines()
                .filter_map(|line| line.trim().split_once(" = "))
                .find(|(key, _)| *key == "state")
                .map_or("loaded", |(_, value)| value.trim())
                .to_owned()
        })
    }
}

fn domain() -> String {
    // SAFETY: it has no preconditions and cannot fail.
    format!("gui/{}", unsafe { libc::getuid() })
}

/// The agent as launchctl names it.
pub fn service() -> String {
    format!("{}/{LABEL}", domain())
}

fn launchctl(arguments: &[&str]) -> io::Result<Launched> {
    let ended = Command::new("launchctl").args(arguments).output()?;
    Ok(Launched {
        success: ended.status.success(),
        output: String::from_utf8_lossy(&ended.stdout).into_owned(),
    })
}

fn parent(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a path without a folder"))
}

fn text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a path that is not UTF-8"))
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn search_path(user_dirs: impl IntoIterator<Item = PathBuf>) -> String {
    let mut found: Vec<String> = Vec::new();
    for dir in user_dirs
        .into_iter()
        .chain(SEARCH_PATH.iter().map(PathBuf::from))
    {
        if !dir.is_absolute() || !dir.is_dir() {
            continue;
        }
        let Some(dir) = dir.to_str() else {
            continue;
        };
        if !found.iter().any(|existing| existing == dir) {
            found.push(dir.to_owned());
        }
    }
    found.join(":")
}

/// The agent's property list.
fn plist(program: &Path, log: &Path) -> io::Result<String> {
    let user_dirs = USER_PATH.iter().map(|entry| expand_home(Path::new(entry)));
    plist_with_path(program, log, &search_path(user_dirs))
}

fn plist_with_path(program: &Path, log: &Path, path: &str) -> io::Result<String> {
    let program = program.canonicalize()?;
    let folder = escaped(text(parent(&program)?)?);
    let program = escaped(text(&program)?);
    let log = escaped(text(log)?);
    let path = escaped(path);
    // On SIGTERM the console waits up to 30 s for idle schedulers to exit (ExitTimeOut).
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{program}</string>
		<string>console</string>
	</array>
	<key>WorkingDirectory</key>
	<string>{folder}</string>
	<key>EnvironmentVariables</key>
	<dict>
		<key>PATH</key>
		<string>{path}</string>
		<key>PYTHONDONTWRITEBYTECODE</key>
		<string>1</string>
	</dict>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ThrottleInterval</key>
	<integer>30</integer>
	<key>ExitTimeOut</key>
	<integer>60</integer>
	<key>ProcessType</key>
	<string>Standard</string>
	<key>StandardOutPath</key>
	<string>/dev/null</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#
    ))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use serde_json::{Value, json};

    use super::*;

    /// A property list as Python's own reader understands it.
    fn read(path: &Path) -> Value {
        let script = "import json, plistlib, sys\n\
                      print(json.dumps(plistlib.load(open(sys.argv[1], 'rb'))))";
        let shown = Command::new("python3")
            .args(["-c", script])
            .arg(path)
            .output()
            .unwrap();
        assert!(shown.status.success(), "{shown:?}");
        serde_json::from_slice(&shown.stdout).unwrap()
    }

    #[test]
    fn enable_writes_and_loads_the_agent_and_disable_removes_it() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let program = root.join("auto & <control>");
        fs::write(&program, "").unwrap();
        let target = root.join("LaunchAgents").join(format!("{LABEL}.plist"));
        let log = root.join("console/logs/console.log");
        let calls = RefCell::new(Vec::new());
        let agent = Agent::at(
            target.clone(),
            Box::new(|arguments| {
                let call: Vec<String> = arguments.iter().map(|&word| word.to_owned()).collect();
                calls.borrow_mut().push(call);
                Ok(Launched {
                    success: true,
                    output: String::new(),
                })
            }),
        );
        assert_eq!(agent.enable(&program, &log).unwrap(), target);

        let written = read(&target);
        assert_eq!(written["Label"], LABEL);
        assert_eq!(
            written["ProgramArguments"],
            json!([program.to_str().unwrap(), "console"])
        );
        assert_eq!(written["WorkingDirectory"], root.to_str().unwrap());
        assert_eq!(written["StandardErrorPath"], log.to_str().unwrap());
        assert_eq!(written["RunAtLoad"], true);
        assert_eq!(written["KeepAlive"], json!({"SuccessfulExit": false}));
        let path = written["EnvironmentVariables"]["PATH"].as_str().unwrap();
        assert!(path.split(':').any(|folder| folder == "/usr/bin"));
        // Room for the console's own graceful stop.
        assert!(written["ExitTimeOut"].as_i64().unwrap() > 30);

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(log.parent().unwrap()), 0o700);
        assert_eq!(mode(&target), 0o644);
        assert_eq!(
            *calls.borrow(),
            [
                vec!["bootout".to_owned(), service()],
                vec![
                    "bootstrap".to_owned(),
                    domain(),
                    target.to_str().unwrap().to_owned()
                ],
            ]
        );
        assert!(agent.disable().unwrap());
        assert!(!target.exists());
        assert!(!agent.disable().unwrap());
    }

    #[test]
    fn user_shims_precede_system_bin_in_plist_path() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let program = root.join("autocontrol");
        fs::write(&program, "").unwrap();
        let log = root.join("console/logs/console.log");

        let shims = root.join(".pyenv/shims");
        let local_bin = root.join(".local/bin");
        let missing = root.join(".missing/bin");
        fs::create_dir_all(&shims).unwrap();
        fs::create_dir_all(&local_bin).unwrap();

        let rendered = plist_with_path(
            &program,
            &log,
            &search_path([
                shims.clone(),
                local_bin.clone(),
                missing.clone(),
                PathBuf::from("/usr/bin"),
            ]),
        )
        .unwrap();
        let target = root.join("custom.plist");
        fs::write(&target, rendered).unwrap();
        let written = read(&target);
        let entries: Vec<&str> = written["EnvironmentVariables"]["PATH"]
            .as_str()
            .unwrap()
            .split(':')
            .collect();
        let shims_str = shims.to_str().unwrap();
        let local_bin_str = local_bin.to_str().unwrap();
        let shims_pos = entries
            .iter()
            .position(|entry| *entry == shims_str)
            .unwrap();
        let local_pos = entries
            .iter()
            .position(|entry| *entry == local_bin_str)
            .unwrap();
        let usr_bin_pos = entries
            .iter()
            .position(|entry| *entry == "/usr/bin")
            .unwrap();
        assert!(shims_pos < usr_bin_pos);
        assert!(local_pos < usr_bin_pos);
        assert!(!entries.contains(&missing.to_str().unwrap()));
        assert_eq!(
            entries.iter().filter(|entry| **entry == "/usr/bin").count(),
            1
        );

        let home_shims = expand_home(Path::new("~/.pyenv/shims"));
        if home_shims.is_dir() {
            let live_target = root.join("live.plist");
            fs::write(&live_target, plist(&program, &log).unwrap()).unwrap();
            let live = read(&live_target);
            let live_entries: Vec<&str> = live["EnvironmentVariables"]["PATH"]
                .as_str()
                .unwrap()
                .split(':')
                .collect();
            let home_shims_str = home_shims.to_str().unwrap();
            let home_shims_pos = live_entries
                .iter()
                .position(|entry| *entry == home_shims_str)
                .unwrap();
            let live_usr_bin_pos = live_entries
                .iter()
                .position(|entry| *entry == "/usr/bin")
                .unwrap();
            assert!(home_shims_pos < live_usr_bin_pos);
        }
    }

    #[test]
    fn a_refused_agent_is_an_error() {
        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("autocontrol");
        fs::write(&program, "").unwrap();
        let agent = Agent::at(
            folder.path().join("agent.plist"),
            Box::new(|_| Ok(Launched::default())),
        );
        let log = folder.path().join("console/logs/console.log");
        assert!(agent.enable(&program, &log).is_err());
    }

    #[test]
    fn state_reads_launchctl() {
        let state = |success: bool, output: &'static str| {
            Agent::at(
                PathBuf::new(),
                Box::new(move |_| {
                    Ok(Launched {
                        success,
                        output: output.to_owned(),
                    })
                }),
            )
            .state()
        };
        let shown = "gui/501/x = {\n\tstate = running\n\tpid = 7\n}";
        assert_eq!(state(true, shown).as_deref(), Some("running"));
        assert_eq!(state(true, "x = {\n}").as_deref(), Some("loaded"));
        assert_eq!(state(false, ""), None);
        let missing = Agent::at(
            PathBuf::new(),
            Box::new(|_| Err(io::ErrorKind::NotFound.into())),
        );
        assert_eq!(missing.state(), None);
    }
}
