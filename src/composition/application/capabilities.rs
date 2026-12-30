//! Combine the frozen session's grants with current host inventories. No
//! discovery, registration or model call is initiated by inspecting a session.
use super::Composition;
use crate::{kernel, memory};
use miumiu_core::{
    capabilities::{
        AgentCapabilities, BuiltinCapabilities, FeatureRow, McpServerRow, MemoryAccess,
        OntologyCapability, OntologyStatus, ProfileGrant, SessionCapabilities, ToolRow, ToolState,
        ToolTable,
    },
    memory::DistillationState,
    profiles::{EXTENSION_MCP, EXTENSION_SKILLS, KNOWLEDGE_ONTOLOGY, KNOWN_FEATURES},
    session::{AgentRef, SessionId, SessionSpec},
    FeatureId, FeatureSnapshot,
};
use std::collections::BTreeSet;

impl Composition {
    pub async fn session_capabilities(&self, id: SessionId) -> kernel::Result<SessionCapabilities> {
        let (summary, table) = self.kernel.tool_table(id).await?;
        let spec = &summary.head.spec;
        let features = &spec.features;
        let agent = match &spec.agent {
            AgentRef::Builtin { .. } => {
                AgentCapabilities::Builtin(self.builtin_capabilities(spec, table).await)
            }
            AgentRef::External { profile } => AgentCapabilities::External {
                profile: profile.clone(),
                configured: self.kernel.modes().external.contains_key(profile),
            },
        };
        Ok(SessionCapabilities {
            profile: ProfileGrant {
                id: features.profile_id.clone(),
                revision: features.profile_revision,
                // Opting out of memory changes the grants and digest, but
                // preserves the profile identity and revision.
                current: features.profile_id == self.features.profile_id
                    && features.profile_revision == self.features.profile_revision,
            },
            features: feature_rows(features),
            ceiling: spec.mode_ceiling,
            mode: summary.mode,
            memory: MemoryAccess {
                reads: spec.disclose_memory,
                learns: self.upkeep
                    && memory::learns_from(&summary)
                    && matches!(self.distillation_state(), DistillationState::Active(_)),
            },
            agent,
        })
    }

    async fn builtin_capabilities(
        &self,
        spec: &SessionSpec,
        mut table: ToolTable,
    ) -> BuiltinCapabilities {
        let features = &spec.features;
        let skills = self
            .skills
            .capabilities(&mut table, features.contains_feature_id(EXTENSION_SKILLS));
        let granted = features.contains_feature_id(EXTENSION_MCP);
        let mcp = self
            .mcp
            .manager
            .inventory()
            .await
            .into_iter()
            .map(|(server, connected, names)| McpServerRow {
                server,
                connected,
                tools: tool_rows(names, &mut table, granted),
            })
            .collect();
        let ontology = self.ontology_capability(features, &mut table);
        BuiltinCapabilities {
            bound: table.bound(),
            agents_files: spec.agents_files.clone(),
            tools: table.rest(),
            skills,
            mcp,
            ontology,
        }
    }

    fn ontology_capability(
        &self,
        features: &FeatureSnapshot,
        table: &mut ToolTable,
    ) -> OntologyCapability {
        if self.config.ontology.is_none() {
            return OntologyCapability::Unconfigured;
        }
        if !features.contains_feature_id(KNOWLEDGE_ONTOLOGY) {
            return OntologyCapability::Ungranted;
        }
        let Some(status) = self.ontology.as_ref() else {
            return OntologyCapability::Unconfigured;
        };
        match status.borrow().clone() {
            OntologyStatus::Connecting => OntologyCapability::Connecting,
            OntologyStatus::Retrying => OntologyCapability::Retrying,
            OntologyStatus::Disabled(fault) => OntologyCapability::Disabled(fault),
            OntologyStatus::Ready(names) => {
                OntologyCapability::Ready(tool_rows(names, table, true))
            }
        }
    }
}

fn tool_rows(names: Vec<String>, table: &mut ToolTable, granted: bool) -> Vec<ToolRow> {
    names
        .into_iter()
        .map(|name| ToolRow {
            state: if granted {
                table.take(&name)
            } else {
                ToolState::Ungranted
            },
            name,
        })
        .collect()
}

fn feature_rows(features: &FeatureSnapshot) -> Vec<FeatureRow> {
    KNOWN_FEATURES
        .iter()
        .copied()
        .chain(features.grants.keys().map(FeatureId::as_str))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|feature| FeatureRow {
            feature: feature.to_owned(),
            granted: features.contains_feature_id(feature),
        })
        .collect()
}
