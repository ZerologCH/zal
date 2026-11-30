//! Journal stores for durable runs (`checkpoint`, SPEC §11).
//!
//! A durable run has a `run_id`. Every completed checkpoint is written to the
//! journal under its step key (`deploy#0`, `outer#0/inner#1`, `@2/notify#0`)
//! before the run continues; a resumed run with the same `run_id` replays
//! those results instead of executing the checkpoint bodies again.
//!
//! The VM talks to storage only through [`JournalStore`], so an embedding host
//! can keep journals in its own database. Two stores ship with the VM:
//! [`InMemoryJournalStore`] for tests and [`FileJournalStore`], an
//! append-only JSON-lines file per run on the local file system.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value as J};

/// One journaled checkpoint result, as JSON of the checkpoint's declared type.
#[derive(Clone, Debug, PartialEq)]
pub struct JournalEntry {
    pub value: J,
    /// Budget usage of the checkpoint body (IR v3 programs only):
    /// `{"steps":..,"tool_calls":..,"retries":..,"tokens":..,"cost_micros":..}`.
    /// A replayed checkpoint charges it to the enclosing budgets again, so
    /// accounting survives a crash and resume.
    pub usage: Option<J>,
}

impl JournalEntry {
    pub fn new(value: J) -> Self {
        JournalEntry { value, usage: None }
    }
}

/// Storage for checkpoint results, keyed by run and step key.
///
/// `put` must be durable when it returns: the VM continues past a checkpoint
/// only after its result is stored. Writing a key twice with a different value
/// is an error (it means the program took a different path on resume).
pub trait JournalStore {
    fn get(&mut self, run_id: &str, key: &str) -> Result<Option<JournalEntry>, String>;
    fn put(&mut self, run_id: &str, key: &str, entry: JournalEntry) -> Result<(), String>;
    /// Every entry of a run, in write order.
    fn list(&mut self, run_id: &str) -> Result<Vec<(String, JournalEntry)>, String>;
}

/// Run ids name files and journal rows: 1 to 128 characters from
/// `A-Z a-z 0-9 . _ -`, not starting with `.`.
pub fn validate_run_id(id: &str) -> Result<(), String> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(format!("invalid run id `{id}`: use 1-128 characters from A-Z a-z 0-9 . _ - (not starting with `.`)"))
    }
}

/// Shared rule for both stores: the first value written for a key wins, an
/// identical rewrite is a no-op, a different one is refused.
fn check_rewrite(run_id: &str, key: &str, old: &J, new: &J) -> Result<bool, String> {
    if old == new {
        Ok(false)
    } else {
        Err(format!("journal of run `{run_id}` already holds a different result for `{key}`"))
    }
}

// ---------------------------------------------------------------- in memory

#[derive(Default)]
struct Mem {
    runs: HashMap<String, Vec<(String, JournalEntry)>>,
}

/// Process-local store. Clones share the same data, so a test can hand one
/// clone to a VM, "crash" it, and resume with another clone.
#[derive(Clone, Default)]
pub struct InMemoryJournalStore {
    inner: Arc<Mutex<Mem>>,
}

impl InMemoryJournalStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Mem> {
        // A panic while holding the lock leaves plain data behind; keep going.
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl JournalStore for InMemoryJournalStore {
    fn get(&mut self, run_id: &str, key: &str) -> Result<Option<JournalEntry>, String> {
        let m = self.lock();
        Ok(m.runs.get(run_id).and_then(|es| es.iter().find(|(k, _)| k == key)).map(|(_, v)| v.clone()))
    }

    fn put(&mut self, run_id: &str, key: &str, entry: JournalEntry) -> Result<(), String> {
        let mut m = self.lock();
        let es = m.runs.entry(run_id.to_string()).or_default();
        if let Some((_, old)) = es.iter().find(|(k, _)| k == key) {
            check_rewrite(run_id, key, &old.value, &entry.value)?;
            return Ok(());
        }
        es.push((key.to_string(), entry));
        Ok(())
    }

    fn list(&mut self, run_id: &str) -> Result<Vec<(String, JournalEntry)>, String> {
        let m = self.lock();
        Ok(m.runs.get(run_id).map(|es| es.to_vec()).unwrap_or_default())
    }
}

// ---------------------------------------------------------------- file

struct FileRun {
    /// Write order and lookup.
    order: Vec<String>,
    values: HashMap<String, JournalEntry>,
}

/// One append-only JSON-lines file per run: `<dir>/<run_id>.jsonl`, one
/// `{"key": .., "value": ..}` object per line (plus `"usage"` for checkpoints
/// of IR v3 programs).
///
/// Crash safety: every `put` appends one complete line with a single write
/// and `fsync`s the file before returning (and the directory when the file
/// was just created). A crash can only leave a torn last line, which has no
/// newline yet or is not valid JSON; loading drops it and rewrites the file
/// through a temporary file, `fsync` and an atomic `rename`. Damage anywhere
/// else is reported, never repaired silently.
pub struct FileJournalStore {
    dir: PathBuf,
    runs: HashMap<String, FileRun>,
}

impl FileJournalStore {
    /// Use (and create) `dir` for journal files.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, String> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).map_err(|e| format!("journal directory {}: {e}", dir.display()))?;
        Ok(FileJournalStore { dir, runs: HashMap::new() })
    }

    /// Path of the journal file of `run_id`.
    pub fn path_of(&self, run_id: &str) -> PathBuf {
        self.dir.join(format!("{run_id}.jsonl"))
    }

    fn run(&mut self, run_id: &str) -> Result<&mut FileRun, String> {
        validate_run_id(run_id)?;
        if !self.runs.contains_key(run_id) {
            let r = self.load(run_id)?;
            self.runs.insert(run_id.to_string(), r);
        }
        Ok(self.runs.get_mut(run_id).expect("just inserted"))
    }

    fn load(&self, run_id: &str) -> Result<FileRun, String> {
        let path = self.path_of(run_id);
        let mut run = FileRun { order: vec![], values: HashMap::new() };
        let text = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(run),
            Err(e) => return Err(format!("journal {}: {e}", path.display())),
        };
        let text = String::from_utf8(text).map_err(|_| format!("journal {} is not UTF-8", path.display()))?;
        let complete = text.ends_with('\n');
        let lines: Vec<&str> = text.split_terminator('\n').collect();
        let mut torn = false;
        for (i, line) in lines.iter().enumerate() {
            let last = i + 1 == lines.len();
            let parsed = serde_json::from_str::<J>(line).ok().and_then(|j| {
                let key = j.get("key")?.as_str()?.to_string();
                let value = j.get("value")?.clone();
                Some((key, JournalEntry { value, usage: j.get("usage").cloned() }))
            });
            match parsed {
                Some((k, v)) if !(last && !complete) => {
                    if run.values.insert(k.clone(), v).is_some() {
                        return Err(format!("journal {}: key `{k}` appears twice (line {})", path.display(), i + 1));
                    }
                    run.order.push(k);
                }
                // A crash mid-append: the last line is incomplete or unparsable.
                _ if last => torn = true,
                _ => return Err(format!("journal {}: line {} is damaged; refusing to guess", path.display(), i + 1)),
            }
        }
        if torn {
            self.rewrite(&path, &run)?;
        }
        Ok(run)
    }

    /// Replace the file by exactly the entries of `run` (temp + fsync + rename).
    fn rewrite(&self, path: &Path, run: &FileRun) -> Result<(), String> {
        let tmp = path.with_extension("jsonl.tmp");
        let mut body = String::new();
        for k in &run.order {
            body.push_str(&line(k, &run.values[k]));
        }
        let io = |e: std::io::Error| format!("journal {}: {e}", path.display());
        {
            let mut f = File::create(&tmp).map_err(io)?;
            f.write_all(body.as_bytes()).map_err(io)?;
            f.sync_all().map_err(io)?;
        }
        std::fs::rename(&tmp, path).map_err(io)?;
        sync_dir(&self.dir)
    }
}

fn line(key: &str, e: &JournalEntry) -> String {
    let mut s = match &e.usage {
        Some(u) => json!({ "key": key, "value": e.value, "usage": u }).to_string(),
        None => json!({ "key": key, "value": e.value }).to_string(),
    };
    s.push('\n');
    s
}

fn sync_dir(dir: &Path) -> Result<(), String> {
    // Makes a create or rename durable; directories open read-only on Unix.
    match File::open(dir) {
        Ok(d) => d.sync_all().or_else(|e| if cfg!(unix) { Err(format!("journal directory {}: {e}", dir.display())) } else { Ok(()) }),
        Err(e) if cfg!(unix) => Err(format!("journal directory {}: {e}", dir.display())),
        Err(_) => Ok(()),
    }
}

impl JournalStore for FileJournalStore {
    fn get(&mut self, run_id: &str, key: &str) -> Result<Option<JournalEntry>, String> {
        Ok(self.run(run_id)?.values.get(key).cloned())
    }

    fn put(&mut self, run_id: &str, key: &str, entry: JournalEntry) -> Result<(), String> {
        if let Some(old) = self.run(run_id)?.values.get(key) {
            check_rewrite(run_id, key, &old.value, &entry.value)?;
            return Ok(());
        }
        let path = self.path_of(run_id);
        let fresh = !path.exists();
        let io = |e: std::io::Error| format!("journal {}: {e}", path.display());
        let mut f = OpenOptions::new().create(true).append(true).open(&path).map_err(io)?;
        f.write_all(line(key, &entry).as_bytes()).map_err(io)?;
        f.sync_data().map_err(io)?;
        if fresh {
            sync_dir(&self.dir)?;
        }
        let run = self.run(run_id)?;
        run.values.insert(key.to_string(), entry);
        run.order.push(key.to_string());
        Ok(())
    }

    fn list(&mut self, run_id: &str) -> Result<Vec<(String, JournalEntry)>, String> {
        let run = self.run(run_id)?;
        Ok(run.order.iter().map(|k| (k.clone(), run.values[k].clone())).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zal-journal-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn run_ids_are_validated() {
        assert!(validate_run_id("deploy-2026.11_30").is_ok());
        for bad in ["", ".hidden", "a/b", "../x", "a b", &"x".repeat(129)] {
            assert!(validate_run_id(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn memory_store_shares_data_between_clones_and_refuses_rewrites() {
        let mut a = InMemoryJournalStore::new();
        let mut b = a.clone();
        a.put("r", "k#0", JournalEntry::new(json!(1))).unwrap();
        assert_eq!(b.get("r", "k#0").unwrap(), Some(JournalEntry::new(json!(1))));
        b.put("r", "k#0", JournalEntry::new(json!(1))).unwrap();
        assert!(b.put("r", "k#0", JournalEntry::new(json!(2))).is_err());
        assert_eq!(a.list("r").unwrap().len(), 1);
        assert_eq!(a.get("other", "k#0").unwrap(), None);
    }

    #[test]
    fn file_store_persists_in_order_and_survives_reopen() {
        let d = tmpdir("persist");
        let mut s = FileJournalStore::open(&d).unwrap();
        s.put("run1", "a#0", JournalEntry::new(json!({"ok": "x"}))).unwrap();
        s.put("run1", "b#0", JournalEntry::new(json!([1, 2]))).unwrap();
        let mut t = FileJournalStore::open(&d).unwrap();
        let keys: Vec<String> = t.list("run1").unwrap().into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["a#0", "b#0"]);
        assert_eq!(t.get("run1", "b#0").unwrap().unwrap().value, json!([1, 2]));
        assert!(t.put("run1", "a#0", JournalEntry::new(json!(0))).is_err());
        assert!(t.get("../escape", "a#0").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn file_store_drops_a_torn_last_line_and_rejects_damage_elsewhere() {
        let d = tmpdir("torn");
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("r.jsonl");
        std::fs::write(&p, "{\"key\":\"a#0\",\"value\":1}\n{\"key\":\"b#0\",\"val").unwrap();
        let mut s = FileJournalStore::open(&d).unwrap();
        assert_eq!(s.list("r").unwrap().len(), 1);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{\"key\":\"a#0\",\"value\":1}\n");
        s.put("r", "b#0", JournalEntry::new(json!(2))).unwrap();
        assert_eq!(FileJournalStore::open(&d).unwrap().list("r").unwrap().len(), 2);

        std::fs::write(d.join("bad.jsonl"), "garbage\n{\"key\":\"a#0\",\"value\":1}\n").unwrap();
        let e = FileJournalStore::open(&d).unwrap().list("bad").unwrap_err();
        assert!(e.contains("line 1 is damaged"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
