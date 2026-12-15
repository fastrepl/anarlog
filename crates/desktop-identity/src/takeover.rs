use std::path::Path;

pub const TAKEOVER_FILENAME: &str = "gpui-takeover.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Takeover {
    pub version: String,
    pub at: String,
    pub bundle: Option<String>,
}

pub fn record(base: &Path, takeover: &Takeover) -> std::io::Result<bool> {
    let path = base.join(TAKEOVER_FILENAME);
    if path.symlink_metadata().is_ok() {
        return Ok(false);
    }
    let content = serde_json::json!({
        "version": takeover.version,
        "at": takeover.at,
        "bundle": takeover.bundle,
    });
    anlg_storage::fs::atomic_write(&path, &content.to_string())?;
    Ok(true)
}

pub fn read(base: &Path) -> std::io::Result<Option<Takeover>> {
    let content = match std::fs::read_to_string(base.join(TAKEOVER_FILENAME)) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let value: serde_json::Value = serde_json::from_str(&content)?;
    let text = |key: &str| value.get(key).and_then(serde_json::Value::as_str);
    let (Some(version), Some(at)) = (text("version"), text("at")) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the takeover marker lacks its version or time",
        ));
    };
    Ok(Some(Takeover {
        version: version.into(),
        at: at.into(),
        bundle: text("bundle").map(Into::into),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_only_the_first_takeover() {
        let base = tempfile::tempdir().unwrap();
        assert_eq!(read(base.path()).unwrap(), None);
        let first = Takeover {
            version: "1.6.0".into(),
            at: "2026-11-21T09:30:00Z".into(),
            bundle: Some("App".into()),
        };

        assert!(record(base.path(), &first).unwrap());
        let written = std::fs::read(base.path().join(TAKEOVER_FILENAME)).unwrap();
        let later = Takeover {
            version: "1.7.0".into(),
            at: "2026-12-01T00:00:00Z".into(),
            bundle: None,
        };
        assert!(!record(base.path(), &later).unwrap());

        assert_eq!(
            std::fs::read(base.path().join(TAKEOVER_FILENAME)).unwrap(),
            written
        );
        assert_eq!(read(base.path()).unwrap(), Some(first));
    }
}
