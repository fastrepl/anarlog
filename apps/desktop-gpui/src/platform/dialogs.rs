use std::path::PathBuf;

use desktop_runtime::Result;
use futures::future::LocalBoxFuture;
use gpui::App;

#[derive(Clone, Debug)]
pub struct FileFilter {
    pub label: String,
    pub extensions: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Picker {
    pub directory: bool,
    pub initial_directory: Option<PathBuf>,
    pub filters: Vec<FileFilter>,
    pub prompt: String,
}

pub trait DialogAdapter {
    fn pick(
        &self,
        request: Picker,
        cx: &mut App,
    ) -> LocalBoxFuture<'static, Result<Option<PathBuf>>>;
}

pub struct NativePicker;

fn normalize_extensions(extensions: &[String]) -> Vec<String> {
    extensions
        .iter()
        .map(|ext| ext.trim().trim_start_matches('.'))
        .filter(|ext| !ext.is_empty())
        .map(str::to_owned)
        .collect()
}

impl DialogAdapter for NativePicker {
    fn pick(
        &self,
        request: Picker,
        _: &mut App,
    ) -> LocalBoxFuture<'static, Result<Option<PathBuf>>> {
        let mut dialog = super::os::file_dialog().set_title(request.prompt);
        if let Some(directory) = request
            .initial_directory
            .as_deref()
            .and_then(super::os::resolve_dialog_directory)
        {
            dialog = dialog.set_directory(directory);
        }
        if !request.directory {
            for filter in request.filters {
                let extensions = normalize_extensions(&filter.extensions);
                if !extensions.is_empty() {
                    dialog = dialog.add_filter(filter.label, &extensions);
                }
            }
        }
        Box::pin(async move {
            let selected = if request.directory {
                super::os::dialog(|| dialog.pick_folder()).await
            } else {
                super::os::dialog(|| dialog.pick_file()).await
            };
            Ok(selected.map(|file| file.path().to_path_buf()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_filter_extensions_strip_leading_dots_and_blank_entries() {
        assert_eq!(
            normalize_extensions(&[
                ".mp3".into(),
                " wav ".into(),
                ".".into(),
                "".into(),
                "m4a".into(),
            ]),
            ["mp3", "wav", "m4a"]
        );
    }
}
