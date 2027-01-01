//! Catalog read model and deterministic resolver
//! (docs/02-domain/registry-catalog-resolver.md §3-§6).
//!
//! The catalog is derived from a registry snapshot and filtered per
//! principal: a denied capability is absent from an agent view so its
//! existence and description do not leak. The resolver is a pure function
//! of the snapshot plus the request; its inputs and scores are recorded
//! so every choice can be replayed from the journal.

use serde::{Deserialize, Serialize};
use veytron_core::{
    CapabilityId, ErrorKind, Health, Lifecycle, PrincipalKind, ProviderId, SideEffect,
    TriggerSource, TrustTier,
};

use crate::policy::{Decision, PolicyEngine, PolicyQuery};
use crate::registry::{ProviderOffer, RegistrySnapshot};

/// One catalog row: a capability offer as visible to one principal.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogEntry {
    /// Capability id.
    pub capability_id: CapabilityId,
    /// Provider offering it.
    pub provider_id: ProviderId,
    /// Contract version.
    pub version: String,
    /// Human title (untrusted data).
    pub title: String,
    /// Side-effect class.
    pub side_effect: SideEffect,
    /// Trust tier.
    pub trust_tier: TrustTier,
    /// Policy decision for the viewing principal.
    pub decision: Decision,
    /// Why the offer is unavailable, when it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

/// Derived catalog view for one principal at one registry version.
#[derive(Debug, Clone, Serialize)]
pub struct Catalog {
    /// Registry version the view was derived from.
    pub registry_version: u64,
    /// Visible entries in deterministic order.
    pub entries: Vec<CatalogEntry>,
}

impl Catalog {
    /// Derives the view for `principal`. The user sees everything with
    /// reasons; every other principal never sees a denied capability.
    #[must_use]
    pub fn derive(
        snapshot: &RegistrySnapshot,
        policy: &PolicyEngine,
        principal: PrincipalKind,
        trigger: TriggerSource,
    ) -> Self {
        let mut entries = Vec::new();
        for offer in snapshot.all_offers() {
            let decision = policy.evaluate(&PolicyQuery {
                capability_id: &offer.descriptor.id,
                side_effect: offer.descriptor.side_effect,
                trust_tier: offer.trust_tier,
                principal,
                trigger,
                now_unix_ms: crate::policy::now_unix_ms(),
            });
            if principal != PrincipalKind::User && decision == Decision::Deny {
                continue;
            }
            entries.push(CatalogEntry {
                capability_id: offer.descriptor.id.clone(),
                provider_id: offer.provider_id.clone(),
                version: offer.descriptor.version.to_string(),
                title: offer.descriptor.title.clone(),
                side_effect: offer.descriptor.side_effect,
                trust_tier: offer.trust_tier,
                decision,
                unavailable_reason: unavailable_reason(offer),
            });
        }
        entries.sort_by(|a, b| {
            a.capability_id
                .cmp(&b.capability_id)
                .then_with(|| a.provider_id.cmp(&b.provider_id))
        });
        Self {
            registry_version: snapshot.version,
            entries,
        }
    }
}

fn unavailable_reason(offer: &ProviderOffer) -> Option<String> {
    match offer.lifecycle {
        Lifecycle::Failed => Some("provider failed".to_owned()),
        Lifecycle::Quarantined => Some("provider quarantined".to_owned()),
        _ if offer.health == Health::Unhealthy => Some("provider unhealthy".to_owned()),
        _ => None,
    }
}

/// Caller constraints for one resolution.
#[derive(Debug, Clone, Default)]
pub struct ResolveRequest {
    /// Capability requested.
    pub capability_id: Option<CapabilityId>,
    /// Required contract MAJOR version.
    pub major_version: u64,
    /// Ceiling on side-effect severity, when set.
    pub max_side_effect: Option<SideEffect>,
    /// Minimum trust tier, when set (T0 is highest).
    pub min_trust_tier: Option<TrustTier>,
    /// User-preferred provider, scored but never overriding health.
    pub preferred_provider_id: Option<ProviderId>,
    /// Hard pin: only this provider may resolve (a named agent, or
    /// the main agent pinned at workflow run start). Unlike the
    /// preference this is a filter — another provider never
    /// substitutes, so a changed designation cannot move an
    /// invocation that was pinned to its predecessor.
    pub required_provider_id: Option<ProviderId>,
}

/// One scored candidate, recorded for replay.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateScore {
    /// Candidate provider.
    pub provider_id: ProviderId,
    /// Contract version offered.
    pub version: String,
    /// Total deterministic score.
    pub score: i64,
    /// Human-readable scoring inputs.
    pub reasons: Vec<String>,
}

/// Successful resolution with every input needed to replay the choice.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Resolution {
    /// Registry version resolved against.
    pub registry_version: u64,
    /// Chosen provider.
    pub provider_id: ProviderId,
    /// Chosen contract version.
    pub version: String,
    /// Policy decision for the chosen offer (`ask` is flagged, not hidden).
    pub decision: Decision,
    /// All candidates that passed the filters, with scores.
    pub candidates: Vec<CandidateScore>,
}

/// Resolution failure with the normalized error kind of the failing step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveError {
    /// Normalized kind: `incompatible_version`, `unavailable` or `policy_denied`.
    pub kind: ErrorKind,
    /// Human-readable reason.
    pub message: String,
}

/// Resolves one provider deterministically from a snapshot.
///
/// Filters, in order: contract MAJOR, lifecycle/health, policy `deny`,
/// caller constraints; then scoring; ties break by provider id.
///
/// # Errors
/// [`ResolveError`] naming the step that eliminated every candidate.
pub fn resolve(
    snapshot: &RegistrySnapshot,
    policy: &PolicyEngine,
    principal: PrincipalKind,
    trigger: TriggerSource,
    request: &ResolveRequest,
    capability_id: &CapabilityId,
) -> Result<(Resolution, ProviderOffer), ResolveError> {
    let offers = snapshot.offers_for(capability_id);
    if offers.is_empty() {
        return Err(ResolveError {
            kind: ErrorKind::Unavailable,
            message: format!("no provider offers {capability_id}"),
        });
    }
    let contract: Vec<&ProviderOffer> = offers
        .iter()
        .filter(|o| o.descriptor.version.major == request.major_version)
        .collect();
    if contract.is_empty() {
        return Err(ResolveError {
            kind: ErrorKind::IncompatibleVersion,
            message: format!(
                "no provider offers {capability_id} major {}",
                request.major_version
            ),
        });
    }
    let alive: Vec<&ProviderOffer> = contract
        .into_iter()
        .filter(|o| unavailable_reason(o).is_none())
        .collect();
    if alive.is_empty() {
        return Err(ResolveError {
            kind: ErrorKind::Unavailable,
            message: format!("every provider of {capability_id} is failed or quarantined"),
        });
    }
    let mut allowed: Vec<(&ProviderOffer, Decision)> = Vec::new();
    for offer in alive {
        let decision = policy.evaluate(&PolicyQuery {
            capability_id,
            side_effect: offer.descriptor.side_effect,
            trust_tier: offer.trust_tier,
            principal,
            trigger,
            now_unix_ms: crate::policy::now_unix_ms(),
        });
        if decision != Decision::Deny {
            allowed.push((offer, decision));
        }
    }
    if allowed.is_empty() {
        return Err(ResolveError {
            kind: ErrorKind::PolicyDenied,
            message: format!("policy denies {capability_id} for this caller"),
        });
    }
    let constrained: Vec<(&ProviderOffer, Decision)> = allowed
        .into_iter()
        .filter(|(offer, _)| {
            request
                .max_side_effect
                .is_none_or(|max| offer.descriptor.side_effect <= max)
                && request
                    .min_trust_tier
                    .is_none_or(|min| offer.trust_tier <= min)
                && request
                    .required_provider_id
                    .as_ref()
                    .is_none_or(|required| required == &offer.provider_id)
        })
        .collect();
    if constrained.is_empty() {
        return Err(ResolveError {
            kind: ErrorKind::Unavailable,
            message: format!("no provider of {capability_id} satisfies caller constraints"),
        });
    }
    let highest = constrained
        .iter()
        .map(|(o, _)| (o.descriptor.version.minor, o.descriptor.version.patch))
        .max()
        .unwrap_or((0, 0));
    let mut scored: Vec<(CandidateScore, &ProviderOffer, Decision)> = constrained
        .iter()
        .map(|(offer, decision)| {
            let (score, reasons) = score_offer(offer, highest, request);
            (
                CandidateScore {
                    provider_id: offer.provider_id.clone(),
                    version: offer.descriptor.version.to_string(),
                    score,
                    reasons,
                },
                *offer,
                *decision,
            )
        })
        .collect();
    // Policy-aware: an allowed offer always beats an ask offer,
    // whatever the score; the resolver never picks the looser path
    // when a stricter one is available (#88).
    let decision_rank = |decision: Decision| match decision {
        Decision::Allow => 0,
        Decision::Ask => 1,
        Decision::Deny => 2,
    };
    scored.sort_by(|a, b| {
        decision_rank(a.2)
            .cmp(&decision_rank(b.2))
            .then_with(|| b.0.score.cmp(&a.0.score))
            .then_with(|| a.0.provider_id.cmp(&b.0.provider_id))
    });
    let candidates: Vec<CandidateScore> = scored.iter().map(|(c, _, _)| c.clone()).collect();
    let (best, offer, decision) = scored.into_iter().next().ok_or_else(|| ResolveError {
        kind: ErrorKind::Unavailable,
        message: "no candidate".to_owned(),
    })?;
    Ok((
        Resolution {
            registry_version: snapshot.version,
            provider_id: best.provider_id,
            version: best.version,
            decision,
            candidates,
        },
        offer.clone(),
    ))
}

fn score_offer(
    offer: &ProviderOffer,
    highest: (u64, u64),
    request: &ResolveRequest,
) -> (i64, Vec<String>) {
    let mut score = 0_i64;
    let mut reasons = Vec::new();
    if (
        offer.descriptor.version.minor,
        offer.descriptor.version.patch,
    ) == highest
    {
        score += 40;
        reasons.push("highest minor.patch +40".to_owned());
    }
    match (offer.lifecycle, offer.health) {
        (Lifecycle::Ready, Health::Healthy) => {
            score += 35;
            reasons.push("warm ready healthy +30, long-lived +5".to_owned());
        }
        (Lifecycle::Ready, Health::Degraded) => {
            score += 15;
            reasons.push("warm degraded +10, long-lived +5".to_owned());
        }
        _ => reasons.push("cold provider +0".to_owned()),
    }
    let trust_points = match offer.trust_tier {
        TrustTier::T0 | TrustTier::T1 => 20,
        TrustTier::T2 => 10,
        TrustTier::T3 => 0,
    };
    score += trust_points;
    reasons.push(format!("trust {:?} +{trust_points}", offer.trust_tier));
    if request.preferred_provider_id.as_ref() == Some(&offer.provider_id) {
        score += 15;
        reasons.push("user preferred +15".to_owned());
    }
    (score, reasons)
}
