use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::future::Future;

use serde_json::Value;

use crate::ApprovalRule;
use crate::error::{AgentBuildError, ProviderError};
use crate::executor::{ExecutionRequirement, Executor, PreparedExecution};

use super::{
    PrepareInvocation, Tool, ToolCatalog, ToolDefinition, ToolDiscovery, ToolImplementation,
    ToolRegistrationOptions, ToolSet, valid_name,
};

mod discovery;

use discovery::{DISCOVERY_NAME, Discovery, DiscoveryEntry, DiscoveryKind, DiscoveryRequest};

pub(crate) enum ToolRegistration {
    Tool(Tool),
    Set(ToolSet),
    Catalog(ToolCatalog),
}

impl ToolRegistration {
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Tool(tool) => &tool.definition.name,
            Self::Set(set) => &set.name,
            Self::Catalog(catalog) => &catalog.name,
        }
    }
}

struct RegisteredTool {
    tool: Tool,
    profile: Option<String>,
    requirements: Vec<ExecutionRequirement>,
}

pub(crate) struct ToolRegistry {
    tools: Vec<RegisteredTool>,
    by_name: HashMap<String, usize>,
    eager: Vec<usize>,
    discovery: Option<Discovery>,
}

pub(crate) struct RunTools<'a> {
    registry: &'a ToolRegistry,
    // Sorted registry indices: registration order, independent of selection order.
    exposed: Cow<'a, [usize]>,
    builtins: Vec<Tool>,
    executor: Option<&'a Executor>,
}

pub(crate) enum Preparation {
    Native(PrepareInvocation),
    Executable(PreparedExecution),
}

pub(crate) enum PendingTool {
    Invoke {
        preparation: Preparation,
        approval: Option<(ApprovalRule, String)>,
    },
    Discovery(DiscoveryRequest),
}

impl ToolRegistry {
    pub(crate) fn bind(
        registrations: Vec<(ToolRegistration, ToolRegistrationOptions)>,
    ) -> Result<Self, AgentBuildError> {
        let mut roots = HashSet::new();
        let mut names = HashSet::new();
        for (registration, _) in &registrations {
            let name = registration.name();
            if let ToolRegistration::Tool(_) = registration {
                if !valid_name(name) {
                    return Err(AgentBuildError::InvalidToolName(name.into()));
                }
                if !names.insert(name.to_owned()) {
                    return Err(AgentBuildError::DuplicateTool(name.into()));
                }
            }
            if !roots.insert(name) {
                return Err(AgentBuildError::DuplicateToolPath(name.into()));
            }
        }
        if names.contains(DISCOVERY_NAME)
            && registrations
                .iter()
                .any(|(_, options)| options.discovery == ToolDiscovery::Lazy)
        {
            return Err(AgentBuildError::ReservedToolName(DISCOVERY_NAME.into()));
        }

        let mut tools = Vec::new();
        let mut descriptors = Vec::new();
        let mut eager = Vec::new();
        let mut next_alias = 0;
        for (registration, options) in registrations {
            let mode = options.discovery;
            let profile = options.profile;
            if let Some(name) = &profile
                && !valid_name(name)
            {
                return Err(AgentBuildError::InvalidToolProfile(name.clone()));
            }
            let mut add_tool = |mut tool: Tool,
                                parent: Option<&str>,
                                descriptors: &mut Vec<_>|
             -> Result<(), AgentBuildError> {
                let path = match parent {
                    Some(parent) => format!("{parent}.{}", tool.definition.name),
                    None => tool.definition.name.clone(),
                };
                match (&tool.implementation, &profile) {
                    #[cfg(target_os = "linux")]
                    (ToolImplementation::BlockingPreparation(_), _)
                        if profile.is_some() || !options.requirements.is_empty() =>
                    {
                        return Err(AgentBuildError::NativeToolCannotBeConfined(path));
                    }
                    (ToolImplementation::Native(_), _)
                        if profile.is_some() || !options.requirements.is_empty() =>
                    {
                        return Err(AgentBuildError::NativeToolCannotBeConfined(path));
                    }
                    (ToolImplementation::Executable(_), None) => {
                        return Err(AgentBuildError::ExecutableToolRequiresProfile(path));
                    }
                    _ => {}
                }
                if parent.is_some() {
                    // Dotted paths are for discovery; providers such as OpenAI require flat names.
                    loop {
                        let alias = format!("taru_tool_{next_alias}");
                        next_alias += 1;
                        if names.insert(alias.clone()) {
                            tool.definition.name = alias;
                            break;
                        }
                    }
                }
                if mode == ToolDiscovery::Lazy {
                    descriptors.push(DiscoveryEntry::tool(
                        path.clone(),
                        &tool.definition.description,
                        tool.definition.name.clone(),
                        tools.len(),
                    ));
                } else {
                    eager.push(tools.len());
                }
                if parent.is_some() {
                    tool.definition.description =
                        format!("{path}: {}", tool.definition.description);
                }
                tools.push(RegisteredTool {
                    tool,
                    profile: profile.clone(),
                    requirements: options.requirements.clone(),
                });
                Ok(())
            };
            let mut add_set = |set: ToolSet,
                               catalog: Option<&str>,
                               descriptors: &mut Vec<_>|
             -> Result<(), AgentBuildError> {
                let path = match catalog {
                    Some(catalog) => format!("{catalog}.{}", set.name),
                    None => set.name,
                };
                if mode == ToolDiscovery::Lazy {
                    descriptors.push(DiscoveryEntry::group(
                        path.clone(),
                        &set.description,
                        DiscoveryKind::ToolSet,
                    ));
                }
                for tool in set.tools {
                    add_tool(tool, Some(&path), descriptors)?;
                }
                Ok(())
            };
            match registration {
                ToolRegistration::Tool(tool) => add_tool(tool, None, &mut descriptors)?,
                ToolRegistration::Set(set) => add_set(set, None, &mut descriptors)?,
                ToolRegistration::Catalog(catalog) => {
                    if mode == ToolDiscovery::Lazy {
                        descriptors.push(DiscoveryEntry::group(
                            catalog.name.clone(),
                            &catalog.description,
                            DiscoveryKind::ToolCatalog,
                        ));
                    }
                    for set in catalog.toolsets {
                        add_set(set, Some(&catalog.name), &mut descriptors)?;
                    }
                }
            }
        }
        let by_name = tools
            .iter()
            .enumerate()
            .map(|(index, tool)| (tool.tool.definition.name.clone(), index))
            .collect();
        Ok(Self {
            tools,
            by_name,
            eager,
            discovery: Discovery::new(descriptors),
        })
    }

    pub(crate) fn for_run(&self) -> RunTools<'_> {
        RunTools {
            registry: self,
            exposed: Cow::Borrowed(&self.eager),
            builtins: Vec::new(),
            executor: None,
        }
    }

    pub(crate) fn validate_executor(
        &self,
        executor: Option<&Executor>,
    ) -> Result<(), ProviderError> {
        for tool in &self.tools {
            if let ToolImplementation::Executable(worker) = &tool.tool.implementation {
                worker
                    .validate_executor(
                        executor.ok_or(ProviderError::MissingExecutor)?,
                        tool.profile.as_deref().expect("validated at agent build"),
                    )
                    .map_err(ProviderError::Executor)?;
            }
        }
        Ok(())
    }

    pub(crate) async fn check_worker_readiness(
        &self,
        executor: Option<&Executor>,
    ) -> Result<(), ProviderError> {
        for tool in &self.tools {
            if let ToolImplementation::Executable(worker) = &tool.tool.implementation {
                worker
                    .check_readiness(
                        executor.ok_or(ProviderError::MissingExecutor)?,
                        tool.profile.as_deref().expect("validated at agent build"),
                        &tool.requirements,
                    )
                    .await
                    .map_err(ProviderError::Executor)?;
            }
        }
        Ok(())
    }
}

impl<'a> RunTools<'a> {
    pub(crate) fn set_executor(&mut self, executor: Option<&'a Executor>) {
        self.executor = executor;
    }

    pub(crate) fn add_builtin(&mut self, tool: Tool) {
        self.builtins.push(tool);
    }

    pub(crate) fn definitions(&self) -> Vec<ToolDefinition> {
        self.exposed
            .iter()
            .map(|&index| self.registry.tools[index].tool.definition.clone())
            .chain(self.builtins.iter().map(|tool| tool.definition.clone()))
            .chain(
                self.registry
                    .discovery
                    .iter()
                    .map(|discovery| discovery.definition.clone()),
            )
            .collect()
    }

    pub(crate) async fn prepare(
        &self,
        name: &str,
        arguments: Value,
    ) -> Result<PendingTool, ProviderError> {
        if name == DISCOVERY_NAME && self.registry.discovery.is_some() {
            return DiscoveryRequest::parse(arguments).map(PendingTool::Discovery);
        }
        let (tool, profile, requirements) = if let Some(shell) = self
            .builtins
            .iter()
            .find(|tool| tool.definition.name == name)
        {
            (shell, None, &[][..])
        } else {
            let &index = self
                .registry
                .by_name
                .get(name)
                .ok_or_else(|| ProviderError::UnregisteredTool(name.into()))?;
            if self.exposed.binary_search(&index).is_err() {
                return Err(ProviderError::ToolNotExposed(name.into()));
            }
            let tool = &self.registry.tools[index];
            (
                &tool.tool,
                tool.profile.as_deref(),
                tool.requirements.as_slice(),
            )
        };
        if !arguments.is_object() {
            return Err(ProviderError::ToolArgumentsNotObject { tool: name.into() });
        }
        let (rule, preparation) = match &tool.implementation {
            ToolImplementation::Native(prepare) => {
                let (rule, preparation) = prepare(name, arguments)?;
                (rule, Preparation::Native(preparation))
            }
            #[cfg(target_os = "linux")]
            ToolImplementation::BlockingPreparation(prepare) => {
                let prepare = prepare.clone();
                let name = name.to_owned();
                let (rule, preparation) = crate::blocking::run(move || prepare(&name, arguments))
                    .await
                    .map_err(|error| {
                        ProviderError::Executor(std::io::Error::other(error).into())
                    })??;
                (rule, Preparation::Native(preparation))
            }
            ToolImplementation::Executable(executable) => {
                let profile = profile.expect("validated at agent build");
                let executor = self.executor.ok_or(ProviderError::MissingExecutor)?;
                let (approval, prepared) =
                    executable.prepare(executor, profile.into(), requirements, name, arguments)?;
                (approval, Preparation::Executable(prepared))
            }
        };
        let approval =
            (rule != ApprovalRule::NoReview).then(|| (rule, tool.definition.description.clone()));
        Ok(PendingTool::Invoke {
            preparation,
            approval,
        })
    }

    pub(crate) async fn invoke<F>(
        &mut self,
        pending: PendingTool,
        approve: impl FnOnce(ApprovalRule, String, Option<String>) -> F,
        on_start: impl FnOnce(),
    ) -> Result<Value, ProviderError>
    where
        F: Future<Output = Result<(), ProviderError>>,
    {
        match pending {
            PendingTool::Invoke {
                preparation,
                approval,
            } => {
                let (preview, invocation) = match preparation {
                    Preparation::Native(prepare) => prepare(),
                    Preparation::Executable(prepare) => prepare.await?,
                };
                if let Some((rule, description)) = approval {
                    approve(rule, description, preview).await?;
                }
                on_start();
                invocation.await
            }
            PendingTool::Discovery(request) => {
                let discovery = self
                    .registry
                    .discovery
                    .as_ref()
                    .ok_or_else(|| ProviderError::UnregisteredTool(DISCOVERY_NAME.into()))?;
                on_start();
                Ok(discovery.execute(request, &mut self.exposed))
            }
        }
    }
}

#[cfg(test)]
mod tests;
