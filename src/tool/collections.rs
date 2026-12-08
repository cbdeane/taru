use std::collections::HashSet;

use crate::error::AgentBuildError;

use super::{Tool, valid_name};

/// A named group of tools that can be reused across agents.
#[derive(Clone)]
pub struct ToolSet {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) tools: Vec<Tool>,
}

impl ToolSet {
    pub fn builder() -> ToolSetBuilder {
        ToolSetBuilder::default()
    }
}

#[derive(Default)]
pub struct ToolSetBuilder {
    name: String,
    description: String,
    tools: Vec<Tool>,
}

impl ToolSetBuilder {
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn tool(mut self, tool: Tool) -> Self {
        self.tools.push(tool);
        self
    }

    pub fn build(self) -> Result<ToolSet, AgentBuildError> {
        if !valid_name(&self.name) {
            return Err(AgentBuildError::InvalidToolSetName(self.name));
        }
        let mut names = HashSet::new();
        for tool in &self.tools {
            let name = &tool.definition.name;
            if !valid_name(name) {
                return Err(AgentBuildError::InvalidToolName(name.clone()));
            }
            if !names.insert(name) {
                return Err(AgentBuildError::DuplicateTool(name.clone()));
            }
        }
        Ok(ToolSet {
            name: self.name,
            description: self.description,
            tools: self.tools,
        })
    }
}

/// A named group of tool sets.
#[derive(Clone)]
pub struct ToolCatalog {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) toolsets: Vec<ToolSet>,
}

impl ToolCatalog {
    pub fn builder() -> ToolCatalogBuilder {
        ToolCatalogBuilder::default()
    }
}

#[derive(Default)]
pub struct ToolCatalogBuilder {
    name: String,
    description: String,
    toolsets: Vec<ToolSet>,
}

impl ToolCatalogBuilder {
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn tool_set(mut self, toolset: ToolSet) -> Self {
        self.toolsets.push(toolset);
        self
    }

    pub fn build(self) -> Result<ToolCatalog, AgentBuildError> {
        if !valid_name(&self.name) {
            return Err(AgentBuildError::InvalidToolCatalogName(self.name));
        }
        let mut names = HashSet::new();
        for set in &self.toolsets {
            if !names.insert(&set.name) {
                return Err(AgentBuildError::DuplicateToolSet(set.name.clone()));
            }
        }
        Ok(ToolCatalog {
            name: self.name,
            description: self.description,
            toolsets: self.toolsets,
        })
    }
}
