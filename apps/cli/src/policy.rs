use std::path::Path;

use anlg_storage::local_path;

use crate::{Args, Error, Result, db};

const OUTPUT_ELSEWHERE: &str = "Your organization keeps Anarlog on this computer. Choose an output file on one of this computer's own drives.";
pub(crate) const RECORDING_ELSEWHERE: &str = "Your organization keeps Anarlog on this computer. Copy the recording to one of this computer's own drives first.";

pub(crate) fn is_device_only(args: &Args) -> bool {
    !db::managed_policy(args).is_ok_and(|policy| !policy.is_device_only())
}

pub(crate) fn is_on_this_computer(path: &Path) -> bool {
    let text = path.to_string_lossy();
    let drive = text
        .split_once(':')
        .and_then(|(drive, _)| drive.parse::<char>().ok())
        .filter(char::is_ascii_alphabetic);
    drive.is_none_or(local_path::is_local_drive)
        && std::path::absolute(path).is_ok_and(|path| local_path::is_on_this_computer(&path))
}

pub(crate) fn check_output(args: &Args, path: &Path) -> Result<()> {
    check(args, path, "export meeting", OUTPUT_ELSEWHERE)
}

pub(crate) fn check_recording(args: &Args, path: &Path) -> Result<()> {
    check(args, path, "import recording", RECORDING_ELSEWHERE)
}

fn check(args: &Args, path: &Path, action: &'static str, refusal: &str) -> Result<()> {
    if is_device_only(args) && !is_on_this_computer(path) {
        return Err(Error::operation(action, refusal));
    }
    Ok(())
}
