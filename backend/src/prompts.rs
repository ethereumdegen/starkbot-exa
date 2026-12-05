//! Model-facing prompts of the backend, `backend/prompts.ron`
//! (docs/adr/0001-prompts-live-in-ron-files.md).
use serde::Deserialize;
use std::{collections::BTreeMap, sync::LazyLock};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Prompts {
    pub instructions: String,
    pub repository: String,
    pub publication: String,
    pub publication_reapproval: String,
    /// `{workspace}`: the workspace bound at run start, or `none`.
    pub run_start: String,
    pub no_buildr: String,
    pub plan_mode: String,
    pub repository_skill_notice: String,
    tools: BTreeMap<String, String>,
}

pub(crate) static PROMPTS: LazyLock<Prompts> = LazyLock::new(|| {
    ron::from_str(include_str!("../prompts.ron")).expect("backend/prompts.ron is valid")
});

impl Prompts {
    /// Description of a backend-owned tool.
    pub fn tool(&self, name: &str) -> String {
        self.tools.get(name).unwrap_or_else(|| panic!("backend/prompts.ron describes no tool {name}")).clone()
    }
    /// The run instructions: with Buildr, the remote-work sections and the run-start note
    /// for `workspace`; without, the conversational-only note.
    pub fn run_instructions(&self, buildr: bool, workspace: &str) -> String {
        if buildr {
            [&self.instructions, &self.repository, &self.publication, &self.publication_reapproval,
                &self.run_start.replace("{workspace}", workspace)].map(String::as_str).join("\n")
        } else {
            format!("{}\n{}", self.instructions, self.no_buildr)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PROMPTS;
    use std::collections::BTreeSet;

    /// `prompts.ron` parses and describes exactly the backend-owned tools.
    #[test]
    fn prompts_describe_exactly_the_backend_tools() {
        let tools: BTreeSet<String> = [crate::skills::definition(), crate::worker::propose_plan_definition(), crate::secret_use::definition()]
            .into_iter().map(|tool| tool.name).collect();
        assert_eq!(PROMPTS.tools.keys().cloned().collect::<BTreeSet<_>>(), tools);
        assert!(PROMPTS.run_start.contains("{workspace}"));
        let with = PROMPTS.run_instructions(true, "abc");
        assert!(with.starts_with(&PROMPTS.instructions) && with.contains("Workspace at run start: abc."), "{with}");
        assert!(!PROMPTS.run_instructions(false, "abc").contains("Workspace model"));
    }
}
