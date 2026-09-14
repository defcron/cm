use anyhow::{Context, Result};
use directories::ProjectDirs;
use std::path::PathBuf;

/// Runtime prompt templates loaded from external configuration.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Prompts {
    pub exec: String,
}

impl Prompts {
    pub fn load(state_dir: &std::path::Path) -> Result<Self> {
        let path = state_dir.join("prompts.yaml");
        if let Ok(raw) = std::fs::read_to_string(&path) {
            return serde_yaml::from_str(&raw)
                .with_context(|| format!("parsing {}", path.display()));
        }
        serde_yaml::from_str(DEFAULT_PROMPTS_YAML).context("parsing bundled prompts.yaml")
    }
}

const DEFAULT_PROMPTS_YAML: &str = include_str!("../prompts.yaml");

/// Resolved runtime configuration.
#[derive(Debug, Clone)]
pub struct Config {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub thread: String,
    pub stream: bool,
    pub state_dir: PathBuf,
}

fn load_dotenv_files(state_dir: &std::path::Path) {
    // Layered, lowest priority first: dotenvy::from_path_iter never
    // overrides variables already set in the process environment, but later
    // calls here can still fill in gaps left by earlier ones since each
    // call only sets what's still unset.
    let _ = dotenvy::from_path(state_dir.join(".env"));
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let _ = dotenvy::from_path(dir.join(".env"));
    }
    // cwd .env last so it wins among the file-based sources (still never
    // overrides a variable that was already set in the real environment).
    let _ = dotenvy::dotenv();
}

fn default_state_dir() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("CM_STATE_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let proj = ProjectDirs::from("net", "eternalvoid", "cm")
        .context("could not determine a home directory for cm's state")?;
    Ok(proj.data_dir().to_path_buf())
}

fn non_empty(v: std::result::Result<String, std::env::VarError>) -> Option<String> {
    v.ok().filter(|s| !s.trim().is_empty())
}

/// Resolves which bearer token to send to Mirror, in priority order:
/// 1. `CM_API_KEY` - cm-specific override, in case you want cm to use a
///    different key than the rest of Mirror.
/// 2. `MIRROR_API_KEY` - the same env var the Mirror server itself reads
///    (`apps/server/src/security.ts` `configuredApiKeys()`), so a `.env`
///    shared between the server and cm just works with no duplication.
/// 3. `MIRROR_API_KEYS` - Mirror's comma-separated multi-key variant; any
///    one of the listed keys is valid, so we just take the first non-empty
///    entry.
/// 4. `OPENAI_API_KEY` - last-resort fallback for setups that only ever
///    configured an OpenAI-style key and never bothered with a
///    Mirror-specific one.
fn resolve_api_key() -> Option<String> {
    non_empty(std::env::var("CM_API_KEY"))
        .or_else(|| non_empty(std::env::var("MIRROR_API_KEY")))
        .or_else(|| {
            non_empty(std::env::var("MIRROR_API_KEYS")).and_then(|raw| {
                raw.split(',')
                    .map(|s| s.trim())
                    .find(|s| !s.is_empty())
                    .map(|s| s.to_string())
            })
        })
        .or_else(|| non_empty(std::env::var("OPENAI_API_KEY")))
}

impl Config {
    pub fn load() -> Result<Self> {
        // We need the state dir before we can look for a .env inside it, but
        // CM_STATE_DIR itself might only be set by a .env in the cwd - so
        // resolve cwd's .env first with a throwaway pass, then the real one.
        let _ = dotenvy::dotenv();
        let state_dir = default_state_dir()?;
        std::fs::create_dir_all(&state_dir)
            .with_context(|| format!("creating state dir {}", state_dir.display()))?;
        load_dotenv_files(&state_dir);

        let base_url = std::env::var("CM_BASE_URL")
            .unwrap_or_else(|_| "http://localhost:8799".to_string())
            .trim_end_matches('/')
            .to_string();
        let api_key = resolve_api_key();
        let model = std::env::var("CM_MODEL").unwrap_or_else(|_| "auto".to_string());
        let thread = std::env::var("CM_THREAD").unwrap_or_else(|_| "default".to_string());
        let stream = std::env::var("CM_STREAM")
            .map(|v| !matches!(v.as_str(), "0" | "false" | "no"))
            .unwrap_or(true);

        Ok(Config {
            base_url,
            api_key,
            model,
            thread,
            stream,
            state_dir,
        })
    }
}

#[cfg(test)]
#[coverage(off)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Every test in this module mutates real process env vars (the thing
    // under test), so they must not run concurrently with each other -
    // std::env::set_var/remove_var races across threads otherwise. `cargo
    // test` runs tests in a thread pool by default, hence this mutex.
    static ENV_GUARD: Mutex<()> = Mutex::new(());

    // std::env::set_var/remove_var are `unsafe` as of edition 2024 (a
    // process's environment isn't synchronized against concurrent readers
    // in other threads/libraries) - these tests already serialize access
    // via ENV_GUARD above, so wrapping here documents that precondition in
    // one place instead of an `unsafe {}` at every call site below.
    fn set_var(key: &str, value: impl AsRef<std::ffi::OsStr>) {
        unsafe { std::env::set_var(key, value) };
    }
    fn remove_var(key: &str) {
        unsafe { std::env::remove_var(key) };
    }

    fn clear_all_key_vars() {
        for var in [
            "CM_API_KEY",
            "MIRROR_API_KEY",
            "MIRROR_API_KEYS",
            "OPENAI_API_KEY",
        ] {
            remove_var(var);
        }
    }

    #[test]
    fn non_empty_filters_blank_and_missing_values() {
        assert_eq!(
            non_empty(Ok("value".to_string())),
            Some("value".to_string())
        );
        assert_eq!(non_empty(Ok("   ".to_string())), None);
        assert_eq!(non_empty(Err(std::env::VarError::NotPresent)), None);
    }

    #[test]
    fn resolve_api_key_prefers_cm_api_key_over_everything() {
        let _guard = ENV_GUARD.lock().unwrap();
        clear_all_key_vars();
        set_var("CM_API_KEY", "cm-key");
        set_var("MIRROR_API_KEY", "mirror-key");
        assert_eq!(resolve_api_key(), Some("cm-key".to_string()));
        clear_all_key_vars();
    }

    #[test]
    fn resolve_api_key_falls_back_to_mirror_api_key() {
        let _guard = ENV_GUARD.lock().unwrap();
        clear_all_key_vars();
        set_var("MIRROR_API_KEY", "mirror-key");
        assert_eq!(resolve_api_key(), Some("mirror-key".to_string()));
        clear_all_key_vars();
    }

    #[test]
    fn resolve_api_key_falls_back_to_first_nonempty_mirror_api_keys_entry() {
        let _guard = ENV_GUARD.lock().unwrap();
        clear_all_key_vars();
        set_var("MIRROR_API_KEYS", " , key-two,key-three");
        assert_eq!(resolve_api_key(), Some("key-two".to_string()));
        clear_all_key_vars();
    }

    #[test]
    fn resolve_api_key_falls_back_to_openai_api_key_last() {
        let _guard = ENV_GUARD.lock().unwrap();
        clear_all_key_vars();
        set_var("OPENAI_API_KEY", "openai-key");
        assert_eq!(resolve_api_key(), Some("openai-key".to_string()));
        clear_all_key_vars();
    }

    #[test]
    fn resolve_api_key_is_none_when_nothing_is_set() {
        let _guard = ENV_GUARD.lock().unwrap();
        clear_all_key_vars();
        assert_eq!(resolve_api_key(), None);
    }

    #[test]
    fn resolve_api_key_treats_a_blank_value_as_unset() {
        // non_empty()'s own filter (as opposed to the MIRROR_API_KEYS
        // comma-split closure's separate empty-entry check) needs a var
        // that is explicitly *set* but blank/whitespace-only to exercise
        // its "filtered out" arm directly, distinct from the var simply
        // being absent (VarError, covered by the test above).
        let _guard = ENV_GUARD.lock().unwrap();
        clear_all_key_vars();
        set_var("CM_API_KEY", "   ");
        set_var("MIRROR_API_KEY", "real-key");
        assert_eq!(resolve_api_key(), Some("real-key".to_string()));
        clear_all_key_vars();
    }

    #[test]
    fn default_state_dir_falls_back_to_project_dirs_when_unset() {
        let _guard = ENV_GUARD.lock().unwrap();
        remove_var("CM_STATE_DIR");
        let dir = default_state_dir().unwrap();
        // Platform-dependent exact path (see ProjectDirs), but it must be
        // rooted under this app's own identifier, not empty/arbitrary.
        assert!(dir.to_string_lossy().contains("cm"));
    }

    #[test]
    fn default_state_dir_honors_cm_state_dir_override() {
        let _guard = ENV_GUARD.lock().unwrap();
        set_var("CM_STATE_DIR", "/tmp/cm-state-dir-test");
        assert_eq!(
            default_state_dir().unwrap(),
            PathBuf::from("/tmp/cm-state-dir-test")
        );
        remove_var("CM_STATE_DIR");
    }

    #[test]
    fn prompts_load_falls_back_to_the_bundled_default_when_no_file_exists() {
        let dir = tempfile::tempdir().unwrap();
        let prompts = Prompts::load(dir.path()).unwrap();
        assert!(!prompts.exec.is_empty());
    }

    #[test]
    fn prompts_load_prefers_a_state_dir_override() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("prompts.yaml"),
            "exec: \"custom {shell} prompt\"\n",
        )
        .unwrap();
        let prompts = Prompts::load(dir.path()).unwrap();
        assert_eq!(prompts.exec, "custom {shell} prompt");
    }

    #[test]
    fn prompts_load_rejects_malformed_override_yaml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("prompts.yaml"), "not: [valid: yaml").unwrap();
        assert!(Prompts::load(dir.path()).is_err());
    }

    /// Config::load() calls dotenvy::dotenv(), which reads a `.env` from
    /// the process's *current directory* - normally exactly what you want
    /// (a project-local .env), but it means these two tests would
    /// otherwise pick up this very crate's own real `.env` (checked in as
    /// an example/template, see .env's own header) when `cargo test` runs
    /// with the crate root as cwd. Run the actual load from an empty
    /// scratch directory instead, so these tests see only the env vars
    /// they themselves set - restoring the original cwd afterward since
    /// current-dir is itself process-global state.
    fn load_config_from_scratch_dir(dir: &std::path::Path) -> Result<Config> {
        let original_cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir).unwrap();
        let result = Config::load();
        std::env::set_current_dir(original_cwd).unwrap();
        result
    }

    #[test]
    fn config_load_reads_base_url_model_thread_and_stream_from_env() {
        let _guard = ENV_GUARD.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        clear_all_key_vars();
        set_var("CM_STATE_DIR", dir.path());
        set_var("CM_BASE_URL", "http://example.test:9000/");
        set_var("CM_MODEL", "gpt-test");
        set_var("CM_THREAD", "custom-thread");
        set_var("CM_STREAM", "false");
        set_var("CM_API_KEY", "test-key");

        let cfg = load_config_from_scratch_dir(dir.path()).unwrap();
        assert_eq!(cfg.base_url, "http://example.test:9000");
        assert_eq!(cfg.model, "gpt-test");
        assert_eq!(cfg.thread, "custom-thread");
        assert!(!cfg.stream);
        assert_eq!(cfg.api_key, Some("test-key".to_string()));

        for var in [
            "CM_STATE_DIR",
            "CM_BASE_URL",
            "CM_MODEL",
            "CM_THREAD",
            "CM_STREAM",
        ] {
            remove_var(var);
        }
        clear_all_key_vars();
    }

    #[test]
    fn config_load_surfaces_a_create_dir_all_failure_for_the_state_dir() {
        let _guard = ENV_GUARD.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        // A regular file where a path *component* needs to be a directory
        // makes std::fs::create_dir_all fail (ENOTDIR) - forces
        // Config::load's `create_dir_all(&state_dir)?` error path.
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        clear_all_key_vars();
        set_var("CM_STATE_DIR", blocker.join("state"));
        let err = load_config_from_scratch_dir(dir.path()).unwrap_err();
        assert!(err.to_string().contains("creating state dir"));
        remove_var("CM_STATE_DIR");
    }

    #[test]
    fn config_load_defaults_when_nothing_is_set() {
        let _guard = ENV_GUARD.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        clear_all_key_vars();
        set_var("CM_STATE_DIR", dir.path());
        for var in ["CM_BASE_URL", "CM_MODEL", "CM_THREAD", "CM_STREAM"] {
            remove_var(var);
        }

        let cfg = load_config_from_scratch_dir(dir.path()).unwrap();
        assert_eq!(cfg.base_url, "http://localhost:8799");
        assert_eq!(cfg.model, "auto");
        assert_eq!(cfg.thread, "default");
        assert!(cfg.stream);
        assert_eq!(cfg.api_key, None);

        remove_var("CM_STATE_DIR");
    }
}
