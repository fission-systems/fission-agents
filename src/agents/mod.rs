//! Agent registry: maps every [`TaskKind`] to its configured role, policy and prompt.

use crate::core::policy::{AgentConfig, Config};
use crate::core::task::TaskKind;
use crate::error::{AgentError, Result};

pub struct AgentRegistry<'a> {
    config: &'a Config,
}

impl<'a> AgentRegistry<'a> {
    pub fn new(config: &'a Config) -> Result<Self> {
        config.validate()?;
        Ok(Self { config })
    }

    pub fn get(&self, kind: TaskKind) -> Result<&'a AgentConfig> {
        self.config.agent(kind)
    }

    /// Iterate over every configured task kind in roadmap order.
    pub fn iter(&self) -> impl Iterator<Item = (TaskKind, &'a AgentConfig)> + '_ {
        TaskKind::ALL
            .into_iter()
            .filter_map(|kind| self.config.agents.get(kind.as_str()).map(|agent| (kind, agent)))
    }

    pub fn find_by_name(&self, name: &str) -> Result<(TaskKind, &'a AgentConfig)> {
        self.iter()
            .find(|(_, agent)| agent.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| AgentError::Config(format!("no agent named `{name}`")))
    }
}

#[cfg(test)]
mod tests {
    use super::AgentRegistry;
    use crate::core::policy::Config;
    use crate::core::task::TaskKind;

    #[test]
    fn registry_lists_all_kinds_and_finds_names() {
        let config = Config::embedded().expect("config");
        let registry = AgentRegistry::new(&config).expect("registry");
        assert_eq!(registry.iter().count(), TaskKind::ALL.len());
        let (kind, agent) = registry.find_by_name("ci repair agent").expect("find");
        assert_eq!(kind, TaskKind::CiRepair);
        assert_eq!(agent.prompt, "prompts/ci-repair.md");
        assert!(registry.find_by_name("missing").is_err());
    }
}
