//! The authenticated account's login, on the one metered client.
//!
//! Mesh identity read it by spawning `gh api user --jq .login` (`mesh_identity.rs`), outside the
//! budget and once per resolve while the cached identity was provisional. Here it is one metered
//! request, reserved as the Registry class: the login keys every room id, so it is convergence data.

use super::*;

#[derive(serde::Deserialize)]
struct Viewer {
    login: String,
}

impl ReqwestGhClient {
    /// The login of the account this client's token belongs to.
    pub async fn viewer_login(&self) -> Result<String, GhError> {
        let url = format!("{}/user", self.api_base);
        let response = self
            .send_authed(reqwest::Method::GET, &url, NO_BODY)
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(self.http_error_status(status, response).await);
        }
        let viewer: Viewer = self.decode(response).await?;
        Ok(viewer.login)
    }
}
