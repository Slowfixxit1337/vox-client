use super::Client;
use anyhow::{Result, bail};
use vox_protocol::{
    auth::{Operation, Outcome},
    direct::{DirectAction, DirectResult},
};

impl Client {
    pub(crate) async fn direct_request(
        &self,
        session: &str,
        action: DirectAction,
    ) -> Result<DirectResult> {
        match self
            .call(Operation::Direct {
                session: session.into(),
                action,
            })
            .await?
        {
            Outcome::Direct(result) => Ok(result),
            Outcome::Rejected { code, .. } => bail!("Vox rejected this operation: {code:?}"),
            _ => bail!("Unexpected chat request response"),
        }
    }
}
