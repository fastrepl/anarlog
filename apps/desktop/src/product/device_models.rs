use desktop_runtime::{Result, RuntimeHandle, ServiceError};
use gpui::{Context, IntoElement, Render, SharedString, Task, Window, div, prelude::*};

use super::{
    controls,
    local::data,
    settings::{self, Snapshot},
};
use crate::{
    device_only, i18n,
    meeting::config::ProviderKind,
    ui::{a11y::Accessible, theme::theme},
};

pub struct DeviceModelsView {
    runtime: RuntimeHandle,
    kind: ProviderKind,
    models: Vec<(String, SharedString)>,
    selected: String,
    is_locked: bool,
    is_disabled: bool,
    error: Option<SharedString>,
    task: Option<Task<()>>,
}

impl DeviceModelsView {
    pub fn new(runtime: RuntimeHandle, kind: ProviderKind, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            runtime,
            kind,
            models: Vec::new(),
            selected: String::new(),
            is_locked: false,
            is_disabled: false,
            error: None,
            task: None,
        };
        this.refresh(cx);
        this
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.models = match self.kind {
            ProviderKind::Stt => device_only::transcription_models()
                .into_iter()
                .map(|model| (model.cli_name().to_owned(), model.display_name().into()))
                .collect(),
            ProviderKind::Llm => device_only::language_models()
                .into_iter()
                .map(|name| {
                    let label = name.trim_end_matches(".gguf").to_owned();
                    (name, label.into())
                })
                .collect(),
        };
        let runtime = self.runtime.clone();
        self.run(async move { read(&runtime).await }, cx);
    }

    fn choose(&mut self, model: String, cx: &mut Context<Self>) {
        let (runtime, kind) = (self.runtime.clone(), self.kind);
        self.run(
            async move {
                let provider = device_only::provider(kind);
                let statements = vec![
                    data::setting(&format!("current_{}_provider", kind.key()), provider.into()),
                    data::setting(&format!("current_{}_model", kind.key()), model.into()),
                ];
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute_transaction(statements)
                            .await
                            .map(|_| ())
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    })?
                    .receive()
                    .await?;
                read(&runtime).await
            },
            cx,
        );
    }

    fn run(
        &mut self,
        work: impl Future<Output = Result<Snapshot>> + 'static,
        cx: &mut Context<Self>,
    ) {
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(snapshot) => this.show(&snapshot),
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            });
        }));
    }

    fn show(&mut self, snapshot: &Snapshot) {
        let setting = |field: &str| snapshot.get(&format!("current_{}_{field}", self.kind.key()));
        let provider = setting("provider").and_then(|setting| setting.value.as_str());
        let model = setting("model");
        self.selected = model
            .and_then(|setting| setting.value.as_str())
            .unwrap_or_default()
            .to_owned();
        self.is_locked = model.is_some_and(|setting| setting.source == "Managed");
        self.is_disabled = provider.is_none_or(str::is_empty);
        self.error = None;
    }
}

async fn read(runtime: &RuntimeHandle) -> Result<Snapshot> {
    settings::decode(&settings::read(runtime)?.receive().await?)
}

impl Render for DeviceModelsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let missing = match self.kind {
            ProviderKind::Stt => device_only::NO_TRANSCRIPTION_MODEL,
            ProviderKind::Llm => device_only::NO_LANGUAGE_MODEL,
        };
        let is_ready = self.is_disabled || self.models.iter().any(|(id, _)| *id == self.selected);
        let rows = self
            .models
            .iter()
            .map(|(id, label)| {
                let is_selected = !self.is_disabled && *id == self.selected;
                let action = i18n::t_resolved(if is_selected { "In use" } else { "Use" }, cx);
                let can_choose = !is_selected && !self.is_locked && !self.is_disabled;
                let model = id.clone();
                let row = controls::setting_row(
                    label.clone(),
                    None,
                    false,
                    controls::outline_button(
                        SharedString::from(format!("use-device-model-{id}")),
                        action.text,
                        can_choose,
                        &colors,
                        Some(Box::new(cx.listener(move |this, _, _, cx| {
                            this.choose(model.clone(), cx)
                        }))),
                    )
                    .a11y_language(action.locale),
                    &colors,
                );
                (row.into_any_element(), None)
            })
            .collect::<Vec<_>>();
        let note = i18n::t_resolved(
            "Your organization keeps Anarlog on this computer. Only models installed here are available.",
            cx,
        );
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(controls::lock_banner(note.text, &colors).a11y_language(note.locale))
            .when(!is_ready, |view| {
                let missing = i18n::t_resolved(missing, cx);
                view.child(
                    controls::description(missing.text, &colors)
                        .text_color(colors.destructive)
                        .a11y_language(missing.locale),
                )
            })
            .when(!rows.is_empty(), |view| {
                view.child(controls::settings_group("device-models", rows, &colors))
            })
            .children(
                self.error.clone().map(|error| {
                    controls::description(error, &colors).text_color(colors.destructive)
                }),
            )
    }
}
