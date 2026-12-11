//! Google's `antigravity-acp` agent as the ACP registry publishes it, pinned by size and SHA-256.
//! https://github.com/agentclientprotocol/registry/blob/main/antigravity-acp/agent.json

pub const VERSION: &str = "1.5.2";

pub struct Asset {
    pub version: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
    /// What the archive holds once extracted, for the free-space note in Settings.
    pub unpacked_bytes: u64,
    pub executable: &'static str,
    pub harness: &'static str,
    pub args: &'static [&'static str],
}

const MACOS_ARM64: Asset = Asset {
    version: VERSION,
    url: "https://dl.google.com/agy-extensions/releases/macos/agy-acp-server-1.5.2-darwin-arm64.zip",
    sha256: "123a16d5c40a8ac99e20f01a62b68dd860fd96b1c528dfb8eaa37ca8733d4845",
    bytes: 100_309_778,
    unpacked_bytes: 309_130_000,
    executable: "agy_acp_server.par",
    harness: "localharness_external",
    args: &[],
};

const MACOS_X64: Asset = Asset {
    version: VERSION,
    url: "https://dl.google.com/agy-extensions/releases/macos/agy-acp-server-1.5.2-darwin-x86_64.zip",
    sha256: "92addb5580577b5356d35484d72d1a113d9c5312ad766bcb304983aa8e3fbb06",
    bytes: 106_351_992,
    unpacked_bytes: 318_663_104,
    executable: "agy_acp_server.par",
    harness: "localharness_external",
    args: &[],
};

const LINUX_X64: Asset = Asset {
    version: VERSION,
    url: "https://dl.google.com/agy-extensions/releases/linux/agy-acp-server-1.5.2-linux-x86_64.zip",
    sha256: "99dd8612450805011619d7b8447ce374c289e00549d8557f36790e1dd6256852",
    bytes: 273_964_075,
    unpacked_bytes: 853_578_776,
    executable: "agy_acp_server.par",
    harness: "localharness_external",
    args: &["--uid="],
};

const LINUX_ARM64: Asset = Asset {
    version: VERSION,
    url: "https://dl.google.com/agy-extensions/releases/linux/agy-acp-server-1.5.2-linux-arm64.zip",
    sha256: "e729e05ef54ef0763e48900032466b47fa7c9939cde257f93ba49410ab577acb",
    bytes: 264_270_419,
    unpacked_bytes: 854_247_731,
    executable: "agy_acp_server.par",
    harness: "localharness_external",
    args: &["--uid="],
};

const WINDOWS_X64: Asset = Asset {
    version: VERSION,
    url: "https://dl.google.com/agy-extensions/releases/windows/agy-acp-server-1.5.2-windows-x86_64.zip",
    sha256: "5cbadd4f4df698572473d8890fc26ec2dc1724501f06e3a963941daec2bd21d6",
    bytes: 105_407_645,
    unpacked_bytes: 213_726_136,
    executable: "agy_acp_server.exe",
    harness: "localharness_external.exe",
    args: &[],
};

const WINDOWS_ARM64: Asset = Asset {
    version: VERSION,
    url: "https://dl.google.com/agy-extensions/releases/windows/agy-acp-server-1.5.2-windows-arm64.zip",
    sha256: "8a4b2ea8df2ffefae33309348752e9119d21a6d36090c0eb48631c2e8f5781ab",
    bytes: 108_049_351,
    unpacked_bytes: 211_837_944,
    executable: "agy_acp_server.exe",
    harness: "localharness_external.exe",
    args: &[],
};

/// The build for this computer, if Google publishes one.
pub fn current() -> Option<&'static Asset> {
    asset(std::env::consts::OS, std::env::consts::ARCH)
}

pub fn asset(os: &str, arch: &str) -> Option<&'static Asset> {
    match (os, arch) {
        ("macos", "aarch64") => Some(&MACOS_ARM64),
        ("macos", "x86_64") => Some(&MACOS_X64),
        ("linux", "x86_64") => Some(&LINUX_X64),
        ("linux", "aarch64") => Some(&LINUX_ARM64),
        ("windows", "x86_64") => Some(&WINDOWS_X64),
        ("windows", "aarch64") => Some(&WINDOWS_ARM64),
        _ => None,
    }
}
