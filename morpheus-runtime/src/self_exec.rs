//! Resilient self-executable resolution for long-lived Morpheus processes.
//!
//! On Linux, when the running binary is atomically replaced (for example by
//! `morpheus update`, `cargo install`, or `mv`) or unlinked (`rm`),
//! `std::env::current_exe()` reads `/proc/self/exe` and returns a path ending
//! in `" (deleted)"`. Passing that path directly to `Command::new` fails with
//! `ENOENT`, and using it as an install destination in `morpheus update` would
//! write a literal `"... (deleted)"` file.

use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "linux")]
const PROC_SELF_EXE: &str = "/proc/self/exe";

/// Resolved target for re-executing the current Morpheus binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfExecutable {
    /// Executable path passed to [`Command::new`]. On Linux this may be
    /// `/proc/self/exe` when the original path on disk was replaced or
    /// unlinked.
    pub program: PathBuf,
    /// Optional clean `argv[0]` override (used on Unix when `program` is
    /// `/proc/self/exe` so child processes see the clean executable path).
    pub arg0: Option<PathBuf>,
}

impl SelfExecutable {
    /// Construct a [`Command`] for executing this binary, applying `arg0` on
    /// Unix when present.
    pub fn command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        #[cfg(unix)]
        if let Some(arg0) = &self.arg0 {
            use std::os::unix::process::CommandExt;
            cmd.arg0(arg0);
        }
        cmd
    }

    /// Human-readable executable path for diagnostics (prefers the clean
    /// `arg0` path over `/proc/self/exe`).
    pub fn display_path(&self) -> &Path {
        self.arg0.as_deref().unwrap_or(&self.program)
    }
}

/// Strip the Linux kernel's `" (deleted)"` suffix from an executable path when
/// present and non-empty after stripping.
pub fn strip_deleted_exe_suffix(path: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let bytes = path.as_os_str().as_bytes();
        let stripped = bytes.strip_suffix(b" (deleted)")?;
        if stripped.is_empty() {
            return None;
        }
        Some(PathBuf::from(OsString::from_vec(stripped.to_vec())))
    }

    #[cfg(not(unix))]
    {
        let text = path.to_str()?;
        let stripped = text.strip_suffix(" (deleted)")?;
        if stripped.is_empty() {
            return None;
        }
        Some(PathBuf::from(stripped))
    }
}

/// Sanitize a `std::env::current_exe()` path for on-disk path logic (such as
/// `morpheus update` install-destination resolution) so a replaced or unlinked
/// binary never resolves to a literal `"... (deleted)"` filename.
pub fn sanitize_deleted_exe_path(path: PathBuf) -> PathBuf {
    if !path.exists() {
        if let Some(clean) = strip_deleted_exe_suffix(&path) {
            return clean;
        }
    }
    path
}

/// Resolve a live executable target for spawning a child copy of the currently
/// running Morpheus process, surviving atomic replacement and (on Linux)
/// complete unlinking of the binary on disk without relying on `PATH`.
pub fn resolve_self_executable() -> std::io::Result<SelfExecutable> {
    #[cfg(target_os = "linux")]
    let proc_self_exe = Some(Path::new(PROC_SELF_EXE));
    #[cfg(not(target_os = "linux"))]
    let proc_self_exe: Option<&Path> = None;

    resolve_self_executable_from(std::env::current_exe(), proc_self_exe)
}

fn resolve_self_executable_from(
    current_exe: std::io::Result<PathBuf>,
    proc_self_exe: Option<&Path>,
) -> std::io::Result<SelfExecutable> {
    let live_proc_exe = proc_self_exe.filter(|path| path.exists());

    match current_exe {
        Ok(path) => {
            if !path.exists() {
                if let Some(clean) = strip_deleted_exe_suffix(&path) {
                    if let Some(proc_exe) = live_proc_exe {
                        return Ok(SelfExecutable {
                            program: proc_exe.to_path_buf(),
                            arg0: Some(clean),
                        });
                    }
                    return Ok(SelfExecutable {
                        program: clean,
                        arg0: None,
                    });
                }
                if let Some(proc_exe) = live_proc_exe {
                    return Ok(SelfExecutable {
                        program: proc_exe.to_path_buf(),
                        arg0: Some(path),
                    });
                }
            }
            Ok(SelfExecutable {
                program: path,
                arg0: None,
            })
        }
        Err(err) => {
            if let Some(proc_exe) = live_proc_exe {
                Ok(SelfExecutable {
                    program: proc_exe.to_path_buf(),
                    arg0: None,
                })
            } else {
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;

    #[test]
    fn strip_deleted_suffix_handles_deleted_and_normal_paths() {
        assert_eq!(
            strip_deleted_exe_suffix(Path::new("/usr/local/bin/morpheus (deleted)")),
            Some(PathBuf::from("/usr/local/bin/morpheus"))
        );
        assert_eq!(
            strip_deleted_exe_suffix(Path::new("/usr/local/bin/morpheus")),
            None
        );
        assert_eq!(strip_deleted_exe_suffix(Path::new(" (deleted)")), None);
    }

    #[test]
    fn sanitize_deleted_exe_path_strips_only_when_missing() {
        let dir = temp_dir("sanitize-exe");
        let missing_deleted = dir.join("morpheus (deleted)");
        assert_eq!(
            sanitize_deleted_exe_path(missing_deleted),
            dir.join("morpheus")
        );

        let literal_file = dir.join("literal (deleted)");
        std::fs::write(&literal_file, b"ok").unwrap();
        assert_eq!(
            sanitize_deleted_exe_path(literal_file.clone()),
            literal_file
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_uses_proc_self_exe_with_clean_arg0_when_deleted() {
        let dir = temp_dir("resolve-deleted-proc");
        let fake_proc = dir.join("proc_self_exe");
        std::fs::write(&fake_proc, b"elf").unwrap();

        let deleted = dir.join("morpheus (deleted)");
        let resolved =
            resolve_self_executable_from(Ok(deleted), Some(fake_proc.as_path())).unwrap();
        assert_eq!(resolved.program, fake_proc);
        assert_eq!(resolved.arg0, Some(dir.join("morpheus")));
        assert_eq!(resolved.display_path(), dir.join("morpheus").as_path());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_falls_back_to_stripped_path_when_proc_unavailable() {
        let dir = temp_dir("resolve-deleted-fallback");
        let replaced = dir.join("morpheus");
        std::fs::write(&replaced, b"elf").unwrap();
        let deleted = dir.join("morpheus (deleted)");
        let missing_proc = dir.join("no_proc_self_exe");

        let resolved =
            resolve_self_executable_from(Ok(deleted), Some(missing_proc.as_path())).unwrap();
        assert_eq!(resolved.program, replaced);
        assert_eq!(resolved.arg0, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_keeps_live_exe_path_when_present() {
        let dir = temp_dir("resolve-live");
        let bin = dir.join("morpheus");
        std::fs::write(&bin, b"elf").unwrap();
        let fake_proc = dir.join("proc_self_exe");
        std::fs::write(&fake_proc, b"elf").unwrap();

        let resolved =
            resolve_self_executable_from(Ok(bin.clone()), Some(fake_proc.as_path())).unwrap();
        assert_eq!(resolved.program, bin);
        assert_eq!(resolved.arg0, None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
