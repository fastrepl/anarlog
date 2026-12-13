mod error;
mod model;
mod server;

pub use error::*;
pub use model::*;

use std::path::Path;

pub fn is_model_downloaded(model: &SupportedModel, models_dir: &Path) -> Result<bool, Error> {
    let path = models_dir.join(model.file_name());

    if !path.exists() {
        return Ok(false);
    }

    let actual = anlg_file::file_size(&path)?;
    if actual != model.model_size() {
        return Ok(false);
    }

    Ok(true)
}
