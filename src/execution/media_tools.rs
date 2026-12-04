//! Resolve installed or bundled FFmpeg executables.
use std::path::{Path, PathBuf};

pub(crate) fn locate(name: &str, explicit: Option<&Path>, skill: &Path) -> Option<PathBuf> {
    let basename = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    explicit
        .filter(|path| path.is_file())
        .map(Path::to_path_buf)
        .or_else(|| {
            skill
                .ancestors()
                .nth(2)
                .map(|root| root.join("runtime/media").join(&basename))
                .filter(|path| path.is_file())
        })
        .or_else(|| {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|path| path.join(&basename))
                .find(|path| path.is_file())
        })
}
