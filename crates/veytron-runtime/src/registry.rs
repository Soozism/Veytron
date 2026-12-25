//! Registry: source of truth for provider offers, exposed to readers as
//! immutable versioned snapshots so resolution is deterministic and
//! explainable (the snapshot version is recorded in the journal).

use std::collections::BTreeMap;
use std::sync::Arc;
use veytron_core::{
    CapabilityDescriptor, CapabilityId, DomainError, Health, Lifecycle, ProviderId, TrustTier,
};

/// One provider's offer of one capability contract.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderOffer {
    /// Provider instance id.
    pub provider_id: ProviderId,
    /// The contract being offered.
    pub descriptor: CapabilityDescriptor,
    /// Runtime-assigned trust tier.
    pub trust_tier: TrustTier,
    /// Provider lifecycle state.
    pub lifecycle: Lifecycle,
    /// Provider health.
    pub health: Health,
}

/// Immutable, versioned view of the registry.
#[derive(Debug, Clone)]
pub struct RegistrySnapshot {
    /// Monotonic registry version this snapshot was taken at.
    pub version: u64,
    offers: Arc<BTreeMap<CapabilityId, Vec<ProviderOffer>>>,
}

impl RegistrySnapshot {
    /// Offers for a capability, in deterministic provider-id order.
    #[must_use]
    pub fn offers_for(&self, capability: &CapabilityId) -> &[ProviderOffer] {
        self.offers.get(capability).map_or(&[], Vec::as_slice)
    }

    /// Every offer in the snapshot, capability order then provider order.
    pub fn all_offers(&self) -> impl Iterator<Item = &ProviderOffer> {
        self.offers.values().flat_map(|offers| offers.iter())
    }

    /// Number of distinct capabilities in the snapshot.
    #[must_use]
    pub fn capability_count(&self) -> usize {
        self.offers.len()
    }

    /// Total number of offers in the snapshot.
    #[must_use]
    pub fn offer_count(&self) -> usize {
        self.offers.values().map(Vec::len).sum()
    }
}

/// Mutable registry; every mutation bumps the version and publishes a new
/// snapshot. Persistence (SQLite) is the store layer's job in the CLI crate.
#[derive(Debug, Default)]
pub struct Registry {
    version: u64,
    offers: BTreeMap<CapabilityId, Vec<ProviderOffer>>,
}

impl Registry {
    /// Creates an empty registry at version 0.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Restores a registry from persisted offers at a persisted version
    /// without bumping the version per offer.
    ///
    /// # Errors
    /// [`DomainError`] when an offer is invalid.
    pub fn restore(version: u64, offers: Vec<ProviderOffer>) -> Result<Self, DomainError> {
        let mut registry = Self::new();
        for offer in offers {
            registry.register(offer)?;
        }
        registry.version = version;
        Ok(registry)
    }

    /// Registers (or replaces, same provider+capability) an offer.
    /// Returns the new registry version.
    ///
    /// # Errors
    /// [`DomainError`] when the descriptor is invalid, or when a
    /// non-official provider tries to offer a reserved system capability
    /// (`agent.*`/`llm.*`/`veytron.*` may only be provided through
    /// runtime-governed registration, never self-declared by a tool).
    pub fn register(&mut self, offer: ProviderOffer) -> Result<u64, DomainError> {
        offer.descriptor.validate()?;
        if offer.descriptor.id.is_reserved() && offer.trust_tier == TrustTier::T3 {
            return Err(DomainError::InvalidDescriptor(
                "unsigned provider cannot offer reserved capability".into(),
            ));
        }
        let entry = self.offers.entry(offer.descriptor.id.clone()).or_default();
        entry.retain(|existing| existing.provider_id != offer.provider_id);
        entry.push(offer);
        entry.sort_by(|a, b| a.provider_id.cmp(&b.provider_id));
        self.version += 1;
        Ok(self.version)
    }

    /// Removes every offer of a provider. Returns the new version, or the
    /// current version when nothing was removed.
    pub fn remove_provider(&mut self, provider_id: &ProviderId) -> u64 {
        let mut removed = false;
        for offers in self.offers.values_mut() {
            let before = offers.len();
            offers.retain(|offer| &offer.provider_id != provider_id);
            removed |= offers.len() != before;
        }
        self.offers.retain(|_, offers| !offers.is_empty());
        if removed {
            self.version += 1;
        }
        self.version
    }

    /// Current registry version.
    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Takes an immutable snapshot for deterministic resolution.
    #[must_use]
    pub fn snapshot(&self) -> RegistrySnapshot {
        RegistrySnapshot {
            version: self.version,
            offers: Arc::new(self.offers.clone()),
        }
    }
}
