use std::{
    env, fs,
    fs::{DirBuilder, OpenOptions},
    io::ErrorKind,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// 每个工作区有自己的目录。每个任务用独立文件记录置顶状态。
pub struct Pins {
    directory: PathBuf,
}

impl Pins {
    pub fn new(workspace: &Path) -> Result<Self> {
        let data = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::home_dir().map(|home| home.join(".local/share")))
            .context("Could not locate the XDG data directory")?;
        let workspace_key = Sha256::digest(workspace.as_os_str().as_encoded_bytes());
        Ok(Self {
            directory: data
                .join("vscode-task/pins")
                .join(format!("{workspace_key:x}")),
        })
    }

    pub fn contains(&self, label: &str) -> Result<bool> {
        let path = self.path(label);
        path.try_exists()
            .with_context(|| format!("Could not read pin for {label:?}"))
    }

    pub fn set(&self, label: &str, pinned: bool) -> Result<()> {
        let path = self.path(label);
        if pinned {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.directory)
                .with_context(|| format!("Could not create {}", self.directory.display()))?;
            match OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(_) => Ok(()),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
                Err(error) => Err(error).with_context(|| format!("Could not pin {label:?}")),
            }
        } else {
            match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error).with_context(|| format!("Could not unpin {label:?}")),
            }
        }
    }

    fn path(&self, label: &str) -> PathBuf {
        self.directory.join(format!("{:x}", Sha256::digest(label)))
    }
}
