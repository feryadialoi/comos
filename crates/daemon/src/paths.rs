use std::path::{Path, PathBuf};

/// Where ComOS keeps its socket, database, lock and log. `$COMOS_HOME`, else `~/.comos`.
#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
}

impl Paths {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Paths { home: home.into() }
    }

    pub fn from_env() -> std::io::Result<Self> {
        if let Some(h) = std::env::var_os("COMOS_HOME").filter(|h| !h.is_empty()) {
            return Ok(Paths::new(h));
        }
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .ok_or_else(|| std::io::Error::other("neither COMOS_HOME nor HOME is set"))?;
        Ok(Paths::new(Path::new(&home).join(".comos")))
    }

    pub fn socket(&self) -> PathBuf {
        self.home.join("comosd.sock")
    }

    pub fn db(&self) -> PathBuf {
        self.home.join("comos.db")
    }

    pub fn lock(&self) -> PathBuf {
        self.home.join("comosd.lock")
    }

    pub fn config(&self) -> PathBuf {
        self.home.join("config.toml")
    }

    /// This daemon's mesh certificate and key.
    pub fn mesh(&self) -> PathBuf {
        self.home.join("mesh")
    }

    /// The MCP servers of the user's that a worker keeps, one file per worker.
    pub fn worker_mcp(&self, worker: &str) -> PathBuf {
        self.home.join("worker-mcp").join(format!("{worker}.json"))
    }

    pub fn log(&self) -> PathBuf {
        self.home.join("comosd.log")
    }

    /// Create the home dir with mode 0700.
    pub fn ensure_home(&self) -> std::io::Result<()> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.home)?;
        std::fs::set_permissions(&self.home, std::fs::Permissions::from_mode(0o700))
    }
}
