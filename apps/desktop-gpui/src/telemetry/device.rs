//! Device characteristics added to every analytics event. Each is a coarse, enumerated value:
//! never a raw CPU brand, exact memory size or full locale string.

use std::sync::LazyLock;

use serde_json::Value;

static PROPERTIES: LazyLock<[(&str, Value); 4]> = LazyLock::new(|| {
    [
        (
            "cpu_class",
            cpu_class(&anlg_host::cpu_brand(), std::env::consts::ARCH).into(),
        ),
        (
            "ram_gb_bucket",
            ram_gb_bucket(anlg_host::total_memory_bytes()).into(),
        ),
        ("os_version", anlg_host::os_version().into()),
        ("locale", locale(sys_locale::get_locale().as_deref()).into()),
    ]
});

/// Read once per launch.
pub(super) fn properties() -> &'static [(&'static str, Value)] {
    PROPERTIES.as_slice()
}

/// `apple_m1`, `apple_m2`, ... by Apple silicon generation (Pro, Max and Ultra count as their
/// generation), `apple_other`, `intel`, `amd`, `arm_other` or `other`.
fn cpu_class(brand: &str, arch: &str) -> String {
    if let Some(rest) = brand.strip_prefix("Apple M") {
        let generation = rest
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap_or_default();
        if matches!(generation.len(), 1 | 2) && !generation.starts_with('0') {
            return format!("apple_m{generation}");
        }
    }
    let brand = brand.to_ascii_lowercase();
    let class = if brand.starts_with("apple") {
        "apple_other"
    } else if brand.contains("intel") {
        "intel"
    } else if brand.contains("amd") {
        "amd"
    } else if matches!(arch, "aarch64" | "arm") {
        "arm_other"
    } else {
        "other"
    };
    class.into()
}

/// Installed memory rounded to the nearest common size: `8_or_less`, `16` (16 and 18 GB), `24`,
/// `32` (32 and 36 GB), `48_64`, `96_plus`, or `unknown`. The cut-offs sit between sizes
/// because the OS reports a little less than is installed.
fn ram_gb_bucket(bytes: u64) -> &'static str {
    if bytes == 0 {
        return "unknown";
    }
    match bytes >> 30 {
        0..12 => "8_or_less",
        12..20 => "16",
        20..28 => "24",
        28..40 => "32",
        40..80 => "48_64",
        _ => "96_plus",
    }
}

/// The system locale as language and region (`en-US`, `ko-KR`, or `pt` without a region),
/// dropping script, encoding and variants; `unknown` for `C`/`POSIX` or nothing.
fn locale(raw: Option<&str>) -> String {
    let raw = raw.unwrap_or_default();
    let language = raw.split(['-', '_', '.', '@']).next().unwrap_or_default();
    if !matches!(language.len(), 2 | 3) || !language.bytes().all(|b| b.is_ascii_alphabetic()) {
        return "unknown".into();
    }
    let language = language.to_ascii_lowercase();
    match crate::product::locale::locale_region(raw) {
        Some(region) => format!("{language}-{}", region.to_ascii_uppercase()),
        None => language,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_class_reports_families_not_brand_strings() {
        for (brand, arch, class) in [
            ("Apple M1", "aarch64", "apple_m1"),
            ("Apple M3 Max", "aarch64", "apple_m3"),
            ("Apple M10 Ultra", "aarch64", "apple_m10"),
            ("Apple A18 Pro", "aarch64", "apple_other"),
            (
                "Intel(R) Core(TM) i7-9750H CPU @ 2.60GHz",
                "x86_64",
                "intel",
            ),
            ("AMD Ryzen 9 7950X 16-Core Processor", "x86_64", "amd"),
            (
                "Snapdragon(R) X Elite - X1E78100 - Qualcomm(R) Oryon(TM) CPU",
                "aarch64",
                "arm_other",
            ),
            ("", "x86_64", "other"),
        ] {
            assert_eq!(cpu_class(brand, arch), class, "{brand}");
        }
    }

    #[test]
    fn ram_gb_bucket_rounds_reported_memory_to_installed_sizes() {
        const GIB: u64 = 1 << 30;
        for (bytes, bucket) in [
            (0, "unknown"),
            (7 * GIB + GIB / 2, "8_or_less"),
            (15 * GIB + GIB / 2, "16"),
            (18 * GIB, "16"),
            (24 * GIB, "24"),
            (36 * GIB, "32"),
            (64 * GIB, "48_64"),
            (128 * GIB, "96_plus"),
        ] {
            assert_eq!(ram_gb_bucket(bytes), bucket, "{bytes}");
        }
    }

    #[test]
    fn locale_keeps_only_language_and_region() {
        for (raw, tag) in [
            (Some("en-US"), "en-US"),
            (Some("ko_KR.UTF-8"), "ko-KR"),
            (Some("zh-Hant-TW"), "zh-TW"),
            (Some("de_DE@euro"), "de-DE"),
            (Some("pt"), "pt"),
            (Some("C.UTF-8"), "unknown"),
            (None, "unknown"),
        ] {
            assert_eq!(locale(raw), tag, "{raw:?}");
        }
    }
}
