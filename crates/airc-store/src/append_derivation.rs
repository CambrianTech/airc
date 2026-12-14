//! Data a domain derives from the events an append stores, written in that append's transaction:
//! the work board's rows (`airc-work-store`) are the first. The store owns the transaction and when
//! a derivation runs; the domain owns what it derives. An error rolls the whole append back, so an
//! event is never stored without its derived rows, nor rows without their event.

use std::sync::Arc;

use airc_bus::envelope::Envelope;
use async_trait::async_trait;
use sea_orm::DatabaseTransaction;

/// Why a derivation refused an append: the domain's own typed error, carried whole.
pub type DerivationError = Box<dyn std::error::Error + Send + Sync>;

/// One domain's derivation from appended events.
#[async_trait]
pub trait AppendDerivation: Send + Sync {
    /// `inserted` is what this append stored, in owner order: an event already stored (a replay,
    /// a retry) is never passed again, so a derivation folds each event once.
    async fn derive(
        &self,
        txn: &DatabaseTransaction,
        inserted: &[&Envelope],
    ) -> Result<(), DerivationError>;
}

/// The derivations a writer runs on every append.
#[derive(Clone, Default)]
pub struct Derivations(Vec<Arc<dyn AppendDerivation>>);

impl Derivations {
    pub fn with(mut self, derivation: Arc<dyn AppendDerivation>) -> Self {
        self.0.push(derivation);
        self
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) async fn run(
        &self,
        txn: &DatabaseTransaction,
        inserted: &[&Envelope],
    ) -> Result<(), DerivationError> {
        if inserted.is_empty() {
            return Ok(());
        }
        for derivation in &self.0 {
            derivation.derive(txn, inserted).await?;
        }
        Ok(())
    }
}
