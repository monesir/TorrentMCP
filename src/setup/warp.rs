//! Optional WARP enrollment for the bundled search transport.
use crate::{
    SearchError,
    sources::search_warp::{profile_path, runtime_program, verify_live},
};
use std::{
    fs::{self, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, time::timeout};

pub const TERMS_URL: &str = "https://www.cloudflare.com/application/terms/";
const ACCOUNT: &str = "wgcf-account.toml";
const ENROLLMENT_TIMEOUT: Duration = Duration::from_secs(45);

pub struct WarpSetup {
    registrar: PathBuf,
    proxy: PathBuf,
    profile: PathBuf,
}

impl WarpSetup {
    pub fn new(executable: &Path) -> Result<Self, SearchError> {
        let profile = profile_path()
            .ok_or_else(|| error("WARP profile is disabled or its location is unavailable"))?;
        let bundled = |name| {
            runtime_program(executable, name)
                .ok_or_else(|| error("Cannot locate the bundled WARP tools"))
        };
        let proxy = bundled("wireproxy")?;
        if !proxy.is_file() {
            return Err(error("Bundled wireproxy is missing"));
        }
        Ok(Self {
            registrar: bundled("wgcf")?,
            proxy,
            profile: std::path::absolute(profile)?,
        })
    }

    pub fn profile(&self) -> &Path {
        &self.profile
    }

    pub fn needs_registration(&self) -> bool {
        matches!(self.profile.symlink_metadata(), Err(error) if error.kind() == ErrorKind::NotFound)
    }

    pub fn has_registrar(&self) -> bool {
        self.registrar.is_file()
    }

    /// Inspect an existing profile even without registration consent. An
    /// absent profile always needs explicit consent before wgcf is run.
    pub async fn enable(&self, terms_accepted: bool) -> Result<(), SearchError> {
        if !self.needs_registration() {
            return verify_live(&self.proxy, &self.profile).await.map_err(error);
        }
        if !terms_accepted {
            return Err(error("Accept Cloudflare's terms to register a WARP device"));
        }
        if !self.has_registrar() {
            return Err(error("Bundled wgcf is missing"));
        }
        let parent = self
            .profile
            .parent()
            .ok_or_else(|| error("Invalid WARP profile path"))?;
        fs::create_dir_all(parent)?;
        let mut registration_name = self
            .profile
            .file_name()
            .ok_or_else(|| error("Invalid WARP profile name"))?
            .to_os_string();
        registration_name.push(".registration");
        let registration = parent.join(registration_name);
        create_registration_directory(&registration)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(registration.join("setup.lock"))?;
        lock.try_lock()
            .map_err(|_| error("Another setup is registering this WARP profile"))?;

        // A concurrent setup can finish between the initial check and the lock.
        if !self.needs_registration() {
            return verify_live(&self.proxy, &self.profile).await.map_err(error);
        }
        if !registration.join(ACCOUNT).try_exists()? {
            let mut register = self.registrar_command(&registration);
            register.args(["register", "--accept-tos", "--name", "TorrentX Search"]);
            run_registrar(register, "register").await?;
        }
        let staged = tempfile::NamedTempFile::new_in(parent)?;
        let mut generate = self.registrar_command(&registration);
        generate.args(["generate", "--profile"]).arg(staged.path());
        run_registrar(generate, "generate").await?;
        let length = staged.as_file().metadata()?.len();
        if length == 0 || length > 32 * 1024 {
            return Err(error("wgcf generated an empty or oversized WARP profile"));
        }
        verify_live(&self.proxy, staged.path())
            .await
            .map_err(error)?;
        staged.as_file().sync_all()?;
        staged
            .persist_noclobber(&self.profile)
            .map_err(|failure| failure.error)?;
        Ok(())
    }

    fn registrar_command(&self, directory: &Path) -> Command {
        let mut command = Command::new(&self.registrar);
        command
            .current_dir(directory)
            .arg("--config")
            .arg(ACCOUNT)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // Keep an existing wgcf user's identity and license out of this run.
        for (name, _) in std::env::vars_os() {
            if name
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("WGCF_")
            {
                command.env_remove(name);
            }
        }
        #[cfg(windows)]
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        command
    }
}

fn create_registration_directory(path: &Path) -> Result<(), SearchError> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.recursive(false).create(path) {
        Ok(()) => Ok(()),
        Err(error)
            if error.kind() == ErrorKind::AlreadyExists && path.symlink_metadata()?.is_dir() =>
        {
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

async fn run_registrar(mut command: Command, operation: &str) -> Result<(), SearchError> {
    let status = timeout(ENROLLMENT_TIMEOUT, command.status())
        .await
        .map_err(|_| error(format!("wgcf {operation} timed out; retry WARP setup")))??;
    if !status.success() {
        return Err(error(format!(
            "wgcf {operation} failed with {status}; retry WARP setup"
        )));
    }
    Ok(())
}

fn error(message: impl Into<String>) -> SearchError {
    SearchError::Runtime(message.into())
}
