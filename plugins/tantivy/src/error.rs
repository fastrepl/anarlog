use serde::{Serialize, ser::Serializer};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Tantivy(#[from] tantivy::TantivyError),
    #[error(transparent)]
    QueryParser(#[from] tantivy::query::QueryParserError),
    #[error(transparent)]
    Tauri(#[from] tauri::Error),
    #[error(transparent)]
    Settings(#[from] tauri_plugin_settings::Error),
    #[error("Index not initialized")]
    IndexNotInitialized,
    #[error("Collection not found: {0}")]
    CollectionNotFound(String),
    #[error("Document not found: {0}")]
    DocumentNotFound(String),
    #[error("Invalid document type: {0}")]
    InvalidDocumentType(String),
}

impl From<anlg_search_core::Error> for Error {
    fn from(error: anlg_search_core::Error) -> Self {
        match error {
            anlg_search_core::Error::Io(err) => Self::Io(err),
            anlg_search_core::Error::Tantivy(err) => Self::Tantivy(err),
            anlg_search_core::Error::QueryParser(err) => Self::QueryParser(err),
            anlg_search_core::Error::IndexNotInitialized => Self::IndexNotInitialized,
            anlg_search_core::Error::CollectionNotFound(name) => Self::CollectionNotFound(name),
            anlg_search_core::Error::DocumentNotFound(id) => Self::DocumentNotFound(id),
            anlg_search_core::Error::InvalidDocumentType(kind) => Self::InvalidDocumentType(kind),
        }
    }
}

impl Serialize for Error {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.to_string().as_ref())
    }
}
