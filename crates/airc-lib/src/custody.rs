//! An identity from before custody was verified opens after the upgrade with nobody typing anything.
//!
//! Such a row names no public key, and `airc_identity` refuses it: binding it to whatever its key file holds now would
//! bless a swapped secret. The evidence that settles it is on this machine already. Whoever enrolled this identity as a
//! peer wrote its public key into a trust record, in this scope's store or the machine account's. When every such record
//! names one key and the identity's own secret derives it, the row is bound to it, once, and opens. With no record, with
//! two that disagree, or with one its secret does not derive, it is refused as before.
//!
//! A named identity from before each had a key file of its own kept its secret as `identity.key`. The same evidence says
//! whether the secret there is this one's, and if it is, it is written under the name it opens by.

use std::path::Path;

use airc_identity::{IdentityError, LocalIdentity};
use airc_store::SqliteEventStore;

use crate::error::AircError;

/// The default identity of `home`, opened; bound first if it is from before custody was verified.
pub async fn open_identity(home: &Path) -> Result<LocalIdentity, AircError> {
    crate::store_admission::install();
    let wire_root = crate::machine_account_home(home);
    match LocalIdentity::load_or_generate(home).await {
        Err(refused) => {
            bind_from_trust(refused, home, &wire_root).await?;
            Ok(LocalIdentity::load_or_generate(home).await?)
        }
        opened => Ok(opened?),
    }
}

/// Bind the identity `refused` names from the trust records of this machine. Any other refusal is returned as it is.
pub(crate) async fn bind_from_trust(
    refused: IdentityError,
    home: &Path,
    wire_root: &Path,
) -> Result<(), AircError> {
    let unnamed = matches!(refused, IdentityError::KeyMissingForAgent { .. });
    let (IdentityError::KeyBindingMissing { agent_name }
    | IdentityError::KeyMissingForAgent { agent_name }) = &refused
    else {
        return Err(refused.into());
    };
    let store = SqliteEventStore::open_path(&home.join("events.sqlite")).await?;
    let Some(row) = store.load_local_identity_by_agent_name(agent_name).await? else {
        return Err(refused.into());
    };
    if row.expected_public_key.is_some() {
        return Err(refused.into()); // bound, and its key file is gone: no record brings a secret back
    }
    let mut evidence: Option<[u8; 32]> = None;
    for peer in crate::airc::load_peer_registries(home, wire_root).await? {
        if peer.peer_id != row.peer_id {
            continue;
        }
        let named = peer.pubkey_bytes()?;
        if evidence.is_some_and(|other| other != named) {
            return Err(IdentityError::EvidenceMismatch {
                agent_name: agent_name.to_owned(),
            }
            .into());
        }
        evidence = Some(named);
    }
    let Some(evidence) = evidence else {
        return Err(refused.into());
    };
    if unnamed && !LocalIdentity::name_key(home, agent_name, &evidence)? {
        return Err(refused.into());
    }
    match LocalIdentity::bind(home, agent_name, &evidence).await {
        // another process opening the same home bound it first: the open that follows reads that binding
        Ok(_) | Err(IdentityError::AlreadyBound { .. }) => Ok(()),
        Err(why) => Err(why.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airc_core::identity::Identity;
    use airc_store::StoredLocalIdentity;
    use airc_trust as peers;
    use tempfile::TempDir;

    /// A home as it was before custody was verified: Ivar, whose row names no public key, and the machine's account.
    async fn before() -> (TempDir, TempDir, LocalIdentity) {
        let (home, machine) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let ivar = LocalIdentity::load_or_generate_as(home.path(), "Ivar")
            .await
            .unwrap();
        let store = SqliteEventStore::open_path(&home.path().join("events.sqlite"))
            .await
            .unwrap();
        let row = store
            .load_local_identity_by_agent_name("Ivar")
            .await
            .unwrap()
            .unwrap();
        assert!(store
            .delete_local_identity_if_matching(
                "Ivar",
                row.peer_id,
                row.client_id,
                row.expected_public_key.clone()
            )
            .await
            .unwrap());
        let unbound = StoredLocalIdentity {
            expected_public_key: None,
            identity: Identity::default(),
            ..row
        };
        store.insert_local_identity(unbound).await.unwrap();
        (home, machine, ivar)
    }

    async fn open(home: &TempDir, machine: &TempDir) -> Result<LocalIdentity, AircError> {
        match LocalIdentity::load_or_generate_as(home.path(), "Ivar").await {
            Err(refused) => {
                bind_from_trust(refused, home.path(), machine.path()).await?;
                Ok(LocalIdentity::load_or_generate_as(home.path(), "Ivar").await?)
            }
            opened => Ok(opened?),
        }
    }

    // what this catches (airc #1636, 2026-11-12 and 12-26): the upgrade that refuses every identity there is, each until a
    // person types its key. One a peer on this machine enrolled opens by itself, and from then on without the record.
    #[tokio::test]
    async fn an_identity_from_before_opens_by_the_record_a_peer_kept_of_it() {
        let (home, machine, ivar) = before().await;
        assert!(
            LocalIdentity::load_or_generate_as(home.path(), "Ivar")
                .await
                .is_err(),
            "fixture: refused as it stands"
        );
        peers::add(machine.path(), ivar.peer_id, ivar.keypair.public_bytes())
            .await
            .unwrap();
        let opened = open(&home, &machine).await.unwrap();
        assert_eq!(
            (opened.peer_id, opened.keypair.public_bytes()),
            (ivar.peer_id, ivar.keypair.public_bytes())
        );
        let again = LocalIdentity::load_or_generate_as(home.path(), "Ivar")
            .await
            .unwrap();
        assert_eq!(
            again.peer_id, ivar.peer_id,
            "bound: the next open asks nobody"
        );
    }

    // what this catches: the upgrade blessing whatever secret is on disk. A swapped key file, no record at all, and two
    // records that name different keys are each refused, and the row stays unbound for the one who holds the evidence.
    #[tokio::test]
    async fn a_secret_no_record_vouches_for_is_still_refused() {
        let unbound = |home: &TempDir| {
            let path = home.path().join("events.sqlite");
            async move {
                let store = SqliteEventStore::open_path(&path).await.unwrap();
                store
                    .load_local_identity_by_agent_name("Ivar")
                    .await
                    .unwrap()
                    .unwrap()
                    .expected_public_key
                    .is_none()
            }
        };

        let (home, machine, _) = before().await;
        let refused = open(&home, &machine).await;
        assert!(
            matches!(
                refused,
                Err(AircError::Identity(IdentityError::KeyBindingMissing { .. }))
            ),
            "nobody vouches"
        );
        assert!(unbound(&home).await);

        let (home, machine, ivar) = before().await;
        peers::add(machine.path(), ivar.peer_id, ivar.keypair.public_bytes())
            .await
            .unwrap();
        let key = std::fs::read_dir(home.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext == "key"))
            .unwrap();
        std::fs::write(key, [7u8; 32]).unwrap();
        let refused = open(&home, &machine).await;
        assert!(
            matches!(
                refused,
                Err(AircError::Identity(IdentityError::EvidenceMismatch { .. }))
            ),
            "a swapped secret"
        );
        assert!(unbound(&home).await);

        let (home, machine, ivar) = before().await;
        peers::add(machine.path(), ivar.peer_id, ivar.keypair.public_bytes())
            .await
            .unwrap();
        peers::add(home.path(), ivar.peer_id, [9u8; 32])
            .await
            .unwrap();
        let refused = open(&home, &machine).await;
        assert!(
            matches!(
                refused,
                Err(AircError::Identity(IdentityError::EvidenceMismatch { .. }))
            ),
            "two that disagree"
        );
        assert!(unbound(&home).await);
    }

    fn key(home: &TempDir, name: &str) -> std::path::PathBuf {
        home.path().join(name)
    }

    // what this catches (continuum aa94a057, the Intel Mac, 2026-12-27): a node's own named identities from before each name
    // had a key file, refused by the upgrade with their one key beside them. Opened by the record a peer kept, and from then on
    // without it, with the old file left as it was.
    #[tokio::test]
    async fn a_named_identity_whose_key_has_no_name_opens_by_the_record_a_peer_kept_of_it() {
        let (home, machine, ivar) = before().await;
        std::fs::rename(key(&home, "identity-Ivar.key"), key(&home, "identity.key")).unwrap();
        let secret = std::fs::read(key(&home, "identity.key")).unwrap();
        peers::add(machine.path(), ivar.peer_id, ivar.keypair.public_bytes())
            .await
            .unwrap();
        let opened = open(&home, &machine).await.unwrap();
        assert_eq!(
            (opened.peer_id, opened.keypair.public_bytes()),
            (ivar.peer_id, ivar.keypair.public_bytes())
        );
        assert_eq!(std::fs::read(key(&home, "identity.key")).unwrap(), secret);
        let again = LocalIdentity::load_or_generate_as(home.path(), "Ivar")
            .await
            .unwrap();
        assert_eq!(
            again.peer_id, ivar.peer_id,
            "bound: the next open asks nobody"
        );
    }

    // what this catches: another's secret given to a name because it lay under the old file name. Nobody vouches, or it is
    // another secret: refused as it was, and nothing is written.
    #[tokio::test]
    async fn an_unnamed_key_no_record_vouches_for_is_given_to_nobody() {
        for (recorded, other) in [(false, None), (true, Some([7u8; 32]))] {
            let (home, machine, ivar) = before().await;
            let named = key(&home, "identity-Ivar.key");
            std::fs::rename(&named, key(&home, "identity.key")).unwrap();
            if let Some(other) = other {
                std::fs::write(key(&home, "identity.key"), other).unwrap();
            }
            if recorded {
                peers::add(machine.path(), ivar.peer_id, ivar.keypair.public_bytes())
                    .await
                    .unwrap();
            }
            let refused = open(&home, &machine).await;
            assert!(
                matches!(
                    refused,
                    Err(AircError::Identity(
                        IdentityError::KeyMissingForAgent { .. }
                    ))
                ),
                "recorded {recorded}"
            );
            assert!(!named.exists(), "nothing is written");
        }
    }
}
