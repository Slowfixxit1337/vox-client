use super::Client;
use anyhow::{Result, bail, ensure};
use vox_protocol::{
    MINOR,
    auth::{AuthReply, Operation, Outcome},
    encode,
    social::{Contact, PrivacyAction, PrivacyResult, Relationship, SocialAction, SocialResult},
};

impl Client {
    pub(crate) async fn contact_privacy(
        &self,
        session: &str,
        action: PrivacyAction,
    ) -> Result<PrivacyResult> {
        match self
            .call(Operation::ContactPrivacy {
                session: session.into(),
                action,
            })
            .await?
        {
            Outcome::ContactPrivacy(result) => Ok(result),
            Outcome::Rejected { code, .. } => bail!("Vox rejected this operation: {code:?}"),
            _ => bail!("Unexpected Vox Privacy response"),
        }
    }

    pub(crate) async fn social(&self, session: &str, action: SocialAction) -> Result<SocialResult> {
        match self
            .call(Operation::Social {
                session: session.into(),
                action,
            })
            .await?
        {
            Outcome::Social(result) => Ok(result),
            Outcome::Rejected { code, .. } => bail!("Vox rejected this operation: {code:?}"),
            _ => bail!("Unexpected Vox Friends response"),
        }
    }

    pub(crate) async fn social_directory(&self, user: &str, session: &str) -> Result<Vec<Contact>> {
        let result = self.social(session, SocialAction::List).await?;
        let SocialResult::Directory(contacts) = &result else {
            bail!("Unexpected Vox Friends directory response");
        };
        check_contacts(contacts)?;
        let contacts = contacts.clone();
        let cache = AuthReply {
            outcome: Outcome::Social(result),
        };
        // A local profile error must not hide a successful live response.
        let store = self.device_store(user)?;
        let _ = store.save_social(&encode(MINOR, 0, &cache)?);
        Ok(contacts)
    }

    pub(crate) fn saved_social_directory(&self, user: &str) -> Result<Option<Vec<Contact>>> {
        let store = self.device_store(user)?;
        let Some(bytes) = store.read_social()? else {
            return Ok(None);
        };
        let response: AuthReply = crate::response(&bytes, 0)?;
        let Outcome::Social(SocialResult::Directory(contacts)) = response.outcome else {
            bail!("Invalid Vox Friends cache");
        };
        check_contacts(&contacts)?;
        Ok(Some(contacts))
    }
}

fn check_contacts(contacts: &[Contact]) -> Result<()> {
    ensure!(
        contacts.len() <= 128
            && contacts.iter().all(|contact| matches!(
                contact.relationship,
                Relationship::Incoming | Relationship::Outgoing | Relationship::Friend
            )),
        "Invalid Vox Friends directory"
    );
    Ok(())
}
