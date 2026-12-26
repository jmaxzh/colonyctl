//! Generation of the public JSON Schemas (`docs/schemas/`) and of the board's TypeScript
//! bindings (`web/src/generated/`).
//!
//! The crate's tests regenerate both and fail when the committed files are stale; set
//! `QARIG_UPDATE_GENERATED=1` to rewrite them.

use std::path::Path;

use schemars::{JsonSchema, Schema, SchemaGenerator, generate::SchemaSettings};
use ts_rs::TS;

use crate::api::{self, mcp};
use crate::config::{HubConfig, NodeConfig};
use crate::node::{self, blob};

fn root<T: JsonSchema>(name: &'static str) -> (&'static str, Schema) {
    let generator = SchemaGenerator::new(SchemaSettings::draft2020_12());
    (name, generator.into_root_schema_for::<T>())
}

/// Every published JSON Schema, as `(file stem, schema)`. The file is
/// `docs/schemas/<file stem>.json`.
pub fn json_schemas() -> Vec<(&'static str, Schema)> {
    vec![
        // Node protocol.
        root::<node::NodeFrame>("node-frame"),
        root::<node::HubFrame>("hub-frame"),
        root::<blob::BlobStatus>("blob-status"),
        root::<blob::BlobUploadQuery>("blob-upload-query"),
        root::<blob::BlobError>("blob-error"),
        // HTTP API.
        root::<api::DispatchRequest>("dispatch-request"),
        root::<api::DispatchResponse>("dispatch-response"),
        root::<api::RunRequest>("run-request"),
        root::<api::ApiError>("api-error"),
        root::<api::ListJobsQuery>("list-jobs-query"),
        root::<api::JobList>("job-list"),
        root::<api::JobView>("job-view"),
        root::<api::StepsQuery>("steps-query"),
        root::<api::StepList>("step-list"),
        root::<api::TaskView>("task-view"),
        root::<api::ListTasksQuery>("list-tasks-query"),
        root::<api::TaskList>("task-list"),
        root::<api::NodeView>("node-view"),
        root::<api::AddNodeRequest>("add-node-request"),
        root::<api::AddNodeResponse>("add-node-response"),
        root::<api::NodeActionRequest>("node-action-request"),
        root::<api::NodeActionResponse>("node-action-response"),
        root::<api::ForgetNodeResponse>("forget-node-response"),
        root::<api::AgentView>("agent-view"),
        root::<api::UploadQuery>("upload-query"),
        root::<api::UploadStatus>("upload-status"),
        root::<api::WaitRequest>("wait-request"),
        root::<api::WaitResponse>("wait-response"),
        root::<api::StopRequest>("stop-request"),
        root::<api::JobActionResponse>("job-action-response"),
        root::<api::JobReport>("job-report"),
        root::<api::TaskReport>("task-report"),
        root::<api::ReviewCheckRequest>("review-check-request"),
        root::<api::SendMessageRequest>("send-message-request"),
        root::<api::MessageView>("message-view"),
        root::<api::ContinueRequest>("continue-request"),
        root::<api::BoardSnapshot>("board-snapshot"),
        root::<api::BoardEvent>("board-event"),
        // MCP tool parameters.
        root::<mcp::ListJobsParams>("mcp-list-jobs"),
        root::<mcp::JobParams>("mcp-get-job"),
        root::<mcp::GetJobStepsParams>("mcp-get-job-steps"),
        root::<mcp::DispatchJobParams>("mcp-dispatch-job"),
        root::<mcp::RunCommandParams>("mcp-run-command"),
        root::<mcp::WaitJobsParams>("mcp-wait-jobs"),
        root::<mcp::StopJobParams>("mcp-stop-job"),
        root::<mcp::GetReportParams>("mcp-get-report"),
        root::<mcp::ReviewCheckParams>("mcp-review-check"),
        root::<mcp::SendMessageParams>("mcp-send-message"),
        root::<mcp::ContinueJobParams>("mcp-continue-job"),
        // Configuration files.
        root::<HubConfig>("hub-config"),
        root::<NodeConfig>("node-config"),
    ]
}

/// The `ts-rs` configuration used for the board: 64-bit integers become `number` (ids,
/// counts and byte sizes stay far below 2^53).
pub fn typescript_config(out_dir: &Path) -> ts_rs::Config {
    ts_rs::Config::new()
        .with_large_int("number")
        .with_out_dir(out_dir)
}

/// Writes the TypeScript bindings of every API type, and of everything they refer to,
/// into `out_dir` (one file per type). Existing files are merged by `ts-rs`, so export
/// into an empty directory.
pub fn export_typescript(out_dir: &Path) -> Result<(), ts_rs::ExportError> {
    let cfg = typescript_config(out_dir);
    api::DispatchRequest::export_all(&cfg)?;
    api::DispatchResponse::export_all(&cfg)?;
    api::StopRequest::export_all(&cfg)?;
    api::JobActionResponse::export_all(&cfg)?;
    api::ListJobsQuery::export_all(&cfg)?;
    api::JobList::export_all(&cfg)?;
    api::StepsQuery::export_all(&cfg)?;
    api::StepList::export_all(&cfg)?;
    api::ApiError::export_all(&cfg)?;
    api::JobView::export_all(&cfg)?;
    api::StepView::export_all(&cfg)?;
    api::TaskView::export_all(&cfg)?;
    api::ListTasksQuery::export_all(&cfg)?;
    api::TaskList::export_all(&cfg)?;
    api::NodeView::export_all(&cfg)?;
    api::AgentView::export_all(&cfg)?;
    api::WaitRequest::export_all(&cfg)?;
    api::WaitResponse::export_all(&cfg)?;
    api::JobReport::export_all(&cfg)?;
    api::TaskReport::export_all(&cfg)?;
    api::ReviewCheckRequest::export_all(&cfg)?;
    api::BoardSnapshot::export_all(&cfg)?;
    api::BoardEvent::export_all(&cfg)?;
    Ok(())
}
