//! JS equivalent: https://github.com/syntax-tree/mdast-util-gfm-strikethrough/blob/main/lib/index.js

use super::Handle;
use crate::state::{Info, State};
use alloc::format;
use markdown::{
    mdast::{Delete, Node},
    message::Message,
};

impl Handle for Delete {
    fn handle(
        &self,
        state: &mut State,
        info: &Info,
        _parent: Option<&Node>,
        node: &Node,
    ) -> Result<alloc::string::String, Message> {
        let value = state.container_phrasing(node, info)?;

        if value.is_empty() {
            return Ok(value);
        }

        Ok(format!("~~{}~~", value))
    }
}

pub fn peek_delete() -> char {
    '~'
}
