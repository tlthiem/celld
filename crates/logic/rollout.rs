// Fork addition (tlthiem/celld). Apache-2.0 license.

//! Gradual deployments: which of two deployment versions serves a request,
//! and which one a cell runs.
//!
//! A fleet can serve two versions at once: the stable one and a canary with
//! a share of the traffic. The share is a threshold on a hash, so the choice
//! is a pure function of a key and the split. Every node that reads the same
//! split makes the same choice, which is what lets a fleet agree without a
//! message: a request key lands on one version whichever node takes the
//! request, and a cell runs one version whichever node owns it.
//!
//! Raising the share only moves keys from the stable version to the canary;
//! lowering it only moves keys back. A key below the old and the new
//! threshold stays where it is.
//!
//! Nothing here decides ownership. A cell has one owner at a time through
//! its ownership record, and the owner runs the cell on one version, so a
//! cell never runs two versions at once however the split moves.

use std::collections::BTreeSet;

/// The resolution of a share: hundredths of a percent.
pub const BUCKETS: u32 = 10_000;

/// Which version serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Stable,
    Canary,
}

/// The split of one gradual deployment, as every node of the fleet derives
/// it from the deployment pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Split {
    /// Mixed into every hash, so two gradual deployments do not pick the
    /// same keys first. The canary's version id.
    pub salt: String,
    /// Keys whose bucket is below this run the canary. 0 to [`BUCKETS`].
    pub threshold: u32,
    /// Classes whose cells always run the stable version: the engine's
    /// shared cells (cron, queue, D1, KV), and a class the canary does not
    /// have.
    pub stable_classes: BTreeSet<String>,
    /// Classes whose cells always run the canary: a class the stable
    /// version does not have.
    pub canary_classes: BTreeSet<String>,
}

/// A share in percent as a threshold. `None` for a value that is not a
/// percentage. Rounds to hundredths of a percent.
pub fn threshold_of_percent(percent: f64) -> Option<u32> {
    if !percent.is_finite() || !(0.0..=100.0).contains(&percent) {
        return None;
    }
    Some(((percent * 100.0).round() as u32).min(BUCKETS))
}

/// The bucket of a key, 0 to `BUCKETS - 1`, uniform over keys.
///
/// FNV-1a over the salt, a separator and the key, then the SplitMix64
/// finalizer: FNV alone leaves the low bits of similar keys (`user-1`,
/// `user-2`) correlated, and the bucket is a remainder of those bits.
pub fn bucket(salt: &str, key: &[u8]) -> u32 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    for byte in salt.as_bytes().iter().chain(&[0u8]).chain(key) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^= hash >> 31;
    (hash % u64::from(BUCKETS)) as u32
}

impl Split {
    /// The version that serves a request with this key.
    pub fn side_of_key(&self, key: &[u8]) -> Side {
        self.side_of_bucket(bucket(&self.salt, key))
    }

    /// The version that serves a request without a key, from a number the
    /// caller drew uniformly. Such a request is not sticky.
    pub fn side_of_draw(&self, draw: u64) -> Side {
        self.side_of_bucket((draw % u64::from(BUCKETS)) as u32)
    }

    /// The version a cell runs. The class is everything before the first
    /// `:` of the scope, as everywhere else a scope is read.
    pub fn side_of_cell(&self, scope: &str) -> Side {
        let class = scope.split_once(':').map_or(scope, |(class, _)| class);
        if self.canary_classes.contains(class) {
            Side::Canary
        } else if self.stable_classes.contains(class) {
            Side::Stable
        } else {
            self.side_of_bucket(bucket(&self.salt, scope.as_bytes()))
        }
    }

    fn side_of_bucket(&self, bucket: u32) -> Side {
        if bucket < self.threshold {
            Side::Canary
        } else {
            Side::Stable
        }
    }
}

/// The canary of the node's current deployment, as the shell announces it
/// to the core: the application generation it runs in, and the split.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Canary {
    pub generation: u64,
    pub split: Split,
}
