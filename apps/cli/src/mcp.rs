use std::{path::Path, sync::Arc};

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::*;
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt, service::RequestContext, tool,
    tool_handler, tool_router,
};
use serde::Serialize;

use crate::{Error, policy};
use anlg_agent_access as access;
use anlg_storage::local_path::resolves_on_this_computer;

const DEFAULT_INSTRUCTIONS: &str = "Local access to Anarlog meeting data. Start with list_meetings to resolve a meeting_id; to scope work to a project or client, call list_folders and pass a returned path as folder_path. Then call get_meeting for notes, summaries, participants, and action items. Request transcript pages with get_meeting_transcript and continue with pagination.next_offset; each page is capped at 500 words. Use get_recurring_meeting_history for series context. Use export_meeting only when the task needs the complete record including transcripts. To persist an edit, call propose_summary_edit (which can also propose a meeting's first summary) or propose_memo_edit; the result stays pending until a human applies it in the desktop app. List or inspect staged work with list_proposals and get_proposal. decline_proposal discards a pending proposal without changing the meeting. Never invent meeting titles, dates, or ids. If list_meetings returns no meetings, say so. Never access SQLite directly, or claim a proposal was applied. Documentation: https://docs.anarlog.so";

#[derive(Clone)]
struct AnarlogMcpServer {
    db: Arc<anlg_db_core::Db>,
    scope: Option<Arc<str>>,
    is_device_only: bool,
    tool_router: ToolRouter<Self>,
}

const SCOPED_TOOLS: [&str; 5] = [
    "get_meeting",
    "get_meeting_transcript",
    "list_proposals",
    "get_proposal",
    "propose_summary_edit",
];

#[derive(Debug, PartialEq, Eq)]
enum ResourceRequest {
    Meeting {
        meeting_id: String,
    },
    Transcript {
        meeting_id: String,
        offset: u32,
        limit: u32,
    },
    Series {
        series_id: String,
    },
}

impl AnarlogMcpServer {
    fn new(db: Arc<anlg_db_core::Db>) -> Self {
        Self {
            db,
            scope: None,
            is_device_only: false,
            tool_router: Self::tool_router(),
        }
    }

    fn scoped(db: Arc<anlg_db_core::Db>, meeting_id: &str) -> Self {
        let mut tool_router = ToolRouter::new();
        for mut route in Self::tool_router() {
            if !SCOPED_TOOLS.contains(&route.name()) {
                continue;
            }
            if route.name() == "list_proposals" {
                route.attr.description = Some(
                    "List this meeting's pending proposals. Pass next_offset as offset to continue."
                        .into(),
                );
            }
            tool_router.add_route(route);
        }
        Self {
            db,
            scope: Some(meeting_id.into()),
            is_device_only: false,
            tool_router,
        }
    }

    fn check_meeting(&self, meeting_id: &str) -> std::result::Result<(), McpError> {
        match &self.scope {
            Some(scope) if scope.as_ref() != meeting_id => Err(McpError::invalid_params(
                "this MCP server is scoped to a different meeting",
                None,
            )),
            _ => Ok(()),
        }
    }
}

#[tool_router]
impl AnarlogMcpServer {
    #[tool(
        title = "Import recording",
        description = "Create a meeting from a local audio file using the running Anarlog desktop app and its configured providers. May send audio to the configured transcription provider and use paid quota. file_path is on this computer, not a remote host. Returns durable job and meeting IDs. Reuse request_key on retries; poll get_recording_import until done or failed.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<access::RecordingImport>(),
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = true)
    )]
    async fn import_recording(
        &self,
        Parameters(input): Parameters<access::ImportRecordingInput>,
    ) -> std::result::Result<CallToolResult, McpError> {
        if self.is_device_only && !resolves_on_this_computer(Path::new(&input.file_path)) {
            return Err(McpError::invalid_params(policy::RECORDING_ELSEWHERE, None));
        }
        structured(
            &access::import_recording(self.db.pool(), input)
                .await
                .map_err(command_error)?,
        )
    }

    #[tool(
        title = "Get recording import",
        description = "Get durable recording import processing_status, summary_status and error. A failed summary preserves the meeting and transcript. queued requires the desktop app to run.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<access::RecordingImport>(),
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn get_recording_import(
        &self,
        Parameters(input): Parameters<access::GetRecordingImportInput>,
    ) -> std::result::Result<CallToolResult, McpError> {
        structured(
            &access::get_recording_import(self.db.pool(), &input.job_id)
                .await
                .map_err(command_error)?,
        )
    }

    #[tool(
        title = "List meetings",
        description = "List recent Anarlog meetings with pagination metadata. Use query to narrow by title or meeting id and folder_path to scope to a folder and its subfolders, then pass next_offset as offset to continue.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<access::MeetingPage>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_meetings(
        &self,
        Parameters(input): Parameters<access::ListMeetingsInput>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let page = access::list_meetings(self.db.pool(), input)
            .await
            .map_err(command_error)?;
        structured(&page)
    }

    #[tool(
        title = "List folders",
        description = "List Anarlog meeting folders, including empty and parent folders, with pagination metadata. Pass a returned path as list_meetings folder_path. Query matches a case-insensitive path substring.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<access::FolderPage>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_folders(
        &self,
        Parameters(input): Parameters<access::ListFoldersInput>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let page = access::list_folders(self.db.pool(), input)
            .await
            .map_err(command_error)?;
        structured(&page)
    }

    #[tool(
        title = "Get meeting",
        description = "Get one Anarlog meeting with its canonical note, summaries, participants, and action items. Use get_meeting_transcript separately for transcript words.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<access::LocalMeeting>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_meeting(
        &self,
        Parameters(input): Parameters<access::GetMeetingInput>,
    ) -> std::result::Result<CallToolResult, McpError> {
        self.check_meeting(&input.meeting_id)?;
        let meeting = access::get_meeting(self.db.pool(), input)
            .await
            .map_err(command_error)?;
        let meeting = access::local_meeting(self.db.pool(), meeting)
            .await
            .map_err(command_error)?;
        structured(&meeting)
    }

    #[tool(
        title = "Get meeting transcript",
        description = "Get a bounded page of transcript words and readable text for an Anarlog meeting. Pass pagination.next_offset as offset to continue.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<access::TranscriptPage>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_meeting_transcript(
        &self,
        Parameters(input): Parameters<access::GetMeetingTranscriptInput>,
    ) -> std::result::Result<CallToolResult, McpError> {
        self.check_meeting(&input.meeting_id)?;
        let page = access::get_meeting_transcript(self.db.pool(), input)
            .await
            .map_err(command_error)?;
        structured(&page)
    }

    #[tool(
        title = "Get recurring meeting history",
        description = "List meetings in the same recurring series as the supplied meeting, newest first, with pagination metadata.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<access::MeetingPage>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_recurring_meeting_history(
        &self,
        Parameters(input): Parameters<access::GetRecurringMeetingHistoryInput>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let page = access::get_recurring_meeting_history(self.db.pool(), input)
            .await
            .map_err(command_error)?;
        structured(&page)
    }

    #[tool(
        title = "Export meeting",
        description = "Get a complete Anarlog meeting export with notes, summaries, participants, action items, and transcripts.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<access::MeetingExport>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn export_meeting(
        &self,
        Parameters(input): Parameters<access::GetMeetingInput>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let export = access::get_meeting_export(self.db.pool(), input.meeting_id)
            .await
            .map_err(command_error)?;
        structured(&export)
    }

    #[tool(
        title = "Propose summary edit",
        description = "Propose a complete summary replacement, or the first summary when the meeting has none. The proposal stays pending until a human applies it in the Anarlog desktop app. Specify target_id when the meeting has multiple summaries.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<access::Proposal>(),
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn propose_summary_edit(
        &self,
        Parameters(input): Parameters<ProposeSummaryInput>,
    ) -> std::result::Result<CallToolResult, McpError> {
        self.check_meeting(&input.meeting_id)?;
        let proposal = access::create_proposal(
            self.db.pool(),
            access::CreateProposalInput {
                meeting_id: input.meeting_id,
                kind: "summary_replace".to_string(),
                target_id: input.target_id,
                content: input.content,
                source: Some("mcp".to_string()),
            },
        )
        .await
        .map_err(command_error)?;
        structured(&proposal)
    }

    #[tool(
        title = "Propose memo edit",
        description = "Propose a complete memo replacement. The proposal stays pending until a human applies it in the Anarlog desktop app.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<access::Proposal>(),
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn propose_memo_edit(
        &self,
        Parameters(input): Parameters<ProposeMemoInput>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let proposal = access::create_proposal(
            self.db.pool(),
            access::CreateProposalInput {
                meeting_id: input.meeting_id,
                kind: "memo_replace".to_string(),
                target_id: None,
                content: input.content,
                source: Some("mcp".to_string()),
            },
        )
        .await
        .map_err(command_error)?;
        structured(&proposal)
    }

    #[tool(
        title = "List proposals",
        description = "List staged Anarlog meeting proposals. Defaults to pending proposals. Pass status all to include applied and declined rows, and next_offset as offset to continue.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<access::ProposalPage>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_proposals(
        &self,
        Parameters(mut input): Parameters<access::ListProposalsInput>,
    ) -> std::result::Result<CallToolResult, McpError> {
        if let Some(scope) = &self.scope {
            if let Some(meeting_id) = input.meeting_id.as_deref() {
                self.check_meeting(meeting_id)?;
            }
            if input
                .status
                .as_deref()
                .is_some_and(|status| !matches!(status.trim(), "" | "pending"))
            {
                return Err(McpError::invalid_params(
                    "this MCP server lists pending proposals only",
                    None,
                ));
            }
            input.meeting_id = Some(scope.to_string());
        }
        let page = access::list_proposals(self.db.pool(), input)
            .await
            .map_err(command_error)?;
        structured(&page)
    }

    #[tool(
        title = "Get proposal",
        description = "Get one staged Anarlog proposal, including its unified diff. The proposal is not applied.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<access::Proposal>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_proposal(
        &self,
        Parameters(input): Parameters<access::GetProposalInput>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let proposal = access::get_proposal(self.db.pool(), input).await;
        let Some(scope) = &self.scope else {
            return structured(&proposal.map_err(command_error)?);
        };
        match proposal {
            Ok(proposal)
                if proposal.meeting_id == scope.as_ref() && proposal.status == "pending" =>
            {
                structured(&proposal)
            }
            Ok(_) | Err(access::Error::NotFound(_)) => {
                Err(McpError::invalid_params("proposal not found", None))
            }
            Err(error) => Err(command_error(error)),
        }
    }

    #[tool(
        title = "Decline proposal",
        description = "Decline a pending proposal without changing the meeting. Applied proposals cannot be declined.",
        output_schema = rmcp::handler::server::tool::schema_for_type::<access::Proposal>(),
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn decline_proposal(
        &self,
        Parameters(input): Parameters<access::DeclineProposalInput>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let proposal = access::decline_proposal(self.db.pool(), input)
            .await
            .map_err(command_error)?;
        structured(&proposal)
    }
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
struct ProposeSummaryInput {
    meeting_id: String,
    content: String,
    target_id: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
struct ProposeMemoInput {
    meeting_id: String,
    content: String,
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for AnarlogMcpServer {
    fn get_info(&self) -> ServerInfo {
        let instructions = match &self.scope {
            Some(scope) => format!(
                "Local access to one Anarlog meeting, id {scope}. This server is scoped to that meeting: every meeting_id must be {scope}, and other meetings, folders, series, and resources are unavailable. Call get_meeting for its note, summaries, participants, and action items, and get_meeting_transcript for bounded transcript pages; continue with pagination.next_offset. To stage a summary, call propose_summary_edit; it can also propose the meeting's first summary. The proposal stays pending until a human applies it in the desktop app. list_proposals and get_proposal show this meeting's pending proposals. Never access SQLite directly, or claim a proposal was applied. Documentation: https://docs.anarlog.so"
            ),
            None => DEFAULT_INSTRUCTIONS.to_string(),
        };
        ServerInfo::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_protocol_version(ProtocolVersion::V_2026_07_28)
        .with_server_info(Implementation::new("anarlog", crate::VERSION))
        .with_instructions(instructions)
    }

    async fn list_resources(
        &self,
        params: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourcesResult, McpError> {
        if let Some(scope) = &self.scope {
            let meeting = access::get_meeting(
                self.db.pool(),
                access::GetMeetingInput {
                    meeting_id: scope.to_string(),
                },
            )
            .await
            .map_err(command_error)?;
            let name = if meeting.title.trim().is_empty() {
                "Untitled meeting".to_string()
            } else {
                meeting.title
            };
            return Ok(ListResourcesResult::with_all_items(vec![
                Resource::new(format!("anarlog://meetings/{scope}"), name.clone())
                    .with_description("Anarlog meeting context")
                    .with_mime_type("text/markdown"),
                Resource::new(
                    format!("anarlog://meetings/{scope}/transcript"),
                    format!("{name} transcript"),
                )
                .with_description("A bounded page of meeting transcript text")
                .with_mime_type("text/plain"),
            ]));
        }
        let offset = params
            .and_then(|params| params.cursor)
            .map(|cursor| {
                cursor.parse::<u32>().map_err(|_| {
                    McpError::invalid_params("resource cursor must be an integer", None)
                })
            })
            .transpose()?
            .unwrap_or(0);
        let page = access::list_meetings(
            self.db.pool(),
            access::ListMeetingsInput {
                query: None,
                series_id: None,
                folder_path: None,
                limit: Some(access::DEFAULT_LIST_LIMIT),
                offset: Some(offset),
            },
        )
        .await
        .map_err(command_error)?;
        let next_cursor = page.pagination.next_offset.map(|offset| offset.to_string());
        let resources = page
            .meetings
            .into_iter()
            .map(|meeting| {
                let name = if meeting.title.trim().is_empty() {
                    "Untitled meeting".to_string()
                } else {
                    meeting.title
                };
                Resource::new(format!("anarlog://meetings/{}", meeting.id), name)
                    .with_description("Anarlog meeting context")
                    .with_mime_type("text/markdown")
            })
            .collect();

        let mut result = ListResourcesResult::with_all_items(resources);
        result.next_cursor = next_cursor;
        Ok(result)
    }

    async fn list_resource_templates(
        &self,
        _params: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourceTemplatesResult, McpError> {
        if self.scope.is_some() {
            return Ok(ListResourceTemplatesResult::with_all_items(vec![]));
        }
        Ok(ListResourceTemplatesResult::with_all_items(vec![
            ResourceTemplate::new("anarlog://meetings/{meeting_id}", "Anarlog meeting")
                .with_description("Meeting metadata, note, summaries, people, and action items")
                .with_mime_type("text/markdown"),
            ResourceTemplate::new(
                "anarlog://meetings/{meeting_id}/transcript{?offset,limit}",
                "Anarlog meeting transcript",
            )
            .with_description("A bounded page of meeting transcript text")
            .with_mime_type("text/plain"),
            ResourceTemplate::new("anarlog://series/{series_id}", "Anarlog meeting series")
                .with_description("Recurring meeting history")
                .with_mime_type("text/markdown"),
        ]))
    }

    async fn read_resource(
        &self,
        params: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceResponse, McpError> {
        let request = parse_resource_uri(&params.uri)?;
        if let Some(scope) = &self.scope {
            let in_scope = match &request {
                ResourceRequest::Meeting { meeting_id }
                | ResourceRequest::Transcript { meeting_id, .. } => meeting_id == scope.as_ref(),
                ResourceRequest::Series { .. } => false,
            };
            if !in_scope {
                return Err(McpError::invalid_params(
                    "resource is outside the meeting this MCP server is scoped to",
                    None,
                ));
            }
        }
        let contents = match request {
            ResourceRequest::Meeting { meeting_id } => {
                let meeting =
                    access::get_meeting(self.db.pool(), access::GetMeetingInput { meeting_id })
                        .await
                        .map_err(command_error)?;
                ResourceContents::text(meeting.to_markdown(), params.uri)
                    .with_mime_type("text/markdown")
            }
            ResourceRequest::Transcript {
                meeting_id,
                offset,
                limit,
            } => {
                let page = access::get_meeting_transcript(
                    self.db.pool(),
                    access::GetMeetingTranscriptInput {
                        meeting_id,
                        offset: Some(offset),
                        limit: Some(limit),
                    },
                )
                .await
                .map_err(command_error)?;
                ResourceContents::text(page.text, params.uri).with_mime_type("text/plain")
            }
            ResourceRequest::Series { series_id } => {
                let page = access::list_meetings(
                    self.db.pool(),
                    access::ListMeetingsInput {
                        query: None,
                        series_id: Some(series_id),
                        folder_path: None,
                        limit: Some(100),
                        offset: Some(0),
                    },
                )
                .await
                .map_err(command_error)?;
                let text = page
                    .meetings
                    .into_iter()
                    .map(|meeting| {
                        let title = if meeting.title.is_empty() {
                            "Untitled"
                        } else {
                            &meeting.title
                        };
                        let date = if meeting.started_at.is_empty() {
                            &meeting.created_at
                        } else {
                            &meeting.started_at
                        };
                        format!("- {date} — [{title}](anarlog://meetings/{})", meeting.id)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                ResourceContents::text(text, params.uri).with_mime_type("text/markdown")
            }
        };

        Ok(ReadResourceResult::new(vec![contents]).into())
    }
}

pub async fn serve(
    db: Arc<anlg_db_core::Db>,
    meeting_id: Option<String>,
    is_device_only: bool,
) -> crate::Result<()> {
    let mut server = match meeting_id {
        Some(meeting_id) => {
            access::get_meeting(
                db.pool(),
                access::GetMeetingInput {
                    meeting_id: meeting_id.clone(),
                },
            )
            .await?;
            AnarlogMcpServer::scoped(db, &meeting_id)
        }
        None => AnarlogMcpServer::new(db),
    };
    server.is_device_only = is_device_only;
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|error| Error::operation("start MCP server", error.to_string()))?;
    running
        .waiting()
        .await
        .map_err(|error| Error::operation("run MCP server", error.to_string()))?;
    Ok(())
}

fn parse_resource_uri(uri: &str) -> std::result::Result<ResourceRequest, McpError> {
    let url = url::Url::parse(uri)
        .map_err(|_| McpError::invalid_params("invalid Anarlog resource URI", None))?;
    if url.scheme() != "anarlog" {
        return Err(McpError::invalid_params(
            "resource URI must use the anarlog scheme",
            None,
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| McpError::invalid_params("resource URI is missing a type", None))?;
    let segments = url
        .path_segments()
        .map(|segments| {
            segments
                .filter(|segment| !segment.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    match (host, segments.as_slice()) {
        ("meetings", [meeting_id]) => Ok(ResourceRequest::Meeting {
            meeting_id: (*meeting_id).to_string(),
        }),
        ("meetings", [meeting_id, "transcript"]) => {
            let mut offset = 0;
            let mut limit = access::DEFAULT_TRANSCRIPT_LIMIT;
            for (key, value) in url.query_pairs() {
                match key.as_ref() {
                    "offset" => {
                        offset = value.parse().map_err(|_| {
                            McpError::invalid_params("transcript offset must be an integer", None)
                        })?;
                    }
                    "limit" => {
                        limit = value.parse::<u32>().map_err(|_| {
                            McpError::invalid_params("transcript limit must be an integer", None)
                        })?;
                    }
                    _ => {}
                }
            }
            Ok(ResourceRequest::Transcript {
                meeting_id: (*meeting_id).to_string(),
                offset,
                limit: limit.clamp(1, access::MAX_TRANSCRIPT_LIMIT),
            })
        }
        ("series", [series_id]) => Ok(ResourceRequest::Series {
            series_id: (*series_id).to_string(),
        }),
        _ => Err(McpError::invalid_params(
            "unsupported Anarlog resource URI",
            None,
        )),
    }
}

fn structured(value: &impl Serialize) -> std::result::Result<CallToolResult, McpError> {
    serde_json::to_value(value)
        .map(CallToolResult::structured)
        .map_err(internal_error)
}

fn internal_error(error: impl std::fmt::Display) -> McpError {
    McpError::internal_error(error.to_string(), None)
}

fn command_error(error: access::Error) -> McpError {
    match error {
        access::Error::NotFound(what) => {
            McpError::invalid_params(format!("{what} not found"), None)
        }
        other => internal_error(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::transport::{IntoTransport, Transport};
    use serde_json::Value;

    #[test]
    fn parses_supported_resource_uris_and_bounds_transcript_limit() {
        assert_eq!(
            parse_resource_uri("anarlog://meetings/meeting-1").unwrap(),
            ResourceRequest::Meeting {
                meeting_id: "meeting-1".to_string()
            }
        );
        assert_eq!(
            parse_resource_uri("anarlog://meetings/meeting-1/transcript?offset=4&limit=900")
                .unwrap(),
            ResourceRequest::Transcript {
                meeting_id: "meeting-1".to_string(),
                offset: 4,
                limit: access::MAX_TRANSCRIPT_LIMIT,
            }
        );
        assert!(parse_resource_uri("file:///tmp/meeting").is_err());
    }

    #[tokio::test]
    async fn list_tool_returns_structured_meeting_data() {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        anlg_db_app::prepare_schema(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, title, started_at, folder_path)
             VALUES
             ('meeting-1', 'Planning', '2026-07-13', 'Clients/ACME'),
             ('meeting-2', 'Planning retro', '2026-07-12', '')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let server = AnarlogMcpServer::new(Arc::new(db));

        let result = server
            .list_meetings(Parameters(access::ListMeetingsInput {
                query: Some("plan".to_string()),
                series_id: None,
                folder_path: Some("Clients".to_string()),
                limit: None,
                offset: None,
            }))
            .await
            .unwrap();

        let meetings = result.structured_content.unwrap();
        assert_eq!(meetings["meetings"][0]["id"], "meeting-1");
        assert_eq!(meetings["meetings"][0]["title"], "Planning");
        assert_eq!(meetings["meetings"][0]["folder_path"], "Clients/ACME");
        assert_eq!(meetings["pagination"]["returned"], 1);
        assert!(meetings["pagination"]["next_offset"].is_null());

        let unfiled = server
            .get_meeting(Parameters(access::GetMeetingInput {
                meeting_id: "meeting-2".to_string(),
            }))
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert!(unfiled["folder_path"].is_null());

        let folders = server
            .list_folders(Parameters(access::ListFoldersInput::default()))
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(folders["folders"][1]["path"], "Clients/ACME");
        assert_eq!(folders["folders"][1]["name"], "ACME");
        assert_eq!(folders["folders"][1]["parent_path"], "Clients");
        assert!(folders["folders"][0]["parent_path"].is_null());

        let invalid = server
            .list_meetings(Parameters(access::ListMeetingsInput {
                folder_path: Some("/Clients".to_string()),
                ..Default::default()
            }))
            .await;
        assert!(invalid.is_err());
    }

    #[tokio::test]
    async fn device_only_imports_look_only_at_files_on_this_computer() {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        anlg_db_app::prepare_schema(&db).await.unwrap();
        let mut server = AnarlogMcpServer::new(Arc::new(db));
        server.is_device_only = true;
        let refusal = |path: &str| {
            let input = access::ImportRecordingInput {
                file_path: path.to_owned(),
                title: None,
                folder_path: None,
                request_key: None,
            };
            let server = &server;
            async move {
                server
                    .import_recording(Parameters(input))
                    .await
                    .unwrap_err()
                    .message
            }
        };
        assert_eq!(
            refusal("//server.invalid/share/a.wav").await,
            policy::RECORDING_ELSEWHERE
        );
        let local = tempfile::tempdir().unwrap().path().join("a.wav");
        for path in [local.to_str().unwrap(), "a.wav"] {
            assert!(refusal(path).await.contains("Open the updated Anarlog"));
        }
    }

    #[tokio::test]
    async fn client_server_handshake_lists_tools_and_resources() {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        anlg_db_app::prepare_schema(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, title, started_at) VALUES ('meeting-1', 'Planning', '2026-07-13')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let server = AnarlogMcpServer::new(Arc::new(db));
        let info = server.get_info();
        let server_handle = tokio::spawn(async move { server.serve(server_transport).await });

        let client = ().serve(client_transport).await.unwrap();
        let tools = client.list_all_tools().await.unwrap();
        let templates = client.list_all_resource_templates().await.unwrap();
        let resources = client.list_all_resources().await.unwrap();
        insta::assert_json_snapshot!(
            "mcp_contract",
            canonicalize_json(serde_json::json!({
                "protocol_version": info.protocol_version,
                "instructions": info.instructions,
                "tools": tools,
                "resource_templates": templates,
            }))
        );

        let mut tool_names = tools
            .iter()
            .map(|tool| tool.name.to_string())
            .collect::<Vec<_>>();
        tool_names.sort();
        assert_eq!(
            tool_names,
            [
                "decline_proposal",
                "export_meeting",
                "get_meeting",
                "get_meeting_transcript",
                "get_proposal",
                "get_recording_import",
                "get_recurring_meeting_history",
                "import_recording",
                "list_folders",
                "list_meetings",
                "list_proposals",
                "propose_memo_edit",
                "propose_summary_edit",
            ]
        );
        let mcp_docs = include_str!("../../../docs/reference/mcp.mdx");
        let mcp_skill = include_str!("../../../skills/anarlog/references/mcp.md");
        for tool_name in &tool_names {
            assert!(
                mcp_docs.contains(tool_name),
                "MCP docs are missing `{tool_name}`"
            );
            assert!(
                mcp_skill.contains(tool_name),
                "Anarlog skill is missing `{tool_name}`"
            );
        }
        for tool in tools {
            let properties = tool
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
                .expect("tool input properties");
            for parameter in properties.keys() {
                assert!(
                    mcp_docs.contains(&format!("`{parameter}`")),
                    "MCP docs are missing `{parameter}`"
                );
            }
            assert_eq!(
                tool.output_schema
                    .as_ref()
                    .and_then(|schema| schema.get("type"))
                    .and_then(Value::as_str),
                Some("object")
            );
            let annotations = tool.annotations.expect("tool annotations");
            let write_tool = matches!(
                tool.name.as_ref(),
                "propose_summary_edit"
                    | "propose_memo_edit"
                    | "decline_proposal"
                    | "import_recording"
            );
            assert_eq!(annotations.read_only_hint, Some(!write_tool));
            assert_eq!(annotations.destructive_hint, Some(false));
            assert_eq!(annotations.idempotent_hint, Some(!write_tool));
            assert_eq!(
                annotations.open_world_hint,
                Some(tool.name == "import_recording")
            );
        }

        let mut template_contract = templates
            .iter()
            .map(|template| {
                (
                    template.name.clone(),
                    template.uri_template.clone(),
                    template.annotations.clone(),
                )
            })
            .collect::<Vec<_>>();
        template_contract.sort_by(|left, right| left.1.cmp(&right.1));
        assert_eq!(
            template_contract,
            [
                (
                    "Anarlog meeting".to_string(),
                    "anarlog://meetings/{meeting_id}".to_string(),
                    None,
                ),
                (
                    "Anarlog meeting transcript".to_string(),
                    "anarlog://meetings/{meeting_id}/transcript{?offset,limit}".to_string(),
                    None,
                ),
                (
                    "Anarlog meeting series".to_string(),
                    "anarlog://series/{series_id}".to_string(),
                    None,
                ),
            ]
        );
        for (_, uri, _) in &template_contract {
            assert!(mcp_docs.contains(uri), "MCP docs are missing `{uri}`");
            assert!(mcp_skill.contains(uri), "Anarlog skill is missing `{uri}`");
        }
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].name, "Planning");
        assert_eq!(resources[0].uri, "anarlog://meetings/meeting-1");
        assert!(resources[0].annotations.is_none());

        client.cancel().await.unwrap();
        let server = server_handle.await.unwrap().unwrap();
        server.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn current_client_discovers_and_lists_tools_without_initialize() {
        let db = Arc::new(anlg_db_core::Db::connect_memory_plain().await.unwrap());
        anlg_db_app::prepare_schema(&db).await.unwrap();
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let server = AnarlogMcpServer::new(db);
        let server_task =
            tokio::spawn(async move { server.serve(server_transport).await.unwrap() });
        let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

        let mut discover = DiscoverRequest::new(DiscoverRequestParams {});
        discover.extensions.insert(current_client_meta());
        client
            .send(ClientJsonRpcMessage::request(
                ClientRequest::DiscoverRequest(discover),
                RequestId::Number(1),
            ))
            .await
            .unwrap();
        let discover = client.receive().await.unwrap();
        let discover = serde_json::to_value(discover).unwrap();
        assert!(
            discover["result"]["supportedVersions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|version| version == "2026-07-28")
        );

        let mut list_tools = ListToolsRequest {
            method: Default::default(),
            params: None,
            extensions: Default::default(),
        };
        list_tools.extensions.insert(current_client_meta());
        client
            .send(ClientJsonRpcMessage::request(
                ClientRequest::ListToolsRequest(list_tools),
                RequestId::Number(2),
            ))
            .await
            .unwrap();
        let tools = client.receive().await.unwrap();
        let tools = serde_json::to_value(tools).unwrap();
        assert_eq!(tools["result"]["resultType"], "complete");
        assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 13);

        drop(client);
        server_task.await.unwrap().cancel().await.unwrap();
    }

    async fn scoped_client() -> (
        Arc<anlg_db_core::Db>,
        rmcp::service::RunningService<rmcp::RoleClient, ()>,
    ) {
        let db = Arc::new(anlg_db_core::Db::connect_memory_plain().await.unwrap());
        anlg_db_app::prepare_schema(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, title, started_at) VALUES
             ('meeting-1', 'Planning', '2026-07-13'),
             ('meeting-2', 'Board review', '2026-07-12');
             INSERT INTO transcripts (id, session_id, words_json) VALUES
             ('t-1', 'meeting-1', '[{\"id\":\"w1\",\"text\":\"Ship\",\"start_ms\":0,\"end_ms\":100,\"channel\":0}]'),
             ('t-2', 'meeting-2', '[{\"id\":\"w2\",\"text\":\"Acquisition\",\"start_ms\":0,\"end_ms\":100,\"channel\":0}]')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let server = AnarlogMcpServer::scoped(db.clone(), "meeting-1");
        tokio::spawn(async move {
            server
                .serve(server_transport)
                .await
                .unwrap()
                .waiting()
                .await
        });
        (db, ().serve(client_transport).await.unwrap())
    }

    fn call(name: &'static str, arguments: Value) -> CallToolRequestParams {
        CallToolRequestParams::new(name).with_arguments(arguments.as_object().unwrap().clone())
    }

    #[tokio::test]
    async fn scoped_server_exposes_only_the_selected_meeting() {
        let (_db, client) = scoped_client().await;

        let mut tools = client
            .list_all_tools()
            .await
            .unwrap()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect::<Vec<_>>();
        tools.sort();
        assert_eq!(
            tools,
            [
                "get_meeting",
                "get_meeting_transcript",
                "get_proposal",
                "list_proposals",
                "propose_summary_edit",
            ]
        );
        assert!(
            client
                .list_all_resource_templates()
                .await
                .unwrap()
                .is_empty()
        );
        let resources = client
            .list_all_resources()
            .await
            .unwrap()
            .into_iter()
            .map(|resource| resource.uri.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            resources,
            [
                "anarlog://meetings/meeting-1",
                "anarlog://meetings/meeting-1/transcript",
            ]
        );

        let meeting = client
            .call_tool(call(
                "get_meeting",
                serde_json::json!({"meeting_id": "meeting-1"}),
            ))
            .await
            .unwrap();
        assert_eq!(meeting.structured_content.unwrap()["title"], "Planning");
        let transcript = client
            .read_resource(ReadResourceRequestParams::new(
                "anarlog://meetings/meeting-1/transcript",
            ))
            .await
            .unwrap();
        assert!(serde_json::to_string(&transcript).unwrap().contains("Ship"));

        for (name, arguments) in [
            (
                "get_meeting",
                serde_json::json!({"meeting_id": "meeting-2"}),
            ),
            (
                "get_meeting_transcript",
                serde_json::json!({"meeting_id": "meeting-2"}),
            ),
            ("list_meetings", serde_json::json!({})),
            (
                "export_meeting",
                serde_json::json!({"meeting_id": "meeting-2"}),
            ),
            (
                "list_proposals",
                serde_json::json!({"meeting_id": "meeting-2"}),
            ),
        ] {
            let error = client.call_tool(call(name, arguments)).await.unwrap_err();
            assert!(
                !error.to_string().contains("Board review"),
                "{name}: {error}"
            );
        }
        for uri in [
            "anarlog://meetings/meeting-2",
            "anarlog://meetings/meeting-2/transcript",
            "anarlog://series/series-1",
        ] {
            assert!(
                client
                    .read_resource(ReadResourceRequestParams::new(uri))
                    .await
                    .is_err(),
                "{uri}"
            );
        }
        client.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn scoped_server_stages_and_shows_only_its_meetings_proposals() {
        let (db, client) = scoped_client().await;
        let other = access::create_proposal(
            db.pool(),
            access::CreateProposalInput {
                meeting_id: "meeting-2".to_string(),
                kind: "summary".to_string(),
                target_id: None,
                content: "Board decisions".to_string(),
                source: Some("cli".to_string()),
            },
        )
        .await
        .unwrap();

        let created = client
            .call_tool(call(
                "propose_summary_edit",
                serde_json::json!({"meeting_id": "meeting-1", "content": "## Decisions\n- Ship"}),
            ))
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(created["kind"], "summary_create");
        assert_eq!(created["status"], "pending");

        let listed = client
            .call_tool(call("list_proposals", serde_json::json!({})))
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(listed["proposals"].as_array().unwrap().len(), 1);
        assert_eq!(listed["proposals"][0]["id"], created["id"]);

        let foreign = client
            .call_tool(call(
                "get_proposal",
                serde_json::json!({"proposal_id": other.id}),
            ))
            .await
            .unwrap_err()
            .to_string();
        let unknown = client
            .call_tool(call(
                "get_proposal",
                serde_json::json!({"proposal_id": "missing-proposal"}),
            ))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(foreign, unknown);
        assert!(!unknown.contains("missing-proposal"), "{unknown}");
        assert!(
            client
                .call_tool(call(
                    "propose_summary_edit",
                    serde_json::json!({"meeting_id": "meeting-2", "content": "Other"}),
                ))
                .await
                .is_err()
        );
        assert!(
            client
                .call_tool(call("list_proposals", serde_json::json!({"status": "all"})))
                .await
                .is_err()
        );
        let page = access::list_proposals(
            db.pool(),
            access::ListProposalsInput {
                status: Some("all".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(page.proposals.len(), 2);
        client.cancel().await.unwrap();
    }

    fn current_client_meta() -> RequestMetaObject {
        RequestMetaObject::with_client_context(
            ProtocolVersion::V_2026_07_28,
            Implementation::new("anarlog-test", "1.0.0"),
            ClientCapabilities::default(),
        )
    }

    fn canonicalize_json(value: Value) -> Value {
        match value {
            Value::Object(object) => Value::Object(
                object
                    .into_iter()
                    .map(|(key, value)| (key, canonicalize_json(value)))
                    .collect::<std::collections::BTreeMap<_, _>>()
                    .into_iter()
                    .collect(),
            ),
            Value::Array(values) => {
                Value::Array(values.into_iter().map(canonicalize_json).collect())
            }
            value => value,
        }
    }
}
