use crate::outbound::agents::connector::ToolCatalogEntry;
use crate::outbound::agents::mcp::support;
use crate::outbound::datadog::mcp_client::{self, DatadogMcpAuth, DatadogMcpHttpClient};
use reili_core::error::PortError;
use reili_core::tool_selection::{ToolNamePattern, ToolSelection};
use rig::tool::{DynamicTool, ToolOutput};
use rmcp::model::Tool;
use tracing::{info, warn};

const DATADOG_MCP_SOURCE_LABEL: &str = "Datadog";

/// Read-only tools exposed when the configuration does not set `tools`.
const DATADOG_SUB_AGENT_TOOLS: &[&str] = &[
    "search_datadog_entities",
    "search_datadog_logs",
    "analyze_datadog_logs",
    "search_datadog_metrics",
    "get_datadog_metric",
    "get_datadog_metric_context",
    "search_datadog_events",
    "search_datadog_monitors",
    "search_datadog_dashboards",
    "get_datadog_dashboard",
    "get_synthetics_tests",
    "search_datadog_security_signals",
    "search_datadog_security_findings",
    "get_datadog_security_findings_schema",
    "analyze_datadog_security_findings",
];
/// One-line catalog summaries for the tools a spawned sub-agent can request, keyed by tool name.
/// Kept short on purpose: the lead only needs enough signal to pick tools; the full schema is
/// injected into the spawned sub-agent.
const DATADOG_SUB_AGENT_TOOL_SUMMARIES: &[(&str, &str)] = &[
    (
        "search_datadog_entities",
        "Find services in the Datadog Catalog with their owners and upstream/downstream dependencies.",
    ),
    (
        "search_datadog_logs",
        "Search Datadog logs with a query over a time range.",
    ),
    (
        "analyze_datadog_logs",
        "Aggregate Datadog logs to surface patterns, counts, and groupings.",
    ),
    (
        "search_datadog_metrics",
        "Find Datadog metric names matching a search term.",
    ),
    (
        "get_datadog_metric",
        "Query time-series values for a Datadog metric.",
    ),
    (
        "get_datadog_metric_context",
        "Get metadata, tags, and usage context for a Datadog metric.",
    ),
    (
        "search_datadog_events",
        "Search Datadog events (deploys, alerts, changes) over a time range.",
    ),
    (
        "search_datadog_monitors",
        "Find Datadog monitors by name, tag, or status.",
    ),
    (
        "search_datadog_dashboards",
        "Find Datadog dashboards by name or keyword.",
    ),
    (
        "get_datadog_dashboard",
        "Get a Datadog dashboard definition and its widgets.",
    ),
    (
        "get_synthetics_tests",
        "List Datadog Synthetic tests and their status.",
    ),
    (
        "search_datadog_security_signals",
        "Search Datadog security signals over a time range.",
    ),
    (
        "search_datadog_security_findings",
        "Search Datadog security findings.",
    ),
    (
        "get_datadog_security_findings_schema",
        "List queryable security finding fields; pair with analyze_datadog_security_findings.",
    ),
    (
        "analyze_datadog_security_findings",
        "Aggregate Datadog security findings with SQL to surface patterns and counts.",
    ),
];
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

/// Tools outside the built-in set are summarized by the first line of the server's description.
fn catalog_summary(tool: &Tool) -> &str {
    DATADOG_SUB_AGENT_TOOL_SUMMARIES
        .iter()
        .find(|(name, _)| *name == tool.name)
        .map(|(_, summary)| *summary)
        .or_else(|| tool.description.as_deref()?.trim().lines().next())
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
    let allowed = selection.tools.clone().unwrap_or_else(|| {
        DATADOG_SUB_AGENT_TOOLS
            .iter()
            .map(|name| ToolNamePattern::new((*name).to_string()))
            .collect()
    });
    let unmatched = allowed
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
            allowed.iter().any(matches) && !selection.disallowed_tools.iter().any(matches)
        })
        .filter(|tool| {
            let read_only = is_accepted_as_read_only(tool, &allowed);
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
    let name = tool.name.as_ref();
    let read_only_hint = tool
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.read_only_hint);

    DATADOG_SUB_AGENT_TOOLS.contains(&name)
        || read_only_hint.unwrap_or_else(|| allowed.iter().any(|pattern| pattern.as_str() == name))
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

    use super::{DATADOG_SUB_AGENT_TOOLS, select_tools};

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
    fn catalog_summaries_cover_exactly_the_sub_agent_allowlist() {
        let summary_names: Vec<&str> = super::DATADOG_SUB_AGENT_TOOL_SUMMARIES
            .iter()
            .map(|(name, _)| *name)
            .collect();

        assert_eq!(summary_names, DATADOG_SUB_AGENT_TOOLS);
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
                tools: Some(patterns(&["search_datadog_logs", "search_datadog_events"])),
                disallowed_tools: Vec::new(),
            },
        );

        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].name.as_ref(), "search_datadog_logs");
        assert_eq!(filtered[1].name.as_ref(), "search_datadog_events");
    }

    #[test]
    fn filters_sub_agent_tools_to_observability_and_security_union() {
        let tools = vec![
            tool("search_datadog_entities"),
            tool("search_datadog_logs"),
            tool("analyze_datadog_logs"),
            tool("search_datadog_metrics"),
            tool("get_datadog_metric"),
            tool("get_datadog_metric_context"),
            tool("search_datadog_events"),
            tool("search_datadog_monitors"),
            tool("search_datadog_dashboards"),
            tool("get_datadog_dashboard"),
            tool("get_synthetics_tests"),
            tool("search_datadog_security_signals"),
            tool("search_datadog_security_findings"),
            tool("get_datadog_security_findings_schema"),
            tool("analyze_datadog_security_findings"),
        ];

        let filtered = select_tools(&tools, &ToolSelection::default());
        let names = filtered
            .iter()
            .map(|tool| tool.name.as_ref())
            .collect::<Vec<_>>();

        assert_eq!(
            names,
            vec![
                "search_datadog_entities",
                "search_datadog_logs",
                "analyze_datadog_logs",
                "search_datadog_metrics",
                "get_datadog_metric",
                "get_datadog_metric_context",
                "search_datadog_events",
                "search_datadog_monitors",
                "search_datadog_dashboards",
                "get_datadog_dashboard",
                "get_synthetics_tests",
                "search_datadog_security_signals",
                "search_datadog_security_findings",
                "get_datadog_security_findings_schema",
                "analyze_datadog_security_findings",
            ]
        );
    }

    #[test]
    fn filters_available_subset_without_requiring_full_security_workflow() {
        let tools = vec![
            tool("search_datadog_logs"),
            tool("search_datadog_security_signals"),
            tool("search_datadog_security_findings"),
        ];

        let filtered = select_tools(&tools, &ToolSelection::default());
        let names = filtered
            .iter()
            .map(|tool| tool.name.as_ref())
            .collect::<Vec<_>>();

        assert_eq!(
            names,
            vec![
                "search_datadog_logs",
                "search_datadog_security_signals",
                "search_datadog_security_findings",
            ]
        );
    }

    #[test]
    fn catalog_summarizes_other_tools_by_the_first_line_of_their_description() {
        let trace = Tool::new(
            "get_datadog_trace",
            "Get a trace.\nMore detail.",
            serde_json::Map::new(),
        );

        let entries = super::build_sub_agent_catalog_entries(&[trace]);

        assert_eq!(entries[0].summary, "Get a trace.");
    }

    #[test]
    fn disallowed_tools_win_over_the_default_and_configured_tools() {
        let tools = vec![
            tool("search_datadog_logs"),
            tool("search_datadog_security_signals"),
        ];

        for allowed in [
            None,
            Some(patterns(&["search_datadog_security_signals", "*"])),
        ] {
            let selection = ToolSelection {
                tools: allowed,
                disallowed_tools: patterns(&["*_security_*"]),
            };

            assert_eq!(
                selected_names(&tools, &selection),
                vec!["search_datadog_logs"]
            );
        }
    }

    #[test]
    fn exposes_other_tools_only_when_read_only_or_named_without_a_hint() {
        let tools = vec![
            annotated_tool("get_datadog_trace", true),
            annotated_tool("edit_datadog_notebook", false),
            tool("search_datadog_hosts"),
        ];
        let allow = |values: &[&str]| ToolSelection {
            tools: Some(patterns(values)),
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
