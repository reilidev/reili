use crate::outbound::agents::connector::ToolCatalogEntry;
use crate::outbound::agents::mcp::support;
use crate::outbound::datadog::mcp_client::{self, DatadogMcpAuth, DatadogMcpHttpClient};
use reili_core::error::PortError;
use reili_core::tool_selection::{ToolNamePattern, ToolSelection};
use rig::tool::{DynamicTool, ToolOutput};
use rmcp::model::Tool;
use tracing::{info, warn};

const DATADOG_MCP_SOURCE_LABEL: &str = "Datadog";

#[derive(Clone)]
pub struct DatadogMcpToolset {
    tools: Vec<Tool>,
    client: DatadogMcpHttpClient,
}

impl DatadogMcpToolset {
    #[must_use]
    pub fn sub_agent_tools(&self) -> Vec<DynamicTool> {
        self.tools
            .iter()
            .map(|tool| build_datadog_mcp_tool(tool.clone(), self.client.clone()))
            .collect()
    }

    /// Catalog entries matching the tools [`Self::sub_agent_tools`] can supply.
    #[must_use]
    pub fn sub_agent_catalog_entries(&self) -> Vec<ToolCatalogEntry> {
        build_sub_agent_catalog_entries(&self.tools)
    }
}

fn build_sub_agent_catalog_entries(tools: &[Tool]) -> Vec<ToolCatalogEntry> {
    tools
        .iter()
        .map(|tool| ToolCatalogEntry::new(&tool.name, catalog_summary(tool)))
        .collect()
}

/// Only the first line of the server's description: the lead needs enough signal to pick tools, and
/// the full schema is injected into the spawned sub-agent.
fn catalog_summary(tool: &Tool) -> &str {
    tool.description
        .as_deref()
        .and_then(|description| description.trim().lines().next())
        .unwrap_or_default()
}

pub(crate) async fn connect_datadog_mcp_toolset(
    site: &str,
    auth: DatadogMcpAuth,
    selection: &ToolSelection,
) -> Result<DatadogMcpToolset, PortError> {
    let (client, tools) = mcp_client::connect(site, auth).await?;
    let tools = select_tools(&tools, selection);
    info!(
        enabled_tools = ?tools.iter().map(|tool| tool.name.as_ref()).collect::<Vec<_>>(),
        "Datadog MCP tools enabled"
    );
    Ok(DatadogMcpToolset { tools, client })
}

fn select_tools(tools: &[Tool], selection: &ToolSelection) -> Vec<Tool> {
    let unmatched = selection
        .tools
        .iter()
        .chain(&selection.disallowed_tools)
        .filter(|pattern| !tools.iter().any(|tool| pattern.matches(&tool.name)))
        .map(ToolNamePattern::as_str)
        .collect::<Vec<_>>();
    if !unmatched.is_empty() {
        warn!(
            ?unmatched,
            "Datadog MCP server returned no tool matching some configured tool names"
        );
    }

    tools
        .iter()
        .filter(|tool| {
            let matches = |pattern: &ToolNamePattern| pattern.matches(&tool.name);
            selection.tools.iter().any(matches) && !selection.disallowed_tools.iter().any(matches)
        })
        .filter(|tool| {
            let read_only = is_accepted_as_read_only(tool, &selection.tools);
            if !read_only {
                warn!(tool_name = %tool.name, "Datadog tool is not exposed: not known to be read-only");
            }
            read_only
        })
        .cloned()
        .collect()
}

/// Without a `readOnlyHint` from the server, only an entry spelling out the tool vouches for it, so
/// a wildcard never picks up a write tool.
fn is_accepted_as_read_only(tool: &Tool, allowed: &[ToolNamePattern]) -> bool {
    tool.annotations
        .as_ref()
        .and_then(|annotations| annotations.read_only_hint)
        .unwrap_or_else(|| allowed.iter().any(|pattern| pattern.as_str() == tool.name))
}

fn build_datadog_mcp_tool(tool: Tool, client: DatadogMcpHttpClient) -> DynamicTool {
    let definition = support::mcp_tool_definition(&tool);
    let name = tool.name.to_string();

    DynamicTool::new(
        definition.name,
        definition.description,
        definition.parameters,
        move |_context, arguments_value| {
            let name = name.clone();
            let client = client.clone();

            Box::pin(async move {
                let arguments =
                    support::parse_tool_arguments(DATADOG_MCP_SOURCE_LABEL, arguments_value)?;
                let result =
                    support::call_mcp_tool(DATADOG_MCP_SOURCE_LABEL, &client, &name, arguments)
                        .await?;

                Ok(ToolOutput::text(support::format_tool_success(&result)))
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use reili_core::tool_selection::{ToolNamePattern, ToolSelection};
    use rmcp::model::{Tool, ToolAnnotations};

    use super::select_tools;

    fn tool(name: &str) -> Tool {
        Tool::new(name.to_string(), "test tool", serde_json::Map::new())
    }

    fn annotated_tool(name: &str, read_only: bool) -> Tool {
        tool(name).with_annotations(ToolAnnotations::new().read_only(read_only))
    }

    fn patterns(values: &[&str]) -> Vec<ToolNamePattern> {
        values
            .iter()
            .map(|value| ToolNamePattern::new((*value).to_string()))
            .collect()
    }

    fn selected_names(tools: &[Tool], selection: &ToolSelection) -> Vec<String> {
        select_tools(tools, selection)
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect()
    }

    #[test]
    fn catalog_entries_include_only_available_tools() {
        let tools = vec![tool("search_datadog_logs"), tool("get_datadog_metric")];

        let names: Vec<String> = super::build_sub_agent_catalog_entries(&tools)
            .into_iter()
            .map(|entry| entry.name)
            .collect();

        assert_eq!(names, vec!["search_datadog_logs", "get_datadog_metric"]);
    }

    #[test]
    fn catalog_entries_include_lead_tools_moved_to_sub_agent_scope() {
        let tools = vec![
            tool("search_datadog_entities"),
            tool("search_datadog_monitors"),
        ];

        let names: Vec<String> = super::build_sub_agent_catalog_entries(&tools)
            .into_iter()
            .map(|entry| entry.name)
            .collect();

        assert_eq!(
            names,
            vec!["search_datadog_entities", "search_datadog_monitors"]
        );
    }

    #[test]
    fn filters_tools_by_name() {
        let tools = vec![
            tool("search_datadog_logs"),
            tool("search_datadog_metrics"),
            tool("search_datadog_events"),
        ];

        let filtered = select_tools(
            &tools,
            &ToolSelection {
                tools: patterns(&["search_datadog_logs", "search_datadog_events"]),
                disallowed_tools: Vec::new(),
            },
        );

        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].name.as_ref(), "search_datadog_logs");
        assert_eq!(filtered[1].name.as_ref(), "search_datadog_events");
    }

    #[test]
    fn catalog_summarizes_tools_by_the_first_line_of_their_description() {
        let trace = Tool::new(
            "get_datadog_trace",
            "Get a trace.\nMore detail.",
            serde_json::Map::new(),
        );

        let entries = super::build_sub_agent_catalog_entries(&[trace]);

        assert_eq!(entries[0].summary, "Get a trace.");
    }

    #[test]
    fn exposes_nothing_without_configured_tools() {
        let tools = vec![annotated_tool("search_datadog_logs", true)];

        assert!(select_tools(&tools, &ToolSelection::default()).is_empty());
    }

    #[test]
    fn disallowed_tools_win_over_tools() {
        let tools = vec![
            annotated_tool("search_datadog_logs", true),
            annotated_tool("search_datadog_security_signals", true),
        ];
        let selection = ToolSelection {
            tools: patterns(&["search_datadog_security_signals", "*"]),
            disallowed_tools: patterns(&["*_security_*"]),
        };

        assert_eq!(
            selected_names(&tools, &selection),
            vec!["search_datadog_logs"]
        );
    }

    #[test]
    fn exposes_tools_only_when_read_only_or_named_without_a_hint() {
        let tools = vec![
            annotated_tool("get_datadog_trace", true),
            annotated_tool("edit_datadog_notebook", false),
            tool("search_datadog_hosts"),
        ];
        let allow = |values: &[&str]| ToolSelection {
            tools: patterns(values),
            disallowed_tools: Vec::new(),
        };

        assert_eq!(
            selected_names(&tools, &allow(&["*"])),
            vec!["get_datadog_trace"]
        );
        assert_eq!(
            selected_names(
                &tools,
                &allow(&["edit_datadog_notebook", "search_datadog_hosts"])
            ),
            vec!["search_datadog_hosts"]
        );
    }
}
