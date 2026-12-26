use std::sync::Arc;

use desktop_runtime::{DocumentSnapshot, Result, SessionId};
use futures::future::BoxFuture;
use gpui::Global;

use super::ai::{AiServices, Message, SummaryContext};

pub struct AiContext {
    pub group: Arc<str>,
    pub history: Vec<Message>,
    pub summary: Option<(DocumentSnapshot, SummaryContext)>,
}

pub enum ContextPurpose {
    Preview,
    Summarize,
}

pub type ContextResolver =
    Arc<dyn Fn(SessionId, ContextPurpose) -> BoxFuture<'static, Result<AiContext>> + Send + Sync>;

#[derive(Clone)]
pub struct AiViewServices {
    pub ai: Arc<AiServices>,
    pub context: ContextResolver,
    pub approvals: super::tools::Approvals,
}
impl Global for AiViewServices {}
