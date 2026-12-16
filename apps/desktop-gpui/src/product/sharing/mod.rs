pub mod assets;
pub mod attachments;
pub mod comments;
mod model;
pub mod popover;
pub mod resource_dialog;
pub mod shared_library;
pub mod shared_note;

use gpui::Global;

pub use model::*;
pub use popover::{SharePopover, SharePopoverEvent, anchor};

use super::cloud::CloudServices;

#[derive(Clone)]
pub struct SharingCloud(pub CloudServices);

impl Global for SharingCloud {}
