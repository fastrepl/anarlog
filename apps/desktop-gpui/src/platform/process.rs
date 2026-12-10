//! Child processes. A Windows release build has no console, so a console program it starts
//! without `CREATE_NO_WINDOW` opens a console window of its own.

use std::ffi::OsStr;

#[expect(
    clippy::disallowed_methods,
    reason = "the one place children are created"
)]
pub fn command(program: impl AsRef<OsStr>) -> std::process::Command {
    #[cfg_attr(not(windows), expect(unused_mut))]
    let mut command = std::process::Command::new(program);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        &mut command,
        windows::Win32::System::Threading::CREATE_NO_WINDOW.0,
    );
    command
}

pub fn async_command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    command(program).into()
}

/// Writes an executable script from a child process. A process another test spawns holds
/// copies of this process's descriptors until it execs, so a script written here could still
/// be open for writing when the test runs it, and running it would fail with ETXTBSY.
#[cfg(all(test, unix))]
pub fn write_test_script(path: &std::path::Path, contents: &str) {
    let written = command("/bin/sh")
        .args([
            "-c",
            r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#,
            "sh",
            contents,
        ])
        .arg(path)
        .status()
        .unwrap();
    assert!(written.success(), "could not write {}", path.display());
}
