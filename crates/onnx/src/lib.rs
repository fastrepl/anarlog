mod error;
pub use error::*;

use ort::{
    Result,
    session::{
        Session,
        builder::{GraphOptimizationLevel, SessionBuilder},
    },
};

pub use ndarray;
pub use ort;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Accelerator {
    CoreMl,
    DirectMl,
    Cpu,
}

const fn select_accelerator(
    is_apple: bool,
    is_windows: bool,
    coreml: bool,
    directml: bool,
) -> Accelerator {
    if coreml && is_apple {
        Accelerator::CoreMl
    } else if directml && is_windows {
        Accelerator::DirectMl
    } else {
        Accelerator::Cpu
    }
}

const fn active_accelerator() -> Accelerator {
    select_accelerator(
        cfg!(target_vendor = "apple"),
        cfg!(target_os = "windows"),
        cfg!(feature = "coreml"),
        cfg!(feature = "directml"),
    )
}

pub fn load_model_from_bytes(bytes: &[u8]) -> Result<Session, Error> {
    Ok(session_builder()?.commit_from_memory(bytes)?)
}

pub fn load_model_from_bytes_accelerated(bytes: &[u8]) -> Result<Session, Error> {
    if active_accelerator() == Accelerator::Cpu {
        return load_model_from_bytes(bytes);
    }
    load_model_from_bytes_with_fallback(
        bytes,
        commit_accelerated,
        clear_accelerator_cache,
        load_model_from_bytes,
    )
}

fn load_model_from_bytes_with_fallback<T>(
    bytes: &[u8],
    commit_accelerated: impl Fn(&[u8]) -> Result<T, Error>,
    clear_cache: impl Fn() -> bool,
    fallback_cpu: impl FnOnce(&[u8]) -> Result<T, Error>,
) -> Result<T, Error> {
    let result = match commit_accelerated(bytes) {
        Ok(session) => Ok(session),
        Err(err) if clear_cache() => {
            tracing::warn!(error = %err, "accelerated session cache rebuilt");
            commit_accelerated(bytes)
        }
        Err(err) => Err(err),
    };
    match result {
        Ok(session) => Ok(session),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "accelerated session unavailable, falling back to CPU"
            );
            fallback_cpu(bytes)
        }
    }
}

fn session_builder() -> Result<SessionBuilder, Error> {
    Ok(Session::builder()?
        .with_intra_threads(1)?
        .with_inter_threads(1)?
        .with_optimization_level(GraphOptimizationLevel::Level3)?)
}

#[cfg(all(feature = "coreml", target_vendor = "apple"))]
static COREML_COMPILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(all(feature = "coreml", target_vendor = "apple"))]
fn accelerator_cache_dir() -> std::path::PathBuf {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::hash::DefaultHasher::new();
    std::env::current_exe()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default()
        .hash(&mut hasher);
    std::env::temp_dir()
        .join("anlg-onnx-coreml-cache")
        .join(format!("{:016x}", hasher.finish()))
}

#[cfg(all(feature = "coreml", target_vendor = "apple"))]
fn clear_accelerator_cache() -> bool {
    let _guard = COREML_COMPILE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::fs::remove_dir_all(accelerator_cache_dir()).is_ok()
}

#[cfg(not(all(feature = "coreml", target_vendor = "apple")))]
fn clear_accelerator_cache() -> bool {
    false
}

#[cfg(all(feature = "coreml", target_vendor = "apple"))]
fn commit_accelerated(bytes: &[u8]) -> Result<Session, Error> {
    use ort::execution_providers::{
        CoreMLExecutionProvider,
        coreml::{CoreMLComputeUnits, CoreMLModelFormat},
    };

    let provider = CoreMLExecutionProvider::default()
        .with_model_format(CoreMLModelFormat::NeuralNetwork)
        .with_compute_units(CoreMLComputeUnits::CPUAndNeuralEngine)
        .with_model_cache_dir(accelerator_cache_dir().to_string_lossy());
    let builder = session_builder()?.with_execution_providers([provider.build()])?;

    let _guard = COREML_COMPILE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Ok(builder.commit_from_memory(bytes)?)
}

#[cfg(all(feature = "directml", target_os = "windows"))]
fn commit_accelerated(bytes: &[u8]) -> Result<Session, Error> {
    use ort::execution_providers::DirectMLExecutionProvider;

    let provider = DirectMLExecutionProvider::default()
        .build()
        .error_on_failure();
    let builder = session_builder()?
        .with_memory_pattern(false)?
        .with_parallel_execution(false)?
        .with_execution_providers([provider])?;
    Ok(builder.commit_from_memory(bytes)?)
}

#[cfg(not(any(
    all(feature = "coreml", target_vendor = "apple"),
    all(feature = "directml", target_os = "windows"),
)))]
fn commit_accelerated(bytes: &[u8]) -> Result<Session, Error> {
    load_model_from_bytes(bytes)
}

pub fn load_model_from_path(path: impl AsRef<std::path::Path>) -> Result<Session, Error> {
    let bytes = std::fs::read(path)?;
    load_model_from_bytes(&bytes)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use ort::value::TensorRef;

    use super::*;

    const IDENTITY_ONNX: &[u8] = &[
        0x08, 0x07, 0x3a, 0x38, 0x0a, 0x10, 0x0a, 0x01, b'x', 0x12, 0x01, b'y', 0x22, 0x08, b'I',
        b'd', b'e', b'n', b't', b'i', b't', b'y', 0x12, 0x02, b'i', b'd', 0x5a, 0x0f, 0x0a, 0x01,
        b'x', 0x12, 0x0a, 0x0a, 0x08, 0x08, 0x01, 0x12, 0x04, 0x0a, 0x02, 0x08, 0x01, 0x62, 0x0f,
        0x0a, 0x01, b'y', 0x12, 0x0a, 0x0a, 0x08, 0x08, 0x01, 0x12, 0x04, 0x0a, 0x02, 0x08, 0x01,
        0x42, 0x02, 0x10, 0x0d,
    ];

    fn run_identity(session: &mut Session, value: f32) -> f32 {
        let input = ndarray::array![value];
        let outputs = session
            .run(ort::inputs!["x" => TensorRef::from_array_view(input.view()).unwrap()])
            .unwrap();
        let output = outputs["y"].try_extract_array::<f32>().unwrap();
        output[[0]]
    }

    #[test]
    fn load_model_from_bytes_accelerated_runs_valid_model_and_rejects_invalid_bytes() {
        let mut session = load_model_from_bytes_accelerated(IDENTITY_ONNX).unwrap();
        assert_eq!(run_identity(&mut session, 7.25), 7.25);

        assert!(matches!(
            load_model_from_bytes_accelerated(b"not-an-onnx-model"),
            Err(Error::Ort(_))
        ));
    }

    #[test]
    fn accelerated_load_falls_back_to_cpu_when_accelerator_fails() {
        let mut session = load_model_from_bytes_with_fallback(
            IDENTITY_ONNX,
            |_| Err(Error::Ort(ort::Error::new("DirectML unavailable"))),
            || false,
            load_model_from_bytes,
        )
        .unwrap();

        assert_eq!(run_identity(&mut session, 3.5), 3.5);
    }

    #[test]
    fn accelerated_load_retries_after_cache_clear_before_cpu_fallback() {
        let attempts = Cell::new(0);
        let mut recovered = load_model_from_bytes_with_fallback(
            IDENTITY_ONNX,
            |bytes| {
                let attempt = attempts.get();
                attempts.set(attempt + 1);
                if attempt == 0 {
                    Err(Error::Ort(ort::Error::new("corrupt accelerator cache")))
                } else {
                    load_model_from_bytes(bytes)
                }
            },
            || true,
            |_| panic!("CPU fallback should not run when cache rebuild succeeds"),
        )
        .unwrap();
        assert_eq!(attempts.get(), 2);
        assert_eq!(run_identity(&mut recovered, -2.0), -2.0);

        let fallback_attempts = Cell::new(0);
        let mut fell_back = load_model_from_bytes_with_fallback(
            IDENTITY_ONNX,
            |_| {
                fallback_attempts.set(fallback_attempts.get() + 1);
                Err(Error::Ort(ort::Error::new("accelerator unavailable")))
            },
            || true,
            load_model_from_bytes,
        )
        .unwrap();
        assert_eq!(fallback_attempts.get(), 2);
        assert_eq!(run_identity(&mut fell_back, 9.0), 9.0);
    }

    #[test]
    fn directml_only_activates_on_windows_and_coreml_only_on_apple() {
        assert_eq!(
            select_accelerator(false, true, false, true),
            Accelerator::DirectMl
        );
        assert_eq!(
            select_accelerator(false, true, true, true),
            Accelerator::DirectMl
        );
        assert_eq!(
            select_accelerator(true, false, false, true),
            Accelerator::Cpu
        );
        assert_eq!(
            select_accelerator(true, false, true, true),
            Accelerator::CoreMl
        );
        assert_eq!(
            select_accelerator(false, false, true, true),
            Accelerator::Cpu
        );
        assert_eq!(
            select_accelerator(false, true, false, false),
            Accelerator::Cpu
        );

        let expected_active = if cfg!(all(feature = "coreml", target_vendor = "apple")) {
            Accelerator::CoreMl
        } else if cfg!(all(feature = "directml", target_os = "windows")) {
            Accelerator::DirectMl
        } else {
            Accelerator::Cpu
        };
        assert_eq!(active_accelerator(), expected_active);
    }
}
