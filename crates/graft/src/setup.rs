use std::{num::NonZero, path::PathBuf, sync::Arc, time::Duration};

#[cfg(not(target_arch = "wasm32"))]
use std::future::pending;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    local::fjall_storage::{FjallStorage, FjallStorageErr},
    remote::{RemoteConfig, RemoteErr},
    rt::runtime::Runtime,
};

#[derive(Debug, Deserialize, Serialize)]
pub struct GraftConfig {
    /// configuration for the Graft remote
    pub remote: RemoteConfig,

    /// the Graft data directory path
    pub data_dir: PathBuf,

    /// if set, specifies the autosync interval in seconds
    #[serde(default)]
    pub autosync: Option<NonZero<u64>>,
}

#[derive(Debug, Error)]
pub enum InitErr {
    #[error(transparent)]
    IoErr(#[from] std::io::Error),

    #[error(transparent)]
    Storage(#[from] FjallStorageErr),

    #[error(transparent)]
    Remote(#[from] RemoteErr),
}

/// An opinionated but simple setup method. Sets up a Tokio current thread
/// runtime on a background thread. Configures Graft using the provided config.
///
/// For more complex setups such as custom Tokio runtimes, it's recommended to
/// setup the Graft Runtime manually instead.
pub fn setup_graft(config: GraftConfig) -> Result<Runtime, InitErr> {
    let storage = Arc::new(FjallStorage::open(config.data_dir)?);
    setup_runtime(config.remote, storage, config.autosync)
}

/// Set up a Graft runtime with temporary local storage.
///
/// This is useful for `SQLite` extension loaders and other entry points where
/// durable state should come from a discovered `.graft/` repository rather than
/// a process-global default directory.
pub fn setup_graft_temporary(
    remote: RemoteConfig,
    autosync: Option<NonZero<u64>>,
) -> Result<Runtime, InitErr> {
    let storage = Arc::new(FjallStorage::open_temporary()?);
    setup_runtime(remote, storage, autosync)
}

/// Set up a Graft runtime whose on-disk Fjall storage opens lazily on first access.
pub fn setup_graft_lazy(config: GraftConfig) -> Result<Runtime, InitErr> {
    let tokio_handle = spawn_tokio_handle()?;
    let remote = Arc::new(config.remote.build()?);
    let autosync = config.autosync.map(|s| Duration::from_secs(s.get()));
    Ok(Runtime::new_lazy_path(
        tokio_handle,
        remote,
        config.data_dir,
        autosync,
    )?)
}

/// Set up a Graft runtime whose temporary Fjall storage opens lazily on first access.
pub fn setup_graft_temporary_lazy(
    remote: RemoteConfig,
    autosync: Option<NonZero<u64>>,
) -> Result<Runtime, InitErr> {
    let tokio_handle = spawn_tokio_handle()?;
    let remote = Arc::new(remote.build()?);
    let autosync = autosync.map(|s| Duration::from_secs(s.get()));
    Ok(Runtime::new_lazy_temporary(tokio_handle, remote, autosync)?)
}

fn spawn_tokio_handle() -> Result<tokio::runtime::Handle, InitErr> {
    // spin up a tokio current thread runtime in a new thread
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let tokio_handle = rt.handle().clone();
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::Builder::new()
        .name("graft-runtime".to_string())
        .spawn(move || {
            // run the tokio event loop in this thread
            rt.block_on(pending::<()>())
        })?;

    // Browser commands run on one Web Worker. Local repository operations are
    // synchronous; retaining the current-thread runtime keeps Handle::block_on
    // available without requiring SharedArrayBuffer or browser pthreads.
    #[cfg(target_arch = "wasm32")]
    std::mem::forget(rt);

    Ok(tokio_handle)
}

fn setup_runtime(
    remote: RemoteConfig,
    storage: Arc<FjallStorage>,
    autosync: Option<NonZero<u64>>,
) -> Result<Runtime, InitErr> {
    let tokio_handle = spawn_tokio_handle()?;
    let remote = Arc::new(remote.build()?);
    let autosync = autosync.map(|s| Duration::from_secs(s.get()));
    Ok(Runtime::new(tokio_handle, remote, storage, autosync))
}
