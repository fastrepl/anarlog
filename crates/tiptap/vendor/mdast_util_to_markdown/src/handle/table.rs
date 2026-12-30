//! JS equivalent: https://github.com/syntax-tree/mdast-util-gfm-table/blob/main/lib/index.js

use super::Handle;
use crate::state::{Info, State};
use alloc::{format, string::String, vec, vec::Vec};
use markdown::{
    mdast::{Node, Table},
    message::Message,
};

impl Handle for Table {
    fn handle(
        &self,
        state: &mut State,
        _info: &Info,
        _parent: Option<&Node>,
        _node: &Node,
    ) -> Result<String, Message> {
        let mut rows = Vec::new();

        for row in &self.children {
            let mut cells = Vec::new();

            for cell in row.children().into_iter().flatten() {
                let value = state.container_phrasing(cell, &Info::new("|", "|"))?;
                cells.push(value.replace(['\r', '\n'], " ").replace('|', r"\\|"));
            }

            rows.push(cells);
        }

        let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut lines = Vec::new();

        if columns == 0 {
            return Ok(String::new());
        }

        for (index, mut cells) in rows.into_iter().enumerate() {
            cells.resize(columns, String::new());
            lines.push(format!("| {} |", cells.join(" | ")));

            if index == 0 {
                lines.push(format!("| {} |", vec!["-"; columns].join(" | ")));
            }
        }

        Ok(lines.join("\n"))
    }
}
