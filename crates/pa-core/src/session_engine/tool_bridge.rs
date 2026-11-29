//! Bridge pa-core tool definitions into the pa-agent loop's `AgentTool`
//! (TS `createAgentSession` passes `ToolDefinition`s to the loop
//! unchanged; this adapter is the Rust equivalent).

use std::sync::Arc;

use pa_agent::abort::AbortSignal;
use pa_agent::types::{
    AgentTool,
    AgentToolResult,
    AgentToolUpdateCallback,
    ToolExecutionMode as LoopToolExecutionMode,
    ToolResultContent,
};
use pa_types::ai::{PYTHON_TOOL_NAME, is_python_tool_name};

use crate::tools::tool_definition::{ExecutionMode, ToolDefinition, ToolExecutionResult};

/// A loop-visible tool backed by a pa-core definition.
pub struct ToolDefinitionBridge {
    definition: ToolDefinition,
}

impl ToolDefinitionBridge {
    #[must_use]
    pub fn new(definition: ToolDefinition) -> Self {
        Self { definition }
    }
}

fn convert_content(result: ToolExecutionResult) -> Vec<ToolResultContent> {
    convert_content_blocks(result.content)
}

fn convert_content_blocks(
    blocks: Vec<crate::tools::tool_definition::ToolContentBlock>,
) -> Vec<ToolResultContent> {
    blocks
        .into_iter()
        .map(|block| match block {
            crate::tools::tool_definition::ToolContentBlock::Text { text } => {
                ToolResultContent::text(text)
            }
            crate::tools::tool_definition::ToolContentBlock::Image { data, mime_type } => {
                ToolResultContent::Image(pa_agent::types::ImageContent { data, mime_type })
            }
        })
        .collect()
}

impl AgentTool for ToolDefinitionBridge {
    fn name(&self) -> &str {
        &self.definition.name
    }

    fn description(&self) -> &str {
        &self.definition.description
    }

    fn parameters(&self) -> &serde_json::Value {
        &self.definition.parameters
    }

    fn label(&self) -> &str {
        &self.definition.label
    }

    fn prepare_arguments(&self, args: &serde_json::Value) -> Option<serde_json::Value> {
        self.definition
            .prepare_arguments
            .as_ref()
            .map(|prepare| prepare(args.clone()))
    }

    fn accepts_alias(&self, name: &str) -> bool {
        self.definition.name == PYTHON_TOOL_NAME && is_python_tool_name(name)
    }

    fn execute(
        self: Arc<Self>,
        tool_call_id: String,
        params: serde_json::Value,
        signal: AbortSignal,
        on_update: AgentToolUpdateCallback,
    ) -> pa_agent::BoxFut<'static, anyhow::Result<AgentToolResult>> {
        let definition = self.definition.clone();
        Box::pin(async move {
            let abort = crate::tools::tool_definition::AbortSignal::new();
            {
                // Wire the loop's signal into the tool's cancellation token.
                let abort = abort.clone();
                let signal = signal.clone();
                tokio::spawn(async move {
                    // Park on the signal's watch channel: an abort fires the token
                    // immediately, and an uninterrupted call leaves no wake-up work behind —
                    // a completed tool call must not keep a 10 ms polling task alive.
                    signal.aborted().await;
                    abort.cancel();
                });
            }
            // Streamed tool updates become `tool_execution_update` events — the same
            // in-flight previews TS forwards; the loop's callback owns the gating.
            let tool_on_update: Option<crate::tools::tool_definition::OnUpdate> =
                Some(Arc::new(move |update| {
                    on_update(AgentToolResult {
                        content: convert_content_blocks(update.content),
                        details: update.details.unwrap_or(serde_json::Value::Null),
                        is_error: false,
                        terminate: None,
                        host_facts: serde_json::Value::Null,
                    });
                }));
            let f = definition.execute.clone();
            let mut result: ToolExecutionResult =
                f(&tool_call_id, params, Some(abort), tool_on_update).await?;
            let details = result.details.clone().unwrap_or(serde_json::Value::Null);
            let host_facts = std::mem::take(&mut result.host_facts);
            let is_error = result.is_error;
            let terminate = result.terminate;
            Ok(AgentToolResult {
                content: convert_content(result),
                details,
                is_error,
                terminate,
                host_facts,
            })
        })
    }

    fn execution_mode(&self) -> Option<LoopToolExecutionMode> {
        // The pa-core contract has no parallel variant; sequential tools
        // carry the only override.
        (self.definition.execution_mode == Some(ExecutionMode::Sequential))
            .then_some(LoopToolExecutionMode::Sequential)
    }
}

/// Wrap a definition in the loop's tool trait.
#[must_use]
pub fn bridge_tool(definition: ToolDefinition) -> Arc<dyn AgentTool> {
    Arc::new(ToolDefinitionBridge::new(definition))
}
