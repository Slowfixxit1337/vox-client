use super::Client;
use anyhow::{Result, bail};
use vox_protocol::{
    auth::{Operation, Outcome},
    community::{CommunityAction, CommunityResult},
};

impl Client {
    pub(crate) async fn community(
        &self,
        session: &str,
        action: CommunityAction,
    ) -> Result<CommunityResult> {
        match self
            .call(Operation::Community {
                session: session.into(),
                action,
            })
            .await?
        {
            Outcome::Community(result) => Ok(result),
            Outcome::Rejected { code, .. } => bail!("Vox rejected this operation: {code:?}"),
            _ => bail!("Unexpected community response"),
        }
    }
}
