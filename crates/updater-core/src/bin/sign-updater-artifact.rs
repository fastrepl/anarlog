use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::{env, fs};

use updater_core::sign_artifact_with_filename;

const USAGE: &str = "\
usage: sign-updater-artifact [options] <artifact-path>

Options:
  -o, --output <path>            Write signature to <path> (default: <artifact-path>.sig)
  -k, --private-key <key>        Minisign secret key (raw text or base64)
  -f, --private-key-path <path>  Path to minisign secret key file (raw text or base64)
  -p, --password <password>      Password for an encrypted secret key
  -h, --help                     Show this help message

Environment:
  UPDATER_SIGNING_PRIVATE_KEY / TAURI_SIGNING_PRIVATE_KEY
  UPDATER_SIGNING_PRIVATE_KEY_PATH / TAURI_SIGNING_PRIVATE_KEY_PATH
  UPDATER_SIGNING_PRIVATE_KEY_PASSWORD / TAURI_SIGNING_PRIVATE_KEY_PASSWORD";

struct CliArgs {
    artifact_path: PathBuf,
    output_path: Option<PathBuf>,
    private_key: Option<String>,
    private_key_path: Option<PathBuf>,
    password: Option<String>,
    show_help: bool,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args(env::args_os().skip(1))?;
    if args.show_help {
        println!("{USAGE}");
        return Ok(());
    }

    let private_key = resolve_private_key(args.private_key, args.private_key_path)?;
    let password = resolve_password(args.password);
    let artifact = fs::read(&args.artifact_path)?;
    let filename = args
        .artifact_path
        .file_name()
        .and_then(|name| name.to_str());

    let signature =
        sign_artifact_with_filename(&artifact, filename, &private_key, password.as_deref())?;

    let output_path = args
        .output_path
        .unwrap_or_else(|| default_signature_path(&args.artifact_path));
    fs::write(&output_path, &signature)?;
    println!(
        "Signed {} -> {}",
        args.artifact_path.display(),
        output_path.display()
    );
    Ok(())
}

fn parse_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<CliArgs, Box<dyn std::error::Error>> {
    let mut iter = args.into_iter();
    let mut artifact_path: Option<PathBuf> = None;
    let mut output_path: Option<PathBuf> = None;
    let mut private_key: Option<String> = None;
    let mut private_key_path: Option<PathBuf> = None;
    let mut password: Option<String> = None;
    let mut positional_only = false;

    while let Some(arg) = iter.next() {
        if !positional_only && let Some(arg_str) = arg.to_str() {
            if arg_str == "--" {
                positional_only = true;
                continue;
            }
            if arg_str == "-h" || arg_str == "--help" {
                return Ok(CliArgs {
                    artifact_path: PathBuf::new(),
                    output_path: None,
                    private_key: None,
                    private_key_path: None,
                    password: None,
                    show_help: true,
                });
            }
            if arg_str == "-o" || arg_str == "--output" {
                let value = iter.next().ok_or("missing value for --output")?;
                output_path = Some(PathBuf::from(value));
                continue;
            }
            if let Some(value) = arg_str.strip_prefix("--output=") {
                output_path = Some(PathBuf::from(value));
                continue;
            }
            if arg_str == "-k" || arg_str == "--private-key" {
                let value = next_utf8(&mut iter, "--private-key")?;
                private_key = Some(value);
                continue;
            }
            if let Some(value) = arg_str.strip_prefix("--private-key=") {
                private_key = Some(value.to_string());
                continue;
            }
            if arg_str == "-f" || arg_str == "--private-key-path" {
                let value = iter.next().ok_or("missing value for --private-key-path")?;
                private_key_path = Some(PathBuf::from(value));
                continue;
            }
            if let Some(value) = arg_str.strip_prefix("--private-key-path=") {
                private_key_path = Some(PathBuf::from(value));
                continue;
            }
            if arg_str == "-p" || arg_str == "--password" {
                let value = next_utf8(&mut iter, "--password")?;
                password = Some(value);
                continue;
            }
            if let Some(value) = arg_str.strip_prefix("--password=") {
                password = Some(value.to_string());
                continue;
            }
            if arg_str.starts_with('-') && arg_str != "-" {
                return Err(format!("unknown option: {arg_str}\n\n{USAGE}").into());
            }
        }

        if artifact_path.is_some() {
            return Err(format!("unexpected extra argument\n\n{USAGE}").into());
        }
        artifact_path = Some(PathBuf::from(arg));
    }

    if private_key.is_some() && private_key_path.is_some() {
        return Err("cannot specify both --private-key and --private-key-path".into());
    }

    let artifact_path = artifact_path.ok_or(USAGE)?;
    Ok(CliArgs {
        artifact_path,
        output_path,
        private_key,
        private_key_path,
        password,
        show_help: false,
    })
}

fn next_utf8(
    iter: &mut impl Iterator<Item = OsString>,
    flag: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let value = iter
        .next()
        .ok_or_else(|| format!("missing value for {flag}"))?;
    value
        .into_string()
        .map_err(|_| format!("{flag} must be valid UTF-8").into())
}

fn resolve_private_key(
    cli_key: Option<String>,
    cli_key_path: Option<PathBuf>,
) -> Result<String, Box<dyn std::error::Error>> {
    if let Some(key) = cli_key {
        return Ok(key);
    }
    if let Some(path) = cli_key_path {
        return Ok(fs::read_to_string(path)?);
    }
    for (key_var, path_var) in [
        (
            "UPDATER_SIGNING_PRIVATE_KEY",
            "UPDATER_SIGNING_PRIVATE_KEY_PATH",
        ),
        (
            "TAURI_SIGNING_PRIVATE_KEY",
            "TAURI_SIGNING_PRIVATE_KEY_PATH",
        ),
    ] {
        if let Some(value) = non_empty_env(key_var) {
            return load_inline_or_file_key(&value);
        }
        if let Some(path) = non_empty_env(path_var) {
            return Ok(fs::read_to_string(path)?);
        }
    }

    Err(
        "missing signing private key (set UPDATER_SIGNING_PRIVATE_KEY, TAURI_SIGNING_PRIVATE_KEY, --private-key, or --private-key-path)"
            .into(),
    )
}

fn load_inline_or_file_key(value: &str) -> Result<String, Box<dyn std::error::Error>> {
    let trimmed = value.trim();
    if !trimmed.starts_with("untrusted comment:")
        && !trimmed.contains(['\r', '\n'])
        && Path::new(trimmed).is_file()
    {
        return Ok(fs::read_to_string(trimmed)?);
    }
    Ok(value.to_string())
}

fn resolve_password(cli_password: Option<String>) -> Option<String> {
    cli_password
        .or_else(|| non_empty_env("UPDATER_SIGNING_PRIVATE_KEY_PASSWORD"))
        .or_else(|| non_empty_env("TAURI_SIGNING_PRIVATE_KEY_PASSWORD"))
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn default_signature_path(artifact_path: &Path) -> PathBuf {
    let mut path = artifact_path.as_os_str().to_os_string();
    path.push(".sig");
    PathBuf::from(path)
}
