use std::path::Path;

use anlg_storage::local_path::resolves_on_this_computer;

use crate::{Args, Error, Result, db};

const OUTPUT_ELSEWHERE: &str = "Your organization keeps Anarlog on this computer. Choose an output file on one of this computer's own drives.";
pub(crate) const RECORDING_ELSEWHERE: &str = "Your organization keeps Anarlog on this computer. Copy the recording to one of this computer's own drives first.";

const CONTENT_ELSEWHERE: &str = "Your organization keeps Anarlog on this computer. Copy the content file to one of this computer's own drives first.";
const LIBRARY_ELSEWHERE: &str = "Your organization keeps Anarlog on this computer. Choose a library on one of this computer's own drives.";

pub(crate) fn is_device_only(args: &Args) -> bool {
    !db::managed_policy(args).is_ok_and(|policy| !policy.is_device_only())
}

pub(crate) fn check_output(args: &Args, path: &Path) -> Result<()> {
    check(args, path, "export meeting", OUTPUT_ELSEWHERE)
}

pub(crate) fn check_recording(args: &Args, path: &Path) -> Result<()> {
    check(args, path, "import recording", RECORDING_ELSEWHERE)
}

pub(crate) fn check_content(args: &Args, path: &Path) -> Result<()> {
    check(args, path, "read proposal content", CONTENT_ELSEWHERE)
}

pub(crate) fn check_library(args: &Args, path: &Path) -> Result<()> {
    if args.db_path.is_none() && args.base.is_none() {
        return Ok(());
    }
    check(args, path, "open library", LIBRARY_ELSEWHERE)
}

fn check(args: &Args, path: &Path, action: &'static str, refusal: &str) -> Result<()> {
    if is_device_only(args) && !resolves_on_this_computer(path) {
        return Err(Error::operation(action, refusal));
    }
    Ok(())
}
