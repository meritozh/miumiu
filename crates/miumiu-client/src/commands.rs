//! Commands are single attempts. An ambiguous write is never retried by HTTP.
use crate::{
    connection::{bounded, command, successful},
    *,
};
use miumiu_core::llm::RouteConfig;
use reqwest::Method;
use uuid::Uuid;

impl Client {
    pub async fn bootstrap(&self) -> Result<Bootstrap> {
        let data: Bootstrap = command(self.request(Method::GET, "/v2/bootstrap")).await?;
        self.check_root(data.api_version, &data.data_root)?;
        Ok(data)
    }
    pub async fn setup_status(&self) -> Result<ControlStatus> {
        let status: ControlStatus = command(self.request(Method::GET, "/v2/setup/status")).await?;
        self.check_root(status.api_version, &status.data_root)?;
        Ok(status)
    }
    pub async fn setup(&self, request: &SetupRequest) -> Result<SetupResponse> {
        command(self.request(Method::POST, "/v2/setup").json(request)).await
    }
    pub async fn skip_setup(&self) -> Result<SetupResponse> {
        command(self.request(Method::POST, "/v2/setup/skip")).await
    }
    pub async fn settings(&self) -> Result<SettingsSnapshot> {
        command(self.request(Method::GET, "/v2/settings")).await
    }
    pub async fn update_settings(
        &self,
        request: &UpdateSettingsRequest,
    ) -> Result<UpdateSettingsResponse> {
        command(self.request(Method::POST, "/v2/settings").json(request)).await
    }
    pub async fn set_chat_route(&self, request: &ModelRouteRequest) -> Result<RouteConfig> {
        command(
            self.request(Method::POST, "/v2/settings/chat-route")
                .json(request),
        )
        .await
    }
    pub async fn catalog(&self, provider: Option<&str>) -> Result<Vec<ModelSummary>> {
        command(
            self.request(Method::GET, "/v2/settings/catalog")
                .query(&[("provider", provider)]),
        )
        .await
    }
    pub async fn refresh_catalog(&self) -> Result<CatalogDiff> {
        command(self.request(Method::POST, "/v2/settings/catalog/refresh")).await
    }
    pub async fn diff_catalog(&self) -> Result<CatalogDiff> {
        command(self.request(Method::GET, "/v2/settings/catalog/diff")).await
    }
    pub async fn reset_catalog(&self) -> Result<()> {
        command(self.request(Method::POST, "/v2/settings/catalog/reset")).await
    }
    pub async fn projects(&self) -> Result<Vec<Project>> {
        command(self.request(Method::GET, "/v2/projects")).await
    }
    pub async fn create_project(&self, request: &CreateProjectRequest) -> Result<Project> {
        command(self.request(Method::POST, "/v2/projects").json(request)).await
    }
    pub async fn update_project(&self, id: &str, request: &PatchProject) -> Result<Project> {
        command(
            self.request(
                Method::PATCH,
                &format!("/v2/projects/{}", path_segment(id)?),
            )
            .json(request),
        )
        .await
    }
    pub async fn delete_project(&self, id: &str, expected_revision: u64) -> Result<Revision> {
        command(
            self.request(
                Method::DELETE,
                &format!("/v2/projects/{}", path_segment(id)?),
            )
            .query(&Expected { expected_revision }),
        )
        .await
    }
    pub async fn layout(&self) -> Result<DesktopLayout> {
        command(self.request(Method::GET, "/v2/ui/layout")).await
    }
    pub async fn put_layout(&self, request: &PutDesktopLayout) -> Result<Revision> {
        command(self.request(Method::PUT, "/v2/ui/layout").json(request)).await
    }
    pub async fn delete_layout(&self, expected_revision: u64) -> Result<Revision> {
        command(
            self.request(Method::DELETE, "/v2/ui/layout")
                .query(&Expected { expected_revision }),
        )
        .await
    }
    pub async fn sessions(&self) -> Result<Vec<Session>> {
        command(self.request(Method::GET, "/v2/sessions")).await
    }
    pub async fn open(&self, request: &Open) -> Result<Uuid> {
        command(self.request(Method::POST, "/v2/sessions").json(request)).await
    }
    pub async fn session(&self, id: Uuid) -> Result<Session> {
        command(self.request(Method::GET, &format!("/v2/sessions/{id}"))).await
    }
    pub async fn set_title(&self, id: Uuid, title: Option<String>) -> Result<()> {
        command(
            self.request(Method::PATCH, &format!("/v2/sessions/{id}"))
                .json(&Title { title }),
        )
        .await
    }
    pub async fn history(&self, id: Uuid, query: &HistoryQuery) -> Result<History> {
        command(
            self.request(Method::GET, &format!("/v2/sessions/{id}/history"))
                .query(query),
        )
        .await
    }
    pub async fn input(&self, id: Uuid, request: &Input) -> Result<Receipt> {
        command(
            self.request(Method::POST, &format!("/v2/sessions/{id}/input"))
                .json(request),
        )
        .await
    }
    pub async fn withdraw(&self, id: Uuid, receipt_id: Uuid) -> Result<()> {
        command(
            self.request(Method::POST, &format!("/v2/sessions/{id}/withdraw"))
                .json(&Withdraw { receipt_id }),
        )
        .await
    }
    pub async fn stop(&self, id: Uuid) -> Result<()> {
        command(self.request(Method::POST, &format!("/v2/sessions/{id}/stop"))).await
    }
    pub async fn change_mode(&self, id: Uuid, mode: &Mode) -> Result<ModeChange> {
        command(
            self.request(Method::POST, &format!("/v2/sessions/{id}/mode"))
                .json(mode),
        )
        .await
    }
    pub async fn preview_purge(&self, id: Uuid) -> Result<Purge> {
        command(self.request(Method::GET, &format!("/v2/sessions/{id}/purge"))).await
    }
    pub async fn purge(&self, id: Uuid, digest: String) -> Result<Purge> {
        command(
            self.request(Method::POST, &format!("/v2/sessions/{id}/purge"))
                .json(&Confirm { digest }),
        )
        .await
    }
    pub async fn blob(&self, id: Uuid, key: &str) -> Result<Vec<u8>> {
        let response = self
            .request(
                Method::GET,
                &format!("/v2/sessions/{id}/blobs/{}", path_segment(key)?),
            )
            .send()
            .await?;
        bounded(successful(response).await?, MAX_MEDIA_BYTES).await
    }
    pub async fn gate(&self, id: Uuid, command_body: &GateCommand) -> Result<()> {
        command(
            self.request(Method::POST, &format!("/v2/gates/{id}"))
                .json(command_body),
        )
        .await
    }
    pub async fn memories(&self, query: &MemoryQuery) -> Result<MemoryPage> {
        command(self.request(Method::GET, "/v2/memory").query(query)).await
    }
    pub async fn memory(&self, id: Uuid) -> Result<MemoryDetail> {
        command(self.request(Method::GET, &format!("/v2/memory/{id}"))).await
    }
    pub async fn remember(&self, request: &Remember) -> Result<Memory> {
        command(self.request(Method::POST, "/v2/memory").json(request)).await
    }
    pub async fn confirm_memory(&self, id: Uuid, request: &ConfirmMemory) -> Result<Memory> {
        command(
            self.request(Method::POST, &format!("/v2/memory/{id}/confirm"))
                .json(request),
        )
        .await
    }
    pub async fn revise(&self, id: Uuid, request: &Revise) -> Result<Memory> {
        command(
            self.request(Method::PATCH, &format!("/v2/memory/{id}"))
                .json(request),
        )
        .await
    }
    pub async fn forget(&self, id: Uuid, request: &Forget) -> Result<Memory> {
        command(
            self.request(Method::DELETE, &format!("/v2/memory/{id}"))
                .query(request),
        )
        .await
    }
    pub async fn clear_memory(&self) -> Result<usize> {
        command(self.request(Method::POST, "/v2/memory/clear")).await
    }
    pub async fn profiles(&self) -> Result<Vec<Profile>> {
        command(self.request(Method::GET, "/v2/harness/profiles")).await
    }
    pub async fn save_profile(&self, profile: &Profile) -> Result<SetupResponse> {
        command(
            self.request(Method::POST, "/v2/harness/profiles")
                .json(profile),
        )
        .await
    }
    pub async fn candidates(&self) -> Result<Vec<Candidate>> {
        command(self.request(Method::GET, "/v2/harness/candidates")).await
    }
    pub async fn workspace_files(&self, request: &WorkspaceFilesQuery) -> Result<WorkspaceFiles> {
        command(
            self.request(Method::GET, "/v2/workspace/files")
                .query(request),
        )
        .await
    }
}

fn path_segment(value: &str) -> anyhow::Result<String> {
    anyhow::ensure!(
        !value.is_empty() && !matches!(value, "." | "..") && !value.chars().any(char::is_control),
        "invalid path component"
    );
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'~' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*'
                    | b'+' | b',' | b';' | b'=' | b':' | b'@'
            );
        if keep {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::path_segment;

    #[test]
    fn path_segments_are_encoded_without_traversal() {
        assert_eq!(path_segment("a b/c").unwrap(), "a%20b%2Fc");
        assert!(path_segment("..").is_err());
    }
}
