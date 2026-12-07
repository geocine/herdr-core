//! Antigravity's CLI (`agy`) keeps each conversation in a SQLite file,
//! `~/.gemini/antigravity-cli/conversations/<id>.db`, which the process (or,
//! under a launcher named `agy` too, its `agy` child) holds open: the one it
//! wrote last is its own, so several in one folder each come back to theirs
//! (`agy --resume <id>`). Where the files can't be read it comes back to the
//! folder's last (agy's `cache/last_conversations.json`), but only while no
//! other agy runs here: two tabs never both get the folder's last.

use super::{Foreground, SEEN_MS, base, folder_key, is_uuid, now_ms, words};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

/// Options that take a value (`agy --help`).
const VALUED: &[&str] = &[
    "--add-dir",
    "--agent",
    "--conversation",
    "-r",
    "--resume",
    "--effort",
    "-i",
    "--prompt-interactive",
    "--input-format",
    "--json-schema",
    "--log-file",
    "--mode",
    "--model",
    "--output-format",
    "--print-timeout",
    "--project",
    "--settings",
];

/// Subcommands that aren't the interactive app.
const NOT_APP: &[&str] = &[
    "acp",
    "agent",
    "agents",
    "changelog",
    "conversations",
    "help",
    "install",
    "mcp",
    "mic-serve",
    "models",
    "plugin",
    "plugins",
    "remote-control",
    "update",
    "usage",
    "agentapi",
];

pub(super) fn is_agy(word: &str) -> bool {
    base(word).1 == "agy"
}

/// The conversation agy was started in (`--resume <id>`), or None for a run
/// that isn't the interactive app (`agy -p`, `agy update`, ...). Go's flags:
/// `-flag value` or `-flag=value`, one dash or two.
pub(super) fn args(argv: &[String]) -> Option<Option<String>> {
    let from = argv.iter().position(|w| is_agy(w)).map_or(argv.len().min(1), |i| i + 1);
    let mut id = None;
    let mut it = argv[from..].iter();
    while let Some(w) = it.next() {
        if w == "--" {
            break;
        }
        if w.len() > 1 && w.starts_with('-') {
            let flag = format!("-{}", w.trim_start_matches('-'));
            let (name, inline) = match flag.split_once('=') {
                Some((n, v)) => (n.to_owned(), Some(v.to_owned())),
                None => (flag, None),
            };
            let long = format!("-{name}");
            if matches!(name.as_str(), "-p" | "-print" | "-prompt" | "-h" | "-help" | "-version") {
                return None;
            }
            if VALUED.contains(&name.as_str()) || VALUED.contains(&long.as_str()) {
                let value = inline.or_else(|| it.next().cloned());
                if matches!(name.as_str(), "-r" | "-resume" | "-conversation") {
                    id = value.filter(|v| is_uuid(v));
                }
            }
            continue;
        }
        if NOT_APP.contains(&w.as_str()) {
            return None;
        }
        // A word that isn't a flag's: agy takes no prompt this way; the app.
        break;
    }
    Some(id)
}

/// The conversations among a process's open files.
fn held(files: &[String]) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for f in files {
        let path = f.replace('\\', "/");
        let Some((dir, name)) = path.rsplit_once('/') else { continue };
        if let Some(id) = name.strip_suffix(".db").filter(|id| is_uuid(id))
            && dir.ends_with("/conversations")
            && !out.iter().any(|(o, _)| o == id)
        {
            out.push((id.to_owned(), PathBuf::from(f.strip_prefix(r"\\?\").unwrap_or(f))));
        }
    }
    out
}

fn written(path: &Path) -> Option<u64> {
    // The write-ahead log changes first; the database at checkpoints.
    let wal = PathBuf::from(format!("{}-wal", path.display()));
    [path, wal.as_path()]
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .max()
}

/// The thread each agy (pid, start) was last found in, and when.
static LAST: LazyLock<Mutex<HashMap<(i32, u64), (String, u64)>>> = LazyLock::new(Default::default);

pub(super) fn command(f: &Foreground) -> Option<Vec<String>> {
    let started = args(&f.argv)?;
    let now = now_ms();
    let me = crate::platform::process_started_ms(f.pid).map(|s| (f.pid, s));
    // The process, then its `agy` children (a launcher runs the real one).
    let mut pids = vec![f.pid];
    pids.extend(crate::platform::child_processes(f.pid).into_iter().filter(|(_, n)| is_agy(n)).map(|(p, _)| p));
    let open: Vec<(String, PathBuf)> =
        pids.iter().filter_map(|&p| crate::platform::open_files(p)).flat_map(|files| held(&files)).collect();
    let found = open.iter().max_by_key(|(_, p)| written(p)).map(|(id, _)| id.clone());
    let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
    last.retain(|_, (_, at)| now.saturating_sub(*at) < SEEN_MS);
    let known = me.and_then(|me| last.get(&me)).map(|(id, _)| id.clone());
    drop(last);
    let alone = !super::others_here("agy", f);
    let folders_last = || alone.then(|| folders_last(&f.cwd)).flatten();
    let cmd = decide(found.or(known).or(started), alone, folders_last);
    if let (Some(me), [_, flag, id]) = (me, cmd.as_slice())
        && flag == "--resume"
    {
        LAST.lock().unwrap_or_else(|p| p.into_inner()).insert(me, (id.clone(), now));
    }
    Some(cmd)
}

/// The resume command: its own conversation when known, else the folder's
/// last when it is the only agy here, else fresh.
fn decide(own: Option<String>, alone: bool, folders_last: impl FnOnce() -> Option<String>) -> Vec<String> {
    match own.or_else(folders_last) {
        Some(id) => words(&["agy", "--resume", &id]),
        None if alone => words(&["agy", "--continue"]),
        None => words(&["agy"]),
    }
}

/// agy's own record of each folder's last conversation.
fn folders_last(cwd: &str) -> Option<String> {
    let path = super::home()?.join(".gemini").join("antigravity-cli").join("cache").join("last_conversations.json");
    folder_entry(&std::fs::read(path).ok()?, cwd)
}

fn folder_entry(file: &[u8], cwd: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(file).ok()?;
    let want = folder_key(cwd);
    v.as_object()?
        .iter()
        .find(|(k, _)| folder_key(k) == want)
        .and_then(|(_, id)| id.as_str())
        .filter(|id| is_uuid(id))
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "6fd26eb3-e61f-4209-991d-7f2b2773cafa";
    const B: &str = "5502adc2-5d32-47f5-aab2-d5fc37ad4cae";

    fn argv(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn reads_what_agy_was_started_with() {
        assert_eq!(args(&argv(&["agy"])), Some(None));
        // The launcher's settings, then the real one's path.
        let real = r"C:\Users\x\AppData\Local\agy\bin\agy.exe";
        assert_eq!(args(&argv(&[real, "--settings", "{\"a\":1}", "--model", "m"])), Some(None));
        assert_eq!(args(&argv(&["agy", "--resume", A])), Some(Some(A.into())));
        assert_eq!(args(&argv(&["agy", "-r", A])), Some(Some(A.into())));
        assert_eq!(args(&argv(&["agy", &format!("--conversation={A}")])), Some(Some(A.into())));
        assert_eq!(args(&argv(&["agy", "--resume", "x; rm -rf /"])), Some(None));
        assert_eq!(args(&argv(&["agy", "-c"])), Some(None));
        // An option's value is not a subcommand.
        assert_eq!(args(&argv(&["agy", "--agent", "update"])), Some(None));
        for run in
            [&["agy", "-p", "hi"][..], &["agy", "--print=hi"], &["agy", "update"], &["agy", "conversations", "list"]]
        {
            assert_eq!(args(&argv(run)), None, "{run:?}");
        }
    }

    #[test]
    fn finds_conversations_in_the_files_it_holds() {
        let dir = r"\\?\C:\Users\x\.gemini\antigravity-cli";
        let files = [
            format!(r"{dir}\conversations\{A}.db"),
            format!(r"{dir}\conversations\{A}.db-wal"),
            format!(r"{dir}\conversation_summaries.db"),
            format!(r"{dir}\conversations\x; rm.db"),
            format!(r"C:\elsewhere\{B}.db"),
        ];
        let h = held(&files);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].0, A);
        assert!(h[0].1.starts_with(r"C:\Users"), "without the \\\\?\\ prefix");
    }

    #[test]
    fn comes_back_to_its_own_never_another_tabs() {
        let never = || -> Option<String> { panic!("not asked") };
        assert_eq!(decide(Some(A.into()), false, never), ["agy", "--resume", A]);
        assert_eq!(decide(None, true, || Some(B.into())), ["agy", "--resume", B], "alone: the folder's last");
        assert_eq!(decide(None, true, || None), ["agy", "--continue"]);
        assert_eq!(decide(None, false, || None), ["agy"], "another agy here: fresh");
    }

    #[test]
    fn reads_the_folders_last_in_any_case() {
        let file = format!(r#"{{"C:\\Games\\sinag": "{A}", "D:\\PL\\x": "not-an-id"}}"#);
        assert_eq!(folder_entry(file.as_bytes(), r"C:\Games\sinag\"), Some(A.into()));
        assert_eq!(folder_entry(file.as_bytes(), r"D:\PL\x"), None);
        assert_eq!(folder_entry(file.as_bytes(), r"C:\Other"), None);
        if crate::platform::PATHS_IGNORE_CASE {
            assert_eq!(folder_entry(file.as_bytes(), "c:/games/sinag"), Some(A.into()));
        }
    }
}
