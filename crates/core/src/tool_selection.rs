use crate::wildcard::wildcard_match;

/// A tool name match pattern. Supports `*` wildcards (zero or more characters).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolNamePattern {
    value: String,
}

impl ToolNamePattern {
    #[must_use]
    pub fn new(value: String) -> Self {
        Self { value }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.value
    }

    #[must_use]
    pub fn matches(&self, tool_name: &str) -> bool {
        wildcard_match(&self.value, tool_name)
    }
}

/// Which tools of a source an agent may use. `disallowed_tools` wins over `tools`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolSelection {
    /// `None` keeps the source's default tools.
    pub tools: Option<Vec<ToolNamePattern>>,
    pub disallowed_tools: Vec<ToolNamePattern>,
}

#[cfg(test)]
mod tests {
    use super::ToolNamePattern;

    #[test]
    fn matches_the_whole_tool_name() {
        let matches =
            |pattern: &str, name: &str| ToolNamePattern::new(pattern.to_string()).matches(name);

        assert!(matches("get_metric", "get_metric"));
        assert!(!matches("get_metric", "get_metric_context"));
        assert!(matches("get_*", "get_metric"));
        assert!(!matches("get_*", "forget_metric"));
        assert!(matches("*_security_*", "search_security_signals"));
    }
}
