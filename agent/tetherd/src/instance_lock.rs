use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct InstanceMetadata {
    pub pid: u32,
    pub device_id: Option<String>,
    pub state_dir: Option<String>,
    pub lock_path: String,
    pub executable: Option<String>,
    pub started_at_unix_ms: u64,
    pub instance_id: String,
}

#[derive(Debug)]
pub(crate) enum InstanceLockError {
    AlreadyLocked {
        lock_path: PathBuf,
        holder: Option<Box<InstanceMetadata>>,
    },
    Io {
        path: PathBuf,
        message: String,
    },
}

impl InstanceLockError {
    pub(crate) fn is_already_locked(&self) -> bool {
        matches!(self, Self::AlreadyLocked { .. })
    }

    pub(crate) fn diagnostic_message(&self) -> String {
        match self {
            Self::AlreadyLocked { lock_path, holder } => {
                let holder_desc = holder.as_ref().map_or_else(
                    || "holder_pid=unknown".to_owned(),
                    |meta| format!("holder_pid={}", meta.pid),
                );
                format!(
                    "TETHERPLANE_INSTANCE_LOCKED path={} {}",
                    lock_path.display(),
                    holder_desc
                )
            }
            Self::Io { path, message } => format!(
                "failed to acquire instance lock {}: {message}",
                path.display()
            ),
        }
    }
}

struct LockEntry {
    _file: File,
    meta_path: PathBuf,
}

impl Drop for LockEntry {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.meta_path);
    }
}

pub(crate) struct InstanceLock {
    // Owning these guards keeps the OS locks held for the runtime lifetime.
    #[cfg_attr(not(test), allow(dead_code, reason = "RAII lock ownership"))]
    entries: Vec<LockEntry>,
}

impl InstanceLock {
    pub(crate) fn acquire(
        state_dir: Option<&Path>,
        extra_lock_path: Option<&Path>,
        device_id: Option<&str>,
    ) -> Result<Self, InstanceLockError> {
        let mut specs: Vec<(PathBuf, PathBuf)> = Vec::new();
        if let Some(dir) = state_dir {
            fs::create_dir_all(dir).map_err(|error| InstanceLockError::Io {
                path: dir.to_path_buf(),
                message: error.to_string(),
            })?;
            specs.push((
                dir.join("tetherd.instance.lock"),
                dir.join("tetherd.instance.json"),
            ));
        }
        if let Some(extra) = extra_lock_path {
            if let Some(parent) = extra.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent).map_err(|error| InstanceLockError::Io {
                    path: parent.to_path_buf(),
                    message: error.to_string(),
                })?;
            }
            let meta = PathBuf::from(format!("{}.json", extra.display()));
            specs.push((extra.to_path_buf(), meta));
        }

        let mut seen_canonical: Vec<PathBuf> = Vec::new();
        let mut entries = Vec::new();
        let instance_id = format!("inst_{}", Uuid::new_v4().as_simple());
        let executable = std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        let state_dir_str = state_dir.map(|p| p.to_string_lossy().into_owned());
        let started_at_unix_ms = now_unix_ms();

        for (lock_path, meta_path) in specs {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
                .map_err(|error| InstanceLockError::Io {
                    path: lock_path.clone(),
                    message: error.to_string(),
                })?;

            let canonical = fs::canonicalize(&lock_path).unwrap_or_else(|_| lock_path.clone());
            if seen_canonical.iter().any(|existing| existing == &canonical) {
                continue;
            }

            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    let holder = read_metadata(&meta_path).map(Box::new);
                    return Err(InstanceLockError::AlreadyLocked { lock_path, holder });
                }
                Err(TryLockError::Error(error)) => {
                    return Err(InstanceLockError::Io {
                        path: lock_path,
                        message: error.to_string(),
                    });
                }
            }

            let metadata = InstanceMetadata {
                pid: std::process::id(),
                device_id: device_id.map(ToOwned::to_owned),
                state_dir: state_dir_str.clone(),
                lock_path: canonical.to_string_lossy().into_owned(),
                executable: executable.clone(),
                started_at_unix_ms,
                instance_id: instance_id.clone(),
            };
            write_metadata_atomic(&meta_path, &metadata)?;
            seen_canonical.push(canonical);
            entries.push(LockEntry {
                _file: file,
                meta_path,
            });
        }

        Ok(Self { entries })
    }

    #[cfg(test)]
    pub(crate) fn lock_count(&self) -> usize {
        self.entries.len()
    }
}

fn read_metadata(path: &Path) -> Option<InstanceMetadata> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<InstanceMetadata>(&raw).ok()
}

fn write_metadata_atomic(path: &Path, meta: &InstanceMetadata) -> Result<(), InstanceLockError> {
    let encoded = serde_json::to_vec_pretty(meta).map_err(|error| InstanceLockError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temp = parent.join(format!(".instance-meta.{}.tmp", Uuid::new_v4().as_simple()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|error| InstanceLockError::Io {
            path: temp.clone(),
            message: error.to_string(),
        })?;
    if let Err(error) = file.write_all(&encoded).and_then(|()| file.flush()) {
        let _ = fs::remove_file(&temp);
        return Err(InstanceLockError::Io {
            path: temp,
            message: error.to_string(),
        });
    }
    drop(file);
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(InstanceLockError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        });
    }
    Ok(())
}

fn now_unix_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "tether-lock-unit-{label}-{}-{}",
                std::process::id(),
                Uuid::new_v4().as_simple()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn canonical_duplicate_lock_paths_deduplicate_without_self_deadlock() {
        let dir = TempDir::new("dedup");
        let state_lock = dir.0.join("tetherd.instance.lock");
        let guard = InstanceLock::acquire(Some(&dir.0), Some(&state_lock), Some("Leno"))
            .expect("matching canonical state and extra lock paths must deduplicate");
        assert_eq!(guard.lock_count(), 1);
        let second = InstanceLock::acquire(Some(&dir.0), None, Some("Leno"));
        assert!(matches!(
            second,
            Err(InstanceLockError::AlreadyLocked { .. })
        ));
        drop(guard);
        assert!(!dir.0.join("tetherd.instance.json").exists());
    }
}
