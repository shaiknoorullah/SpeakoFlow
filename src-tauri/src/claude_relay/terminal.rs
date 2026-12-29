//! Project discovery and terminal launching adapted from softcery/claude-code-voice-relay (MIT).
use super::super::sessions::key;
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::HashSet,
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
};

pub(super) fn basename(folder: &Path) -> Cow<'_, str> {
    folder.file_name().unwrap_or_default().to_string_lossy()
}

pub(super) fn expand_home(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), env::home_dir()) {
        (Ok(suffix), Some(home)) => home.join(suffix),
        _ => path.to_path_buf(),
    }
}

/// Find one visible project by exact spoken name, then by substring.
pub fn choose(name: &str, roots: &[PathBuf]) -> Result<PathBuf, String> {
    let mut seen = HashSet::new();
    let mut candidates: Vec<_> = roots
        .iter()
        .filter_map(|root| fs::read_dir(root).ok())
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|entry| entry.path().canonicalize().ok())
        .filter(|folder| folder.is_dir() && seen.insert(folder.clone()))
        .collect();
    if candidates.is_empty() {
        return Err("no projects folder is set and no linked session shows where the projects are. Tell the operator to set the projects folder on the settings page.".into());
    }
    candidates.sort_by_cached_key(|folder| (basename(folder).to_lowercase(), folder.clone()));
    let wanted = key(name);
    let mut found: Vec<_> = candidates
        .iter()
        .filter(|folder| key(&basename(folder)) == wanted)
        .collect();
    if found.is_empty() && !wanted.is_empty() {
        found.extend(
            candidates
                .iter()
                .filter(|folder| key(&basename(folder)).contains(&wanted)),
        );
    }
    if let [folder] = found.as_slice() {
        return Ok((*folder).clone());
    }
    let names = if found.is_empty() {
        candidates.iter().collect()
    } else {
        found.clone()
    }
    .into_iter()
    .take(20)
    .map(|folder| basename(folder).into_owned())
    .collect::<Vec<_>>()
    .join(", ");
    if found.is_empty() {
        Err(format!(
            "no project folder is named {name}. The folders: {names}."
        ))
    } else {
        Err(format!(
            "{} folders match {name}: {names}. Ask the operator which one.",
            found.len()
        ))
    }
}

/// Read Claude Code's trust setting for a project or one of its ancestors.
pub fn trusted(folder: &Path) -> bool {
    let config = env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(env::home_dir);
    config.is_some_and(|config| trusted_in(folder, &config.join(".claude.json")))
}

fn trusted_in(folder: &Path, config: &Path) -> bool {
    let Ok(folder) = folder.canonicalize() else {
        return false;
    };
    let projects = fs::read(config)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let Some(projects) = projects.as_ref().and_then(|value| value.get("projects")) else {
        return false;
    };
    folder.ancestors().any(|path| {
        projects
            .get(path.to_string_lossy().as_ref())
            .and_then(|project| project.get("hasTrustDialogAccepted"))
            .and_then(Value::as_bool)
            == Some(true)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Quoting {
    Plain,
    Single,
    Double,
}

/// Split argv without performing shell expansion.
fn split_command(command: &str) -> Result<Vec<OsString>, String> {
    let invalid = || "VOICE_RELAY_TERMINAL: expected a command, got ValueError".to_string();
    let mut words = Vec::<OsString>::new();
    let mut word = String::new();
    let mut started = false;
    let mut quoting = Quoting::Plain;
    let mut chars = command.chars();
    while let Some(character) = chars.next() {
        match (quoting, character) {
            (Quoting::Plain, ' ' | '\t' | '\r' | '\n') => {
                if started {
                    words.push(std::mem::take(&mut word).into());
                    started = false;
                }
                continue;
            }
            (Quoting::Plain, '\'') => quoting = Quoting::Single,
            (Quoting::Plain, '"') => quoting = Quoting::Double,
            (Quoting::Single, '\'') | (Quoting::Double, '"') => quoting = Quoting::Plain,
            (Quoting::Plain | Quoting::Double, '\\') => {
                let escaped = chars.next().ok_or_else(invalid)?;
                if quoting == Quoting::Double && !matches!(escaped, '"' | '\\') {
                    word.push('\\');
                }
                word.push(escaped);
            }
            _ => word.push(character),
        }
        started = true;
    }
    if quoting != Quoting::Plain {
        return Err(invalid());
    }
    if started {
        words.push(word.into());
    }
    if words.first().is_none_or(|program| program.is_empty()) {
        return Err(invalid());
    }
    Ok(words)
}

#[cfg(target_os = "linux")]
fn default_terminal() -> Option<Vec<OsString>> {
    use std::os::unix::fs::PermissionsExt;
    const TERMINALS: &[(&str, &str)] = &[
        ("x-terminal-emulator", "-e"),
        ("gnome-terminal", "--"),
        ("konsole", "-e"),
        ("xfce4-terminal", "-x"),
        ("kitty", ""),
        ("alacritty", "-e"),
        ("xterm", "-e"),
    ];
    let path = env::var_os("PATH")?;
    for &(name, flag) in TERMINALS {
        if let Some(executable) = env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|file| {
                file.metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })
        {
            let mut argv = vec![executable.into_os_string()];
            if !flag.is_empty() {
                argv.push(flag.into());
            }
            return Some(argv);
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn default_terminal() -> Option<Vec<OsString>> {
    None
}

// The folder is $1, a separate argument. An absolute path also cannot look like a cd flag.
const START: &str = r#"cd "$1" && VOICE_RELAY_LINK=1 exec claude"#;
const RESUME: &str = r#"cd "$1" && VOICE_RELAY_LINK=1 exec claude --continue"#;

/// Launch a compatible terminal with an argv boundary around the folder.
pub fn open_claude(folder: &Path, resume: bool, terminal: Option<&str>) -> Result<(), String> {
    let folder = std::path::absolute(folder).map_err(|e| format!("invalid project path: {e}"))?;
    let configured = terminal
        .map(str::trim)
        .filter(|command| !command.is_empty());
    let argv = match configured {
        Some(command) => split_command(command)?,
        None => default_terminal().ok_or_else(|| {
            if cfg!(target_os = "linux") {
                "no terminal found: expected x-terminal-emulator, gnome-terminal or xterm"
            } else {
                "no terminal found: configure a terminal that accepts sh and its arguments"
            }
            .to_string()
        })?,
    };
    let Some((program, args)) = argv.split_first() else {
        return Err("no terminal command was provided".into());
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .args(["sh", "-c", if resume { RESUME } else { START }, "sh"])
        .arg(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // Start the reaper first so every spawned child has an owner until it exits.
    let (result, launched) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("claude-relay-terminal".into())
        .spawn(move || match command.spawn() {
            Ok(mut child) => {
                let _ = result.send(Ok(()));
                let _ = child.wait();
            }
            Err(error) => {
                let _ = result.send(Err(error));
            }
        })
        .map_err(|e| format!("could not start terminal launcher: {e}"))?;
    launched
        .recv()
        .map_err(|_| "terminal launcher exited before answering".to_string())?
        .map_err(|error| {
            if configured.is_some() {
                let kind = match error.kind() {
                    std::io::ErrorKind::NotFound => "FileNotFoundError",
                    std::io::ErrorKind::PermissionDenied => "PermissionError",
                    std::io::ErrorKind::InvalidInput => "ValueError",
                    _ => "OSError",
                };
                format!("VOICE_RELAY_TERMINAL: expected a command, got {kind}")
            } else {
                error.to_string()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_argv_accepts_quotes_and_literals() {
        assert_eq!(
            split_command(r#""a b" 'c"d' e\ f "" "$(printf x)" 'a;b'"#).unwrap(),
            ["a b", "c\"d", "e f", "", "$(printf x)", "a;b"]
        );
        for invalid in ["   ", "''", "'unterminated", "ends\\"] {
            assert!(split_command(invalid).is_err());
        }
    }

    #[test]
    fn trust_checks_real_path_and_ancestors_and_requires_true() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("project").join("nested");
        fs::create_dir_all(&folder).unwrap();
        let config = temp.path().join(".claude.json");
        assert!(!trusted_in(&folder, &config));
        fs::write(&config, "{broken").unwrap();
        assert!(!trusted_in(&folder, &config));
        let parent = folder.parent().unwrap().canonicalize().unwrap();
        for (value, expected) in [
            (serde_json::json!(true), true),
            (serde_json::json!("true"), false),
        ] {
            let contents = serde_json::json!({"projects": {
                parent.to_string_lossy().as_ref(): {"hasTrustDialogAccepted": value}
            }});
            fs::write(&config, contents.to_string()).unwrap();
            assert_eq!(trusted_in(&folder, &config), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn fake_terminal_receives_hostile_folders_as_single_literal_arguments() {
        use std::{
            os::unix::fs::PermissionsExt,
            time::{Duration, Instant},
        };

        let temp = tempfile::tempdir().unwrap();
        let launcher = temp.path().join("record terminal");
        fs::write(
            &launcher,
            "#!/bin/sh\nrecord=$1\nshift\nprintf '%s\\0' \"$@\" > \"$record\"\n: > \"$record.done\"\n",
        ).unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        for (index, name) in [
            "with spaces",
            "single' and double\"",
            "$(printf expanded)",
            "`printf expanded`",
            "a;printf expanded",
            "first\nsecond",
            "-starts-with-dash",
        ]
        .iter()
        .enumerate()
        {
            let folder = temp.path().join(name);
            fs::create_dir(&folder).unwrap();
            let record = temp.path().join(format!("argv{index}"));
            let done = record.with_extension("done");
            let command = format!(
                "\"{}\" \"{}\" 'literal flag'",
                launcher.display(),
                record.display()
            );
            let resume = index % 2 != 0;
            open_claude(&folder, resume, Some(&command)).unwrap();
            let start = Instant::now();
            while !done.exists() {
                assert!(start.elapsed() < Duration::from_secs(2));
                thread::sleep(Duration::from_millis(5));
            }
            let raw = fs::read(&record).unwrap();
            let records: Vec<_> = std::str::from_utf8(&raw)
                .unwrap()
                .split_terminator('\0')
                .collect();
            assert_eq!(
                records,
                [
                    "literal flag",
                    "sh",
                    "-c",
                    if resume { RESUME } else { START },
                    "sh",
                    folder.to_str().unwrap()
                ]
            );
        }
    }
}
