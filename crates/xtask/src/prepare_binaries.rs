use anyhow::{Context, Result};
use std::{env, fs, path::PathBuf, process::Command};
use xshell::{Shell, cmd};

pub(crate) fn prepare_binaries() -> Result<()> {
    let root_dir = crate::repo_root();
    let packaging_dir = root_dir.join("apps/desktop-gpui/packaging");
    let binaries_dir = packaging_dir.join("binaries");
    let embedded_cli_dir = packaging_dir.join("resources").join("cli");
    let target_dir = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root_dir.join("target"));

    let triple = match env::var("TARGET_TRIPLE").or_else(|_| env::var("TAURI_ENV_TARGET_TRIPLE")) {
        Ok(v) if !v.is_empty() => v,
        _ => rustc_host_triple()?,
    };
    let ext = if triple.contains("windows") {
        ".exe"
    } else {
        ""
    };
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());

    let sh = Shell::new()?;
    sh.change_dir(&root_dir);
    cmd!(
        sh,
        "{cargo} build --locked --release --target {triple} -p chrome-native-host"
    )
    .run()?;

    fs::create_dir_all(&binaries_dir).context("create binaries/")?;

    let src = target_dir
        .join(&triple)
        .join("release")
        .join(format!("char-chrome-native-host{ext}"));
    let dst = binaries_dir.join(format!("char-chrome-native-host-{triple}{ext}"));
    fs::copy(&src, &dst).with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;

    println!("prepare-binaries: binaries/char-chrome-native-host-{triple}{ext}");

    cmd!(
        sh,
        "{cargo} build --locked --release --target {triple} -p anarlog-cli"
    )
    .run()?;

    fs::create_dir_all(&embedded_cli_dir).context("create resources/cli/")?;

    let src = target_dir
        .join(&triple)
        .join("release")
        .join(format!("anarlog{ext}"));
    let dst = embedded_cli_dir.join(format!("anarlog-cli-{triple}{ext}"));
    fs::copy(&src, &dst).with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;

    println!("prepare-binaries: resources/cli/anarlog-cli-{triple}{ext}");
    Ok(())
}

fn rustc_host_triple() -> Result<String> {
    let out = Command::new("rustc")
        .arg("-vV")
        .output()
        .context("run rustc -vV")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let host_line = stdout
        .lines()
        .find(|l| l.starts_with("host:"))
        .context("no host line in rustc -vV")?;
    let triple = host_line
        .split_whitespace()
        .nth(1)
        .context("malformed host line")?;
    Ok(triple.to_owned())
}
