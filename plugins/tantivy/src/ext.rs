use tauri_plugin_settings::SettingsPluginExt;

pub use anlg_search_core::detect_language;

use crate::{CollectionConfig, IndexState, SearchDocument, SearchRequest, SearchResult};

pub struct Tantivy<'a, R: tauri::Runtime, M: tauri::Manager<R>> {
    manager: &'a M,
    _runtime: std::marker::PhantomData<fn() -> R>,
}

impl<'a, R: tauri::Runtime, M: tauri::Manager<R>> Tantivy<'a, R, M> {
    pub async fn register_collection(&self, config: CollectionConfig) -> Result<(), crate::Error> {
        let vault_base = self.manager.app_handle().settings().vault_base()?;
        let state = self.manager.state::<IndexState>();
        state
            .register_collection_in(vault_base.as_std_path(), config)
            .await?;
        Ok(())
    }

    pub async fn search(&self, request: SearchRequest) -> Result<SearchResult, crate::Error> {
        let state = self.manager.state::<IndexState>();
        Ok(state.search(request).await?)
    }

    pub async fn reindex(&self, collection: Option<String>) -> Result<(), crate::Error> {
        let state = self.manager.state::<IndexState>();
        Ok(state.reindex(collection).await?)
    }

    pub async fn add_document(
        &self,
        collection: Option<String>,
        document: SearchDocument,
    ) -> Result<(), crate::Error> {
        let state = self.manager.state::<IndexState>();
        Ok(state.add_document(collection, document).await?)
    }

    pub async fn update_document(
        &self,
        collection: Option<String>,
        document: SearchDocument,
    ) -> Result<(), crate::Error> {
        let state = self.manager.state::<IndexState>();
        Ok(state.update_document(collection, document).await?)
    }

    pub async fn update_documents(
        &self,
        collection: Option<String>,
        documents: Vec<SearchDocument>,
    ) -> Result<(), crate::Error> {
        let state = self.manager.state::<IndexState>();
        Ok(state.update_documents(collection, documents).await?)
    }

    pub async fn apply_document_batch(
        &self,
        collection: Option<String>,
        documents: Vec<SearchDocument>,
        removals: Vec<String>,
    ) -> Result<(), crate::Error> {
        let state = self.manager.state::<IndexState>();
        Ok(state
            .apply_document_batch(collection, documents, removals)
            .await?)
    }

    pub async fn remove_document(
        &self,
        collection: Option<String>,
        id: String,
    ) -> Result<(), crate::Error> {
        let state = self.manager.state::<IndexState>();
        Ok(state.remove_document(collection, id).await?)
    }
}

pub trait TantivyPluginExt<R: tauri::Runtime> {
    fn tantivy(&self) -> Tantivy<'_, R, Self>
    where
        Self: tauri::Manager<R> + Sized;
}

impl<R: tauri::Runtime, T: tauri::Manager<R>> TantivyPluginExt<R> for T {
    fn tantivy(&self) -> Tantivy<'_, R, Self>
    where
        Self: Sized,
    {
        Tantivy {
            manager: self,
            _runtime: std::marker::PhantomData,
        }
    }
}
