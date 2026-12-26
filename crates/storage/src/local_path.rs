use std::path::Path;

pub fn is_on_this_computer(path: &Path) -> bool {
    is_local_path(&path.to_string_lossy(), is_local_drive)
}

pub fn resolves_on_this_computer(path: &Path) -> bool {
    let text = path.to_string_lossy();
    let drive = text
        .split_once(':')
        .and_then(|(drive, _)| drive.parse::<char>().ok())
        .filter(char::is_ascii_alphabetic);
    drive.is_none_or(is_local_drive)
        && std::path::absolute(path).is_ok_and(|path| is_on_this_computer(&path))
}

pub fn is_local_path(path: &str, is_local_drive: impl Fn(char) -> bool) -> bool {
    if path.contains(char::is_control) {
        return false;
    }
    let verbatim = path.strip_prefix(r"\\?\");
    let path = verbatim.unwrap_or(path).replace('\\', "/");
    if let Some(rest) = path.strip_prefix('/') {
        return cfg!(not(target_os = "windows")) && verbatim.is_none() && !rest.starts_with('/');
    }
    drive_letter(&path).is_some_and(|drive| !path[3..].starts_with('/') && is_local_drive(drive))
}

fn drive_letter(path: &str) -> Option<char> {
    let drive = path.chars().next().filter(char::is_ascii_alphabetic)?;
    path[1..].starts_with(":/").then_some(drive)
}

#[cfg(target_os = "windows")]
pub fn is_local_drive(drive: char) -> bool {
    use windows::{Win32::Storage::FileSystem::QueryDosDeviceW, core::HSTRING};

    is_local_volume(drive, |drive| {
        let name = HSTRING::from(format!("{drive}:"));
        let mut target = vec![0; 32_768];
        // SAFETY: The name is a null-terminated string that outlives the call, and Windows writes at most the buffer's length.
        let length = unsafe { QueryDosDeviceW(&name, Some(&mut target)) };
        let length = usize::try_from(length).ok().filter(|length| *length > 0)?;
        String::from_utf16_lossy(&target[..length])
            .split('\0')
            .next()
            .map(str::to_owned)
    })
}

#[cfg(not(target_os = "windows"))]
pub fn is_local_drive(_: char) -> bool {
    true
}

#[cfg(any(target_os = "windows", test))]
fn is_local_volume(mut drive: char, target_of: impl Fn(char) -> Option<String>) -> bool {
    for _ in 'a'..='z' {
        let Some(target) = target_of(drive) else {
            return false;
        };
        let target = target.replace('\\', "/").to_ascii_lowercase();
        let Some(folder) = target.strip_prefix("/??/") else {
            return target.starts_with("/device/harddisk");
        };
        let Some(next) = drive_letter(&format!("{folder}/")) else {
            return false;
        };
        drive = next;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_letter_is_local_only_when_it_leads_to_a_disk_here() {
        let target_of = |drive: char| {
            let target = match drive.to_ascii_lowercase() {
                'c' => r"\Device\HarddiskVolume3",
                'e' => r"\Device\HarddiskDmVolumes\PhysicalDmVolumes\BlockVolume1",
                's' => r"\??\C:\Projects",
                'r' => r"\??\C:",
                'z' => r"\Device\LanmanRedirector\;Z:000000000004a1b2\server\share",
                'y' => r"\Device\Mup\;WebDavRedirector\;Y:0\server\share",
                't' => r"\??\Z:\Team",
                'u' => r"\??\UNC\server\share",
                'v' => r"\??\W:\",
                'w' => r"\??\V:\",
                _ => return None,
            };
            Some(target.to_owned())
        };
        let is_local = |drive| is_local_volume(drive, target_of);
        for path in [
            r"C:\Users\me\Downloads",
            r"c:/Users/me/Downloads",
            r"\\?\C:\Users\me",
            r"E:\Exports",
            r"S:\Exports",
            r"R:\Exports",
        ] {
            assert!(is_local_path(path, is_local), "{path}");
        }
        for path in [
            r"Z:\Exports",
            r"\\?\Z:\Exports",
            r"Y:\Exports",
            r"T:\Exports",
            r"U:\Exports",
            r"V:\Exports",
            r"Q:\Exports",
            r"C:Exports",
            r"Exports",
            r"\\server\share\Exports",
            r"\\?\UNC\server\share\Exports",
            r"\\.\C:\Exports",
            "//?/C:/Exports",
            "//?/C:/../UNC/server/share/Exports",
            r"\\?/C:\..\Z:\Exports",
            "",
        ] {
            assert!(!is_local_path(path, is_local), "{path}");
        }
    }
}
