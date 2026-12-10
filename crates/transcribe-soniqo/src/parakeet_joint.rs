pub(crate) fn patch_parakeet_joint_source(source: &str) -> Result<String, &'static str> {
    const JOINT_LOAD: &str = "        let (joint, _) = try loadCoreMLModelWithFallback(\n            name: \"joint\", from: resolvedCacheDir, computeUnitsToTry: computeUnitsToTry)";
    const PATCHED_JOINT_LOAD: &str = "        let jointUnits = jointComputeUnits(for: CoreMLComputeUnitsResolver.resolved(default: .cpuOnly))\n        let joint = try loadCoreMLModel(name: \"joint\", from: resolvedCacheDir, computeUnits: jointUnits)";
    const MEL_LENGTHS_DOC: &str =
        "    /// Read the encoder's mel input shape constraint and return the supported\n";
    const JOINT_UNITS: &str = "    static func jointComputeUnits(for requested: MLComputeUnits) -> MLComputeUnits {\n        // The shipped joint models' FP16 softmax can underflow on the Neural Engine\n        // and erase the token ranking before the log (soniqo/speech-swift#564).\n        switch requested {\n        case .cpuAndGPU, .all: return .cpuAndGPU\n        default: return .cpuOnly\n        }\n    }\n\n";
    const FALLBACK_LOAD: &str = "                let model = try loadCoreMLModel(\n                    name: name, from: directory, computeUnits: computeUnits)";
    const PATCHED_FALLBACK_LOAD: &str = "                let resolvedUnits = CoreMLComputeUnitsResolver.resolved(default: computeUnits)\n                let model = try loadCoreMLModel(\n                    name: name, from: directory, computeUnits: resolvedUnits)";
    const CONFIG_UNITS: &str = "        mlConfig.computeUnits = CoreMLComputeUnitsResolver.resolved(default: computeUnits)";
    const PATCHED_CONFIG_UNITS: &str = "        mlConfig.computeUnits = computeUnits";

    if source.contains(PATCHED_JOINT_LOAD) {
        return Ok(source.to_string());
    }
    for (needle, error) in [
        (JOINT_LOAD, "ParakeetASR joint load not found"),
        (
            MEL_LENGTHS_DOC,
            "ParakeetASR mel length discovery not found",
        ),
        (
            FALLBACK_LOAD,
            "ParakeetASR compute-unit fallback load not found",
        ),
        (CONFIG_UNITS, "ParakeetASR CoreML configuration not found"),
    ] {
        if source.matches(needle).count() != 1 {
            return Err(error);
        }
    }

    Ok(source
        .replacen(JOINT_LOAD, PATCHED_JOINT_LOAD, 1)
        .replacen(
            MEL_LENGTHS_DOC,
            &format!("{JOINT_UNITS}{MEL_LENGTHS_DOC}"),
            1,
        )
        .replacen(FALLBACK_LOAD, PATCHED_FALLBACK_LOAD, 1)
        .replacen(CONFIG_UNITS, PATCHED_CONFIG_UNITS, 1))
}

#[cfg(test)]
mod tests {
    use super::patch_parakeet_joint_source;

    const SOURCE: &str = r#"        progressHandler?(0.95, "Loading joint network...")
        let (joint, _) = try loadCoreMLModelWithFallback(
            name: "joint", from: resolvedCacheDir, computeUnitsToTry: computeUnitsToTry)

        return ParakeetASRModel(joint: joint)
    }

    /// Read the encoder's mel input shape constraint and return the supported
    /// frame counts.
    private static func loadCoreMLModelWithFallback(
        name: String,
        from directory: URL,
        computeUnitsToTry: [MLComputeUnits]
    ) throws -> (model: MLModel, units: MLComputeUnits) {
        for computeUnits in computeUnitsToTry {
            do {
                let model = try loadCoreMLModel(
                    name: name, from: directory, computeUnits: computeUnits)
                return (model, computeUnits)
            }
        }
    }

    private static func loadCoreMLModel(
        name: String,
        from directory: URL,
        computeUnits: MLComputeUnits
    ) throws -> MLModel {
        let mlConfig = MLModelConfiguration()
        mlConfig.computeUnits = CoreMLComputeUnitsResolver.resolved(default: computeUnits)
    }
"#;

    #[test]
    fn keeps_the_joint_off_the_neural_engine_idempotently() {
        let patched = patch_parakeet_joint_source(SOURCE).unwrap();

        assert!(patched.contains(
            "let jointUnits = jointComputeUnits(for: CoreMLComputeUnitsResolver.resolved(default: .cpuOnly))\n        let joint = try loadCoreMLModel(name: \"joint\", from: resolvedCacheDir, computeUnits: jointUnits)"
        ));
        assert!(!patched.contains("let (joint, _) = try loadCoreMLModelWithFallback("));
        assert!(patched.contains(
            "case .cpuAndGPU, .all: return .cpuAndGPU\n        default: return .cpuOnly"
        ));
        assert!(patched.contains(
            "let resolvedUnits = CoreMLComputeUnitsResolver.resolved(default: computeUnits)\n                let model = try loadCoreMLModel(\n                    name: name, from: directory, computeUnits: resolvedUnits)"
        ));
        assert!(patched.contains("        mlConfig.computeUnits = computeUnits\n"));

        assert_eq!(patch_parakeet_joint_source(&patched).unwrap(), patched);
    }

    #[test]
    fn joint_patch_rejects_unknown_source() {
        let error = patch_parakeet_joint_source("public class Unrelated {}").unwrap_err();

        assert_eq!(error, "ParakeetASR joint load not found");
    }
}
