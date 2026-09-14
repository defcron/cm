use anyhow::{Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fs::{File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

/// Per-thread persisted state. Deliberately tiny: cm never keeps the
/// transcript locally, only the upstream conversation id for each named
/// thread - the Mirror server is the source of truth for history.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct StateFile {
    #[serde(default)]
    threads: HashMap<String, ThreadState>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ThreadState {
    pub conversation_id: Option<String>,
}

fn state_path(state_dir: &Path) -> PathBuf {
    state_dir.join("state.json")
}

fn lock_path(state_dir: &Path, thread: &str) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    thread.hash(&mut hasher);
    let key = format!("{:016x}", hasher.finish());
    state_dir.join("locks").join(format!("{key}.lock"))
}

/// Hold an exclusive lock for one conversation thread. Different threads can
/// proceed concurrently while the same thread is serialized.
pub fn lock(state_dir: &Path, thread: &str) -> Result<File> {
    let locks_dir = state_dir.join("locks");
    std::fs::create_dir_all(&locks_dir)
        .with_context(|| format!("creating {}", locks_dir.display()))?;
    let file = OpenOptions::new()
        .create(true)
        // This file is only ever used as a flock() handle, never for its
        // content - explicit about not truncating an existing lock file on
        // open (there's nothing in it to preserve or clobber either way,
        // but flagging the previously-implicit default silences clippy's
        // suspicious_open_options lint and states the actual intent).
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path(state_dir, thread))
        .with_context(|| format!("creating thread lock in {}", locks_dir.display()))?;
    file.lock_exclusive()
        .with_context(|| format!("locking thread '{thread}'"))?;
    Ok(file)
}

impl StateFile {
    pub fn load(state_dir: &Path) -> Result<Self> {
        let path = state_path(state_dir);
        match std::fs::read_to_string(&path) {
            Ok(raw) => {
                serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self, state_dir: &Path) -> Result<()> {
        let path = state_path(state_dir);
        let raw = serde_json::to_string_pretty(self)?;

        // Use a uniquely-created tempfile in the same directory. A fixed
        // `.state.json.tmp` name allows concurrent cm processes to overwrite
        // each other's pending writes before rename().
        let mut tmp = NamedTempFile::new_in(state_dir)
            .with_context(|| format!("creating temporary state file in {}", state_dir.display()))?;
        std::io::Write::write_all(&mut tmp, raw.as_bytes())
            .with_context(|| "writing temporary state")?;
        tmp.as_file()
            .sync_all()
            .with_context(|| "flushing temporary state file")?;
        tmp.persist(&path)
            .map_err(|e| anyhow::anyhow!("replacing {}: {}", path.display(), e))?;
        // Ensure the directory entry update is durable where supported.
        if let Ok(dir) = File::open(state_dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    pub fn conversation_id(&self, thread: &str) -> Option<&str> {
        self.threads
            .get(thread)
            .and_then(|t| t.conversation_id.as_deref())
    }

    pub fn set_conversation_id(&mut self, thread: &str, id: String) {
        self.threads
            .entry(thread.to_string())
            .or_default()
            .conversation_id = Some(id);
    }

    pub fn clear(&mut self, thread: &str) {
        self.threads.remove(thread);
    }

    pub fn list_threads(&self) -> Vec<(&str, Option<&str>)> {
        let mut v: Vec<_> = self
            .threads
            .iter()
            .map(|(k, s)| (k.as_str(), s.conversation_id.as_deref()))
            .collect();
        v.sort_by_key(|(k, _)| k.to_string());
        v
    }
}

#[cfg(test)]
#[coverage(off)]
mod tests {
    use super::*;

    /// Serializes filesystem failure-path tests within this test process.
    static SAVE_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(unix)]
    #[test]
    fn save_ignores_a_failure_to_reopen_the_dir_for_the_final_fsync() {
        use std::os::unix::fs::PermissionsExt;
        // save()'s final "if let Ok(dir) = File::open(state_dir) { sync }"
        // step is a best-effort durability nicety and deliberately ignores
        // failure. Dropping the directory's own read bit (write+execute
        // only) still lets NamedTempFile::new_in/persist create and rename
        // the temp file (both only need write+execute on the directory),
        // but makes this final File::open(state_dir) probe itself fail
        // with EACCES - exercising the implicit-else path without
        // disturbing anything save() actually needs to succeed.
        let dir = tempfile::tempdir().unwrap();
        let _guard = SAVE_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o300)).unwrap();
        let result = StateFile::default().save(dir.path());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        // The overall save() call still succeeds - the missed fsync is
        // silently swallowed by design.
        result.unwrap();
    }

    #[test]
    fn state_path_is_state_json_under_the_dir() {
        assert_eq!(
            state_path(Path::new("/tmp/x")),
            Path::new("/tmp/x/state.json")
        );
    }

    #[test]
    fn lock_path_is_deterministic_and_differs_by_thread() {
        let dir = Path::new("/tmp/x");
        assert_eq!(lock_path(dir, "default"), lock_path(dir, "default"));
        assert_ne!(lock_path(dir, "default"), lock_path(dir, "work"));
        assert!(lock_path(dir, "default").starts_with(dir.join("locks")));
    }

    #[test]
    fn lock_surfaces_a_create_dir_all_failure() {
        let dir = tempfile::tempdir().unwrap();
        // A plain file where "locks" needs to be a directory makes
        // create_dir_all fail, exercising lock()'s first `?`.
        std::fs::write(dir.path().join("locks"), b"x").unwrap();
        let err = lock(dir.path(), "t").unwrap_err();
        assert!(err.to_string().contains("creating"));
    }

    #[cfg(unix)]
    #[test]
    fn lock_surfaces_an_open_failure_from_an_unwritable_locks_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("locks")).unwrap();
        std::fs::set_permissions(
            dir.path().join("locks"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        let result = lock(dir.path(), "t");
        // Restore permissions before any assertion/unwrap can bail out and
        // leave a read-only directory behind for tempdir's own Drop to clean up.
        std::fs::set_permissions(
            dir.path().join("locks"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let err = result.unwrap_err();
        assert!(err.to_string().contains("creating thread lock"));
    }

    #[test]
    fn lock_creates_the_locks_dir_and_can_be_reacquired_after_drop() {
        let dir = tempfile::tempdir().unwrap();
        {
            let _guard = lock(dir.path(), "t").unwrap();
            assert!(dir.path().join("locks").is_dir());
        }
        // Dropping the first guard releases the flock, so this must not block/fail.
        let _guard2 = lock(dir.path(), "t").unwrap();
    }

    #[test]
    fn different_threads_lock_independently() {
        let dir = tempfile::tempdir().unwrap();
        let _a = lock(dir.path(), "a").unwrap();
        let _b = lock(dir.path(), "b").unwrap();
    }

    #[test]
    fn load_with_no_file_yet_returns_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateFile::load(dir.path()).unwrap();
        assert!(state.list_threads().is_empty());
    }

    #[test]
    fn load_surfaces_a_non_notfound_read_error() {
        let dir = tempfile::tempdir().unwrap();
        // A directory in place of state.json makes read_to_string fail
        // with something other than NotFound (IsADirectory), exercising
        // load()'s `Err(e) => Err(e).with_context(...)` arm specifically
        // (as opposed to the NotFound-means-defaults arm just above it).
        std::fs::create_dir_all(state_path(dir.path())).unwrap();
        let err = StateFile::load(dir.path()).unwrap_err();
        assert!(err.to_string().contains("reading"));
    }

    #[test]
    fn load_rejects_malformed_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(state_path(dir.path()), b"not json").unwrap();
        assert!(StateFile::load(dir.path()).is_err());
    }

    #[test]
    fn save_then_load_round_trips_conversation_ids() {
        let _guard = SAVE_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let mut state = StateFile::load(dir.path()).unwrap();
        state.set_conversation_id("default", "conv-1".to_string());
        state.set_conversation_id("work", "conv-2".to_string());
        state.save(dir.path()).unwrap();

        let reloaded = StateFile::load(dir.path()).unwrap();
        assert_eq!(reloaded.conversation_id("default"), Some("conv-1"));
        assert_eq!(reloaded.conversation_id("work"), Some("conv-2"));
        assert_eq!(reloaded.conversation_id("missing"), None);
    }

    #[cfg(unix)]
    #[test]
    fn save_surfaces_a_tempfile_creation_failure_from_an_unwritable_dir() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = SAVE_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = StateFile::default().save(dir.path());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = result.unwrap_err();
        assert!(err.to_string().contains("creating temporary state file"));
    }

    #[cfg(unix)]
    #[test]
    fn save_surfaces_a_write_all_failure_when_rlimit_fsize_is_exceeded() {
        // Resource limits affect every thread, including the test harness's
        // redirected stdout. Run this fault injection in an isolated process
        // with piped output so other tests and log files remain writable.
        const CHILD: &str = "CM_RLIMIT_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "state::tests::save_surfaces_a_write_all_failure_when_rlimit_fsize_is_exceeded",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        // Force std::io::Write::write_all() to fail inside save() by
        // capping the process's RLIMIT_FSIZE to 0 bytes before writing and
        // making sure SIGXFSZ (which Unix sends - and, by default, dies to
        // - on that overrun) is ignored so the write returns EFBIG as a
        // normal error instead of killing the test process.
        let _guard = SAVE_GUARD.lock().unwrap_or_else(|e| e.into_inner());

        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        }

        let original = unsafe {
            let mut rlim: libc::rlimit = std::mem::zeroed();
            libc::getrlimit(libc::RLIMIT_FSIZE, &mut rlim);
            rlim
        };
        let zero = libc::rlimit {
            rlim_cur: 0,
            rlim_max: original.rlim_max,
        };
        let set_ok = unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &zero) == 0 };
        assert!(set_ok, "setrlimit(RLIMIT_FSIZE, 0) failed");

        let dir = tempfile::tempdir().unwrap();
        let result = StateFile::default().save(dir.path());

        // Restore the original limit before any assertion/unwrap can bail
        // out and leave every later test in this process unable to write
        // any file at all.
        unsafe {
            libc::setrlimit(libc::RLIMIT_FSIZE, &original);
        }

        let err = result.unwrap_err();
        assert!(err.to_string().contains("writing temporary state"));
    }

    #[test]
    fn save_surfaces_a_persist_failure_when_the_destination_is_a_directory() {
        let _guard = SAVE_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // Can't rename a file onto an existing directory - exercises
        // save()'s `tmp.persist(&path).map_err(...)` arm.
        std::fs::create_dir_all(state_path(dir.path())).unwrap();
        let err = StateFile::default().save(dir.path()).unwrap_err();
        assert!(err.to_string().contains("replacing"));
    }

    #[test]
    fn set_conversation_id_overwrites_the_previous_one() {
        let mut state = StateFile::default();
        state.set_conversation_id("t", "first".to_string());
        state.set_conversation_id("t", "second".to_string());
        assert_eq!(state.conversation_id("t"), Some("second"));
    }

    #[test]
    fn clear_removes_a_thread_and_is_a_no_op_when_absent() {
        let mut state = StateFile::default();
        state.set_conversation_id("t", "id".to_string());
        state.clear("t");
        assert_eq!(state.conversation_id("t"), None);
        state.clear("never-existed"); // must not panic
    }

    #[test]
    fn list_threads_is_sorted_by_name() {
        let mut state = StateFile::default();
        state.set_conversation_id("zeta", "z".to_string());
        state.set_conversation_id("alpha", "a".to_string());
        assert_eq!(
            state.list_threads(),
            vec![("alpha", Some("a")), ("zeta", Some("z"))]
        );
    }

    #[test]
    fn list_threads_reports_new_threads_with_no_id_yet() {
        // ThreadState::default() has conversation_id: None - reachable in
        // practice if a thread is ever inserted without going through
        // set_conversation_id; exercised directly here for that branch.
        let mut state = StateFile::default();
        state
            .threads
            .insert("brand-new".to_string(), ThreadState::default());
        assert_eq!(state.list_threads(), vec![("brand-new", None)]);
    }
}
