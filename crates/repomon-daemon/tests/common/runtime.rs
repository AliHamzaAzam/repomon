//! Test-only context construction. Socket paths are private even when ambient config is production.
use repomon_core::{Config, Store};
use repomon_daemon::Ctx;
use std::path::PathBuf;
use std::sync::Arc;

pub struct TestCtx;

/// Give this test process a home directory of its own, once, before its first daemon is built.
///
/// A daemon reads the user's agent state from under the home directory: Claude and Codex
/// transcripts, plugin and skill settings, the usage ledger. With the developer's real home that
/// made a test's speed depend on how much history they have, and let tests write into their real
/// data directory. Ambient overrides that would point back outside are dropped; a test that sets
/// one itself afterwards still wins.
fn isolate_home() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("home-{}", std::process::id()));
        // A process id comes round again; never inherit an earlier run's files.
        let _ = std::fs::remove_dir_all(&home);
        let data = home.join("data");
        std::fs::create_dir_all(&data).expect("create the test home and data dir");
        // Set before any daemon thread of this process exists to read it.
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("REPOMON_DATA_DIR", &data);
            for ambient in [
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_CACHE_HOME",
                "XDG_STATE_HOME",
                "CLAUDE_CONFIG_DIR",
                "CODEX_HOME",
            ] {
                std::env::remove_var(ambient);
            }
        }
    });
}

#[allow(dead_code)]
impl TestCtx {
    pub fn create(store: Store, config: Config, db: Option<PathBuf>) -> Arc<Ctx> {
        Self::build(store, config, db, None, None)
    }
    pub fn new_with_config_path(
        store: Store,
        config: Config,
        db: Option<PathBuf>,
        path: PathBuf,
    ) -> Arc<Ctx> {
        Self::build(store, config, db, Some(path), None)
    }
    pub fn new_with_paths(
        store: Store,
        config: Config,
        db: Option<PathBuf>,
        path: PathBuf,
        notes: PathBuf,
    ) -> Arc<Ctx> {
        Self::build(store, config, db, Some(path), Some(notes))
    }
    fn build(
        store: Store,
        mut config: Config,
        db: Option<PathBuf>,
        path: Option<PathBuf>,
        notes: Option<PathBuf>,
    ) -> Arc<Ctx> {
        #[cfg(unix)]
        {
            isolate_home();
            let backend = Arc::new(repomon_core::TmuxRuntime::isolated(
                config.tmux_session.clone(),
            ));
            let root = backend.socket_path().parent().unwrap().to_path_buf();
            let defaults = Config::default();
            if config.repomind.home == defaults.repomind.home {
                config.repomind.home = root.join("repomind").to_string_lossy().into_owned();
            }
            if config.repomind.basic_memory_config.is_none() {
                config.repomind.basic_memory_config = Some(
                    root.join("basic-memory.json")
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            Ctx::new_with_backend(
                store,
                config,
                db,
                path.unwrap_or_else(|| root.join("config.toml")),
                notes.unwrap_or_else(|| root.join("notes")),
                backend,
            )
        }
        #[cfg(not(unix))]
        {
            let _ = &mut config;
            Ctx::new_with_paths(
                store,
                config,
                db,
                path.unwrap_or_else(repomon_core::config::config_path),
                notes.unwrap_or_else(|| repomon_core::config::data_dir().join("notes")),
            )
        }
    }
}
