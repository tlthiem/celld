// Fork addition (tlthiem/celld). Apache-2.0 license.

//! Region labels: where a node runs, as far as placement and the durability
//! spread are concerned.
//!
//! A region is an operator's label for one failure domain, usually one
//! datacenter. Nothing here grants authority. Ownership still moves through
//! the ownership record and an acknowledgement still needs its proof; a
//! region only narrows which peers a node prefers, and which followers an
//! ensemble must contain before it may acknowledge.

use crate::NodeId;

/// Lowercase ASCII letters, digits and hyphens, 1 to 32 bytes, no hyphen at
/// either end. The label is published in the lease and printed in logs, so
/// it stays a plain token.
pub fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 32
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// Whether two nodes share a failure domain for placement. Two unlabeled
/// nodes do: a fleet without labels is one region, as before the labels
/// existed. A labeled and an unlabeled node do not.
pub fn same(left: Option<&str>, right: Option<&str>) -> bool {
    left == right
}

/// Whether `peer` is provably outside `own`. An unlabeled peer proves
/// nothing about where it runs, so it never counts as an outside copy.
pub fn outside(own: Option<&str>, peer: Option<&str>) -> bool {
    match (own, peer) {
        (Some(own), Some(peer)) => own != peer,
        _ => false,
    }
}

/// The operator's `CELLD_DURABILITY_SPREAD` setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpreadSetting {
    /// `region` while this node has a label and a live peer carries another
    /// one, `any` otherwise.
    Auto,
    Any,
    Region,
}

impl SpreadSetting {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "any" => Some(Self::Any),
            "region" => Some(Self::Region),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Any => "any",
            Self::Region => "region",
        }
    }
}

/// The rule one fleet proof must satisfy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spread {
    /// Any follower counts.
    Any,
    /// The ensemble must hold a follower outside the writer's region. The
    /// ensemble is write-all, so one such member puts every fleet proof
    /// outside the region.
    Region,
}

impl Spread {
    pub fn name(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Region => "region",
        }
    }
}

/// Resolve the setting against the live fleet. `peer_regions` are the
/// labels of the live peers, this node excluded.
pub fn effective_spread<'a>(
    setting: SpreadSetting,
    own: Option<&str>,
    peer_regions: impl IntoIterator<Item = Option<&'a str>>,
) -> Spread {
    match setting {
        SpreadSetting::Any => Spread::Any,
        SpreadSetting::Region => Spread::Region,
        SpreadSetting::Auto => {
            if own.is_some() && peer_regions.into_iter().any(|peer| outside(own, peer)) {
                Spread::Region
            } else {
                Spread::Any
            }
        }
    }
}

/// Whether an ensemble with these member regions may issue fleet proofs
/// under `spread`.
pub fn ensemble_satisfies<'a>(
    spread: Spread,
    own: Option<&str>,
    member_regions: impl IntoIterator<Item = Option<&'a str>>,
) -> bool {
    match spread {
        Spread::Any => true,
        Spread::Region => member_regions.into_iter().any(|peer| outside(own, peer)),
    }
}

/// Choose up to `width` followers from `candidates`, which arrive in the
/// caller's preference order (live, not quarantined).
///
/// Under `Spread::Any` the first `width` win, same-region candidates first:
/// a follower in the same datacenter fsyncs in a millisecond or two, and a
/// write-all ensemble is as slow as its slowest member. Under
/// `Spread::Region` the ensemble takes one outside follower first, because
/// without it no fleet proof is allowed, then prefers a same-region one for
/// the second seat, so losing the outside link still leaves a warm local
/// copy for the takeover. No outside candidate means no ensemble: the node
/// acknowledges on bucket proofs, which already live outside every region.
pub fn select_followers(
    spread: Spread,
    own: Option<&str>,
    candidates: &[(NodeId, Option<String>)],
    width: usize,
) -> Vec<NodeId> {
    if width == 0 {
        return Vec::new();
    }
    let inside = || {
        candidates
            .iter()
            .filter(|(_, region)| same(own, region.as_deref()))
    };
    let elsewhere = || {
        candidates
            .iter()
            .filter(|(_, region)| !same(own, region.as_deref()))
    };
    let mut chosen: Vec<NodeId> = Vec::with_capacity(width);
    match spread {
        Spread::Any => {
            chosen.extend(
                inside()
                    .chain(elsewhere())
                    .take(width)
                    .map(|(node, _)| node.clone()),
            );
        }
        Spread::Region => {
            let Some((anchor, _)) = candidates
                .iter()
                .find(|(_, region)| outside(own, region.as_deref()))
            else {
                return Vec::new();
            };
            chosen.push(anchor.clone());
            chosen.extend(
                inside()
                    .chain(elsewhere())
                    .filter(|(node, _)| node != anchor)
                    .take(width - 1)
                    .map(|(node, _)| node.clone()),
            );
        }
    }
    chosen
}
